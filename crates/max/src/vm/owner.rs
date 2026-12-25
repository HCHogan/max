//! The task that owns the VMs: it boots the VMs that are to be on, attaches
//! to those a previous max left running on the same image, reports running
//! VMs to callers, stops the VMs of stopped sandboxes, and boots again a VM
//! that ended. Nothing stops a VM for being idle.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use max_wire::SandboxId;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{info, warn};

use super::machine::{self, BOOT, Boot, Guest, Machine};
use super::{Request, Seen, Vm, work};
use crate::config;
use crate::scope::Scope;

/// How often the VMs are asked whether they are still there, and the VMs
/// that are to be on and aren't are booted.
const SWEEP: Duration = Duration::from_secs(60);
/// How long a guest has to answer a sweep: one slow under its own load is
/// left alone, one silent this long is attached to again.
const ANSWER: Duration = Duration::from_secs(50);
/// Cold boots at most at a time: after a deploy that changes the image
/// every VM boots again.
const BOOTS_AT_ONCE: usize = 4;
/// Two failed boots or exits within this boot the VM without the guest's
/// own units (`max.units=off`).
const FAILING: Duration = Duration::from_secs(30 * 60);

enum State {
    Booting {
        slot: usize,
        units: bool,
        attached: bool,
    },
    Running(Box<Running>),
    /// Its guest is shutting down, on the slot until it has.
    Stopping {
        slot: usize,
    },
}

struct Running {
    slot: usize,
    work: Arc<Path>,
    vsock: Arc<Path>,
    units: bool,
    version: Arc<str>,
}

impl Running {
    fn lend(&self) -> Vm {
        Vm {
            work: Arc::clone(&self.work),
            vsock: Arc::clone(&self.vsock),
            version: Arc::clone(&self.version),
        }
    }
}

enum Unusable {
    Failed,
    /// It ended before it could be attached to.
    Gone,
}

struct Service {
    config: Arc<config::Vm>,
    guest: Arc<Guest>,
    vms: HashMap<SandboxId, State>,
    free: Vec<usize>,
    boots: Scope,
    booted: UnboundedSender<(SandboxId, Result<Machine, Unusable>)>,
    lost: UnboundedSender<SandboxId>,
    /// VMs of `broken` that run all the same.
    risen: UnboundedSender<SandboxId>,
    /// VMs whose stop is done.
    stopped: UnboundedSender<SandboxId>,
    /// The sandboxes whose VM is to be on.
    on: BTreeSet<SandboxId>,
    /// Those taken out of `on` because their VM kept failing to boot.
    broken: BTreeSet<SandboxId>,
    queued: VecDeque<SandboxId>,
    cold: usize,
    failed: HashMap<SandboxId, Vec<Instant>>,
}

pub(super) async fn run(
    config: Arc<config::Vm>,
    guest: Guest,
    on: Vec<SandboxId>,
    mut requests: UnboundedReceiver<Request>,
) {
    let (booted, mut booted_rx) = mpsc::unbounded_channel();
    let (lost, mut lost_rx) = mpsc::unbounded_channel();
    let (risen, mut risen_rx) = mpsc::unbounded_channel();
    let (stopped, mut stopped_rx) = mpsc::unbounded_channel();
    let mut service = Service {
        free: (0..config.slots.len()).rev().collect(),
        config,
        guest: Arc::new(guest),
        vms: HashMap::new(),
        boots: Scope::new(),
        booted,
        lost,
        risen,
        stopped,
        on: BTreeSet::new(),
        broken: BTreeSet::new(),
        queued: VecDeque::new(),
        cold: 0,
        failed: HashMap::new(),
    };
    let running = machine::running(&service.config).await;
    machine::unroot_ended(&service.config, &running);
    // Stopped together, since each guest takes its time to shut down, and
    // before any boots: they are on slots that count as free.
    let mut unwanted = Vec::new();
    for sandbox in running {
        if !on.contains(&sandbox) {
            warn!(
                sandbox,
                "a VM runs whose sandbox is stopped; it is stopped too"
            );
        } else if service.attach(sandbox).await {
            continue;
        }
        unwanted.push(Machine::of(&service.config, sandbox));
    }
    join_all(unwanted.iter().map(Machine::stopped)).await;
    for sandbox in on {
        service.keep(sandbox);
    }
    let mut sweep = interval(SWEEP);
    sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(Request::Peek { sandbox, reply }) => {
                    let _ = reply.send(service.peek(sandbox));
                }
                Some(Request::Keep { sandbox }) => service.keep(sandbox),
                Some(Request::Stop { sandbox }) => service.stop(sandbox),
                Some(Request::Restart { sandbox }) => {
                    service.stop(sandbox);
                    service.keep(sandbox);
                }
                None => break,
            },
            Some((sandbox, result)) = booted_rx.recv() => service.booted(sandbox, result),
            Some(sandbox) = lost_rx.recv() => service.reattach(sandbox),
            Some(sandbox) = risen_rx.recv() => service.risen(sandbox),
            Some(sandbox) = stopped_rx.recv() => service.stopped(sandbox),
            _ = sweep.tick() => service.sweep(),
        }
    }
    // The VMs are left running, for the next max to attach to.
    service.boots.close(Duration::ZERO).await;
}

impl Service {
    fn peek(&self, sandbox: SandboxId) -> Seen {
        match self.vms.get(&sandbox) {
            Some(State::Running(running)) => Seen::Running(running.lend()),
            Some(State::Booting { .. }) => Seen::Booting,
            Some(State::Stopping { .. }) if self.on.contains(&sandbox) => Seen::Booting,
            Some(State::Stopping { .. }) => Seen::Off,
            None if self.on.contains(&sandbox) => Seen::Down,
            None if self.broken.contains(&sandbox) => Seen::Broken,
            None => Seen::Off,
        }
    }

    fn keep(&mut self, sandbox: SandboxId) {
        self.on.insert(sandbox);
        self.broken.remove(&sandbox);
        if !self.vms.contains_key(&sandbox) && !self.queued.contains(&sandbox) {
            self.queued.push_back(sandbox);
        }
        self.pump();
    }

    /// Stops `sandbox`'s VM and keeps it off, unless it is kept again
    /// meanwhile. A boot under way is stopped when it is done.
    fn stop(&mut self, sandbox: SandboxId) {
        self.on.remove(&sandbox);
        self.broken.remove(&sandbox);
        self.queued.retain(|queued| *queued != sandbox);
        if let Some(State::Running(running)) = self.vms.get(&sandbox) {
            let slot = running.slot;
            self.shut(sandbox, slot);
            info!(sandbox, "a VM is stopped");
        }
    }

    /// Stops `sandbox`'s unit, which holds `slot` until it has ended:
    /// another VM on it meanwhile would share its tap.
    fn shut(&mut self, sandbox: SandboxId, slot: usize) {
        self.vms.insert(sandbox, State::Stopping { slot });
        let machine = Machine::of(&self.config, sandbox);
        let stopped = self.stopped.clone();
        self.boots.spawn(move |_| async move {
            machine.stopped().await;
            let _ = stopped.send(sandbox);
        });
    }

    /// Takes the slot of a VM that has ended back, for whichever waits for
    /// one, this one's next boot among them.
    fn stopped(&mut self, sandbox: SandboxId) {
        if let Some(&State::Stopping { slot }) = self.vms.get(&sandbox) {
            self.vms.remove(&sandbox);
            self.free.push(slot);
            self.queue_down();
        }
    }

    fn pump(&mut self) {
        while self.cold < BOOTS_AT_ONCE {
            let Some(sandbox) = self.queued.pop_front() else {
                return;
            };
            if !self.vms.contains_key(&sandbox) {
                self.start(sandbox);
            }
        }
    }

    fn start(&mut self, sandbox: SandboxId) {
        let Some(slot) = self.free.pop() else {
            warn!(
                sandbox,
                slots = self.config.slots.len(),
                "no slot is free for a VM"
            );
            return;
        };
        self.cold += 1;
        let units = !self.failing(sandbox);
        if !units {
            warn!(
                sandbox,
                "booting a VM without its own units: it failed twice lately"
            );
            self.failed.remove(&sandbox);
        }
        self.vms.insert(
            sandbox,
            State::Booting {
                slot,
                units,
                attached: false,
            },
        );
        let (config, guest) = (Arc::clone(&self.config), Arc::clone(&self.guest));
        let booted = self.booted.clone();
        self.boots.spawn(move |_| async move {
            let started = Instant::now();
            let slot = (slot, &config.slots[slot]);
            let booting = machine::boot(&config, &guest, sandbox, slot, units);
            let result = match timeout(BOOT + Duration::from_secs(10), booting).await {
                Ok(Ok(machine)) => {
                    info!(sandbox, tap = %slot.1.tap, took = ?started.elapsed(), "a VM booted");
                    Ok(machine)
                }
                Ok(Err(error)) => {
                    warn!(sandbox, error = format!("{error:#}"), "a VM didn't boot");
                    Err(Unusable::Failed)
                }
                Err(_) => {
                    warn!(sandbox, "a VM didn't boot within {BOOT:?}");
                    Err(Unusable::Failed)
                }
            };
            let _ = booted.send((sandbox, result));
        });
    }

    /// Attaches to `sandbox`'s VM if it booted max's image and its slot is
    /// free; `false` if it is to be stopped, and booted on the image max
    /// boots.
    async fn attach(&mut self, sandbox: SandboxId) -> bool {
        let machine = Machine::of(&self.config, sandbox);
        let usable = match Boot::read(&machine.dir).await {
            Err(error) => Err(format!("{error:#}")),
            Ok(boot) if boot.guest != self.config.guest => Err(format!(
                "it booted the image {}, and max boots {}",
                boot.guest.display(),
                self.config.guest.display()
            )),
            Ok(boot) => match self.free.iter().position(|&free| free == boot.slot) {
                Some(at) => {
                    self.free.remove(at);
                    Ok(boot)
                }
                None => Err(format!("its slot, {}, isn't free", boot.slot)),
            },
        };
        match usable {
            Ok(boot) => {
                self.begin_attach(sandbox, boot.slot, boot.units);
                true
            }
            Err(why) => {
                warn!(
                    sandbox,
                    why, "a VM that runs can't be attached to, and is stopped"
                );
                false
            }
        }
    }

    fn reattach(&mut self, sandbox: SandboxId) {
        let Some(State::Running(running)) = self.vms.get(&sandbox) else {
            return;
        };
        let (slot, units) = (running.slot, running.units);
        warn!(
            sandbox,
            "a VM's guest doesn't answer; attaching to it again"
        );
        self.begin_attach(sandbox, slot, units);
    }

    /// Boots a VM left off for failing that something other than max started:
    /// it runs on a slot max may have given away, so it can't be attached to.
    fn risen(&mut self, sandbox: SandboxId) {
        if self.broken.contains(&sandbox) {
            warn!(
                sandbox,
                "a VM left off was started outside max; booting it again on a slot of its own"
            );
            self.keep(sandbox);
        }
    }

    fn begin_attach(&mut self, sandbox: SandboxId, slot: usize, units: bool) {
        self.vms.insert(
            sandbox,
            State::Booting {
                slot,
                units,
                attached: true,
            },
        );
        let (config, booted) = (Arc::clone(&self.config), self.booted.clone());
        self.boots.spawn(move |_| async move {
            let result = match machine::attach(&config, sandbox).await {
                Ok(Some(attached)) => {
                    info!(sandbox, "attached to a VM that runs");
                    Ok(attached)
                }
                Ok(None) => Err(Unusable::Gone),
                Err(error) => {
                    warn!(
                        sandbox,
                        error = format!("{error:#}"),
                        "couldn't attach to a VM"
                    );
                    Err(Unusable::Failed)
                }
            };
            let _ = booted.send((sandbox, result));
        });
    }

    fn booted(&mut self, sandbox: SandboxId, result: Result<Machine, Unusable>) {
        let Some(State::Booting {
            slot,
            units,
            attached,
        }) = self.vms.remove(&sandbox)
        else {
            return;
        };
        if !attached {
            self.cold -= 1;
            self.pump();
        }
        let machine = match result {
            Ok(machine) if self.on.contains(&sandbox) => machine,
            // Stopped while it booted.
            Ok(_) => {
                self.shut(sandbox, slot);
                return;
            }
            Err(unusable) => {
                self.failed.entry(sandbox).or_default().push(Instant::now());
                if !units {
                    // Booted without its units and failed still: it waits
                    // for a start.
                    self.on.remove(&sandbox);
                    self.broken.insert(sandbox);
                    warn!(
                        sandbox,
                        "a VM is left off: it failed to boot without its units too"
                    );
                }
                match unusable {
                    Unusable::Failed => self.shut(sandbox, slot),
                    Unusable::Gone => {
                        warn!(sandbox, "a VM that ran has ended by itself");
                        self.free.push(slot);
                        Machine::of(&self.config, sandbox).unroot();
                    }
                }
                return;
            }
        };
        let running = Running {
            slot,
            work: work(&self.config.dir, sandbox).into(),
            vsock: machine.dir.join(machine::VSOCK).into(),
            units,
            version: self.guest.version.as_str().into(),
        };
        self.vms.insert(sandbox, State::Running(Box::new(running)));
    }

    fn sweep(&mut self) {
        let running: Vec<(SandboxId, Arc<Path>)> = (self.vms.iter())
            .filter_map(|(&sandbox, state)| match state {
                State::Running(running) => Some((sandbox, Arc::clone(&running.vsock))),
                State::Booting { .. } | State::Stopping { .. } => None,
            })
            .collect();
        let lost = self.lost.clone();
        self.boots.spawn(move |_| async move {
            let asked = running.into_iter().map(|(sandbox, vsock)| {
                let lost = lost.clone();
                async move {
                    if !machine::answers(&vsock, ANSWER).await {
                        let _ = lost.send(sandbox);
                    }
                }
            });
            join_all(asked).await;
        });
        // One that is still being stopped may look active.
        let broken: Vec<(SandboxId, Machine)> = (self.broken.iter())
            .filter(|sandbox| !self.vms.contains_key(sandbox))
            .map(|&sandbox| (sandbox, Machine::of(&self.config, sandbox)))
            .collect();
        if !broken.is_empty() {
            let risen = self.risen.clone();
            self.boots.spawn(move |_| async move {
                for (sandbox, machine) in broken {
                    if machine.active().await {
                        let _ = risen.send(sandbox);
                    }
                }
            });
        }
        self.queue_down();
    }

    /// Boots the VMs that are to be on and aren't.
    fn queue_down(&mut self) {
        let down: Vec<SandboxId> = (self.on.iter())
            .filter(|sandbox| !self.vms.contains_key(sandbox) && !self.queued.contains(sandbox))
            .copied()
            .collect();
        self.queued.extend(down);
        self.pump();
    }

    fn failing(&mut self, sandbox: SandboxId) -> bool {
        let Some(times) = self.failed.get_mut(&sandbox) else {
            return false;
        };
        times.retain(|at| at.elapsed() < FAILING);
        times.len() >= 2
    }
}
