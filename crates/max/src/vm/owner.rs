//! The task that owns the VMs: it boots the VMs that are to be on, attaches
//! to those a previous max left running on the same image, hands callers a
//! running VM, stops the VMs of stopped sandboxes, and boots again a VM
//! that ended. Nothing stops a VM for being idle.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, join_all};
use max_wire::SandboxId;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{info, warn};

use super::machine::{self, BOOT, Boot, Guest, Machine};
use super::{NoVm, Request, Seen, Vm, work};
use crate::config;
use crate::scope::Scope;

/// How often the VMs are asked whether they are still there, and the VMs
/// that are to be on and aren't are booted.
const SWEEP: Duration = Duration::from_secs(60);
/// How long a guest has to answer a sweep: one slow under its own load is
/// left alone, one silent this long is attached to again.
const ANSWER: Duration = Duration::from_secs(50);
/// Cold boots nobody waits for, at most at a time: after a deploy that
/// changes the image every VM boots again.
const BOOTS_AT_ONCE: usize = 4;
/// Two failed boots or exits within this boot the VM without the guest's
/// own units (`max.units=off`).
const FAILING: Duration = Duration::from_secs(30 * 60);

enum State {
    Booting {
        slot: usize,
        waiting: Vec<Waiter>,
        units: bool,
        attached: bool,
    },
    Running(Box<Running>),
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

struct Waiter {
    /// Whether to boot the VM if it turns out to have ended.
    boot: bool,
    reply: oneshot::Sender<Result<Vm, NoVm>>,
}

enum Unusable {
    Failed(String),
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
    /// `systemctl stop`s not yet taken by systemd; a boot of the same VM
    /// waits for its stop first, so the stop can't cancel it.
    stopping: HashMap<SandboxId, BoxFuture<'static, ()>>,
    /// The sandboxes whose VM is to be on.
    on: BTreeSet<SandboxId>,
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
    let mut service = Service {
        free: (0..config.slots.len()).rev().collect(),
        config,
        guest: Arc::new(guest),
        vms: HashMap::new(),
        boots: Scope::new(),
        booted,
        lost,
        stopping: HashMap::new(),
        on: BTreeSet::new(),
        queued: VecDeque::new(),
        cold: 0,
        failed: HashMap::new(),
    };
    let running = machine::running(&service.config).await;
    machine::unroot_ended(&service.config, &running);
    for sandbox in running {
        if on.contains(&sandbox) {
            service.attach(sandbox).await;
        } else {
            warn!(
                sandbox,
                "a VM runs whose sandbox is stopped; it is stopped too"
            );
            Machine::of(&service.config, sandbox).stopped().await;
        }
    }
    for sandbox in on {
        service.keep(sandbox);
    }
    let mut sweep = interval(SWEEP);
    sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(Request::Vm { sandbox, boot, reply }) => service.get(sandbox, boot, reply),
                Some(Request::Peek { sandbox, reply }) => {
                    let _ = reply.send(service.peek(sandbox));
                }
                Some(Request::Keep { sandbox }) => service.keep(sandbox),
                Some(Request::Stop { sandbox }) => service.stop(sandbox),
                Some(Request::Restart { sandbox }) => {
                    service.stop(sandbox);
                    service.keep(sandbox);
                }
                Some(Request::Shut { reply }) => {
                    service.shut().await;
                    let _ = reply.send(());
                }
                None => break,
            },
            Some((sandbox, result)) = booted_rx.recv() => service.booted(sandbox, result),
            Some(sandbox) = lost_rx.recv() => service.reattach(sandbox),
            _ = sweep.tick() => service.sweep(),
        }
    }
    // The VMs are left running, for the next max to attach to.
    service.boots.close(Duration::ZERO).await;
}

impl Service {
    fn get(&mut self, sandbox: SandboxId, boot: bool, reply: oneshot::Sender<Result<Vm, NoVm>>) {
        if boot {
            self.on.insert(sandbox);
        }
        match self.vms.get_mut(&sandbox) {
            Some(State::Running(running)) => {
                let _ = reply.send(Ok(running.lend()));
            }
            Some(State::Booting { waiting, .. }) => waiting.push(Waiter { boot, reply }),
            None if boot => self.start(sandbox, vec![Waiter { boot, reply }]),
            None => {
                let _ = reply.send(Err(NoVm::NotRunning));
            }
        }
    }

    fn peek(&self, sandbox: SandboxId) -> Seen {
        match self.vms.get(&sandbox) {
            Some(State::Running(running)) => Seen::Running(running.lend()),
            Some(State::Booting { .. }) => Seen::Booting,
            None if self.on.contains(&sandbox) => Seen::Down,
            None => Seen::Off,
        }
    }

    fn keep(&mut self, sandbox: SandboxId) {
        self.on.insert(sandbox);
        if !self.vms.contains_key(&sandbox) && !self.queued.contains(&sandbox) {
            self.queued.push_back(sandbox);
        }
        self.pump();
    }

    /// Stops `sandbox`'s VM and keeps it off. A boot under way is stopped
    /// when it is done.
    fn stop(&mut self, sandbox: SandboxId) {
        self.on.remove(&sandbox);
        self.queued.retain(|queued| *queued != sandbox);
        if let Some(State::Running(running)) = self.vms.get(&sandbox) {
            self.free.push(running.slot);
            self.vms.remove(&sandbox);
            let machine = Machine::of(&self.config, sandbox);
            self.stopping.insert(sandbox, machine.stop().boxed());
            info!(sandbox, "a VM is stopped");
        }
    }

    fn pump(&mut self) {
        while self.cold < BOOTS_AT_ONCE {
            let Some(sandbox) = self.queued.pop_front() else {
                return;
            };
            if !self.vms.contains_key(&sandbox) {
                self.start(sandbox, Vec::new());
            }
        }
    }

    fn start(&mut self, sandbox: SandboxId, waiting: Vec<Waiter>) {
        let Some(slot) = self.free.pop() else {
            warn!(
                sandbox,
                slots = self.config.slots.len(),
                "no slot is free for a VM"
            );
            for waiter in waiting {
                let _ = waiter.reply.send(Err(NoVm::Full));
            }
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
        let state = State::Booting {
            slot,
            waiting,
            units,
            attached: false,
        };
        self.vms.insert(sandbox, state);
        let (config, guest) = (Arc::clone(&self.config), Arc::clone(&self.guest));
        let booted = self.booted.clone();
        let stopping = self.stopping.remove(&sandbox);
        self.boots.spawn(move |_| async move {
            if let Some(stopping) = stopping {
                stopping.await;
            }
            let started = Instant::now();
            let slot = (slot, &config.slots[slot]);
            let booting = machine::boot(&config, &guest, sandbox, slot, units);
            let result = match timeout(BOOT + Duration::from_secs(10), booting).await {
                Ok(result) => result.map_err(|error| format!("{error:#}")),
                Err(_) => Err(format!("the VM didn't boot within {BOOT:?}")),
            };
            match &result {
                Ok(_) => {
                    info!(sandbox, tap = %slot.1.tap, took = ?started.elapsed(), "a VM booted")
                }
                Err(error) => warn!(sandbox, %error, "a VM didn't boot"),
            }
            let _ = booted.send((sandbox, result.map_err(Unusable::Failed)));
        });
    }

    /// Attaches to `sandbox`'s VM if it booted max's image and its slot is
    /// free; stops it otherwise, to be booted on the image max boots.
    async fn attach(&mut self, sandbox: SandboxId) {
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
        let boot = match usable {
            Ok(boot) => boot,
            Err(why) => {
                warn!(
                    sandbox,
                    why, "a VM that runs can't be attached to, and is stopped"
                );
                machine.stopped().await;
                return;
            }
        };
        let state = State::Booting {
            slot: boot.slot,
            waiting: Vec::new(),
            units: boot.units,
            attached: true,
        };
        self.vms.insert(sandbox, state);
        self.attaching(sandbox);
    }

    fn reattach(&mut self, sandbox: SandboxId) {
        let Some(State::Running(running)) = self.vms.remove(&sandbox) else {
            return;
        };
        warn!(
            sandbox,
            "a VM's guest doesn't answer; attaching to it again"
        );
        let state = State::Booting {
            slot: running.slot,
            waiting: Vec::new(),
            units: running.units,
            attached: true,
        };
        self.vms.insert(sandbox, state);
        self.attaching(sandbox);
    }

    fn attaching(&mut self, sandbox: SandboxId) {
        let (config, booted) = (Arc::clone(&self.config), self.booted.clone());
        self.boots.spawn(move |_| async move {
            let result = match machine::attach(&config, sandbox).await {
                Ok(Some(attached)) => {
                    info!(sandbox, "attached to a VM that runs");
                    Ok(attached)
                }
                Ok(None) => Err(Unusable::Gone),
                Err(error) => Err(Unusable::Failed(format!("{error:#}"))),
            };
            let _ = booted.send((sandbox, result));
        });
    }

    /// Stops every VM, for `vm-check` to end with.
    async fn shut(&mut self) {
        std::mem::take(&mut self.boots).close(Duration::ZERO).await;
        self.on.clear();
        self.queued.clear();
        self.cold = 0;
        for (sandbox, state) in std::mem::take(&mut self.vms) {
            let slot = match state {
                State::Booting { slot, .. } => slot,
                State::Running(running) => running.slot,
            };
            Machine::of(&self.config, sandbox).stopped().await;
            self.free.push(slot);
        }
    }

    fn booted(&mut self, sandbox: SandboxId, result: Result<Machine, Unusable>) {
        let Some(State::Booting {
            slot,
            waiting,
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
            Ok(machine) => {
                self.free.push(slot);
                self.stopping.insert(sandbox, machine.stop().boxed());
                for waiter in waiting {
                    let _ = waiter.reply.send(Err(NoVm::NotRunning));
                }
                return;
            }
            Err(unusable) => {
                let machine = Machine::of(&self.config, sandbox);
                self.free.push(slot);
                self.failed.entry(sandbox).or_default().push(Instant::now());
                if !units {
                    // Booted without its units and failed still: it waits
                    // for a caller or a start.
                    self.on.remove(&sandbox);
                }
                match unusable {
                    Unusable::Failed(error) => {
                        self.stopping.insert(sandbox, machine.stop().boxed());
                        for waiter in waiting {
                            let _ = waiter.reply.send(Err(NoVm::Failed(error.clone())));
                        }
                    }
                    Unusable::Gone => {
                        warn!(sandbox, "a VM that ran has ended by itself");
                        machine.unroot();
                        let (boot, rest): (Vec<_>, Vec<_>) =
                            waiting.into_iter().partition(|waiter| waiter.boot);
                        for waiter in rest {
                            let _ = waiter.reply.send(Err(NoVm::NotRunning));
                        }
                        if !boot.is_empty() {
                            self.start(sandbox, boot);
                        }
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
        for waiter in waiting {
            let _ = waiter.reply.send(Ok(running.lend()));
        }
        self.vms.insert(sandbox, State::Running(Box::new(running)));
    }

    fn sweep(&mut self) {
        self.stopping
            .retain(|_, stopping| stopping.as_mut().now_or_never().is_none());
        let running: Vec<(SandboxId, Arc<Path>)> = (self.vms.iter())
            .filter_map(|(&sandbox, state)| match state {
                State::Running(running) => Some((sandbox, Arc::clone(&running.vsock))),
                State::Booting { .. } => None,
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
