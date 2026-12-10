//! Background owner task for the VM service.
//!
//! Manages VM lifecycle transitions: booting the VMs that are to be on,
//! attaching to VMs from a previous Max instance that match the current guest
//! image, handing callers a running VM, and booting again one that ended. A
//! VM that is on stays on: nothing stops it for being idle.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use max_core::ids::ConversationId;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior, interval, timeout};
use tracing::{info, warn};

use super::machine::{self, BOOT, Boot, Booted, Guest, Machine};
use super::ssh::{self, Closes, Connection};
use super::{NoVm, Request, Vm, with_units, work};
use crate::config;
use crate::conversation::Signal;
use crate::scope::Scope;

/// Interval between sweeps for VMs whose connection closed and VMs that are
/// to be on and aren't.
const SWEEP: Duration = Duration::from_secs(60);
/// Cold boots that nobody waits for, at most at a time: after a deploy that
/// changes the guest image every VM boots again, and a boot is a few seconds
/// of several cores.
const BOOTS_AT_ONCE: usize = 4;
/// Window in which two boot failures or unexpected exits trigger a recovery
/// boot with resident units disabled (`max.units=off`).
const FAILING: Duration = Duration::from_secs(30 * 60);

enum State {
    /// Booting a new VM or attaching to an existing one.
    Booting {
        slot: usize,
        waiting: Waiting,
        /// Whether resident units are enabled for this boot.
        units: bool,
        /// Whether attaching to an already-running VM rather than cold-booting.
        attached: bool,
    },
    Running(Box<Running>),
}

struct Running {
    slot: usize,
    connection: Arc<Connection>,
    closes: Closes,
    /// Owns the SSH channel-closer task; cancelled when this VM handle is
    /// dropped.
    _tasks: Scope,
    work: Arc<Path>,
    /// Host path to the VM's hybrid vsock socket.
    vsock: Arc<Path>,
    /// Whether this VM was booted with resident units enabled.
    units: bool,
    /// NixOS version of the image the VM booted: max's own guest's, since it
    /// attaches to no VM of another image.
    version: Arc<str>,
}

impl Running {
    fn lend(&self) -> Vm {
        Vm {
            connection: Arc::clone(&self.connection),
            closes: self.closes.clone(),
            work: Arc::clone(&self.work),
            vsock: Arc::clone(&self.vsock),
            version: Arc::clone(&self.version),
        }
    }

    /// Returns whether the SSH connection has closed.
    fn dead(&self) -> bool {
        self.connection.is_closed()
    }
}

type Waiting = Vec<Waiter>;

/// Caller waiting for a booting or attaching VM.
struct Waiter {
    /// Whether to cold-boot the VM if attachment discovers it exited (e.g.
    /// `false` for `/status`).
    boot: bool,
    reply: oneshot::Sender<Result<Vm, NoVm>>,
}

/// Reason a boot or attach attempt did not yield a usable VM.
enum Unusable {
    /// Boot or SSH login failed.
    Failed(String),
    /// The previously running VM exited before we could attach.
    Gone,
}

struct Service {
    config: Arc<config::Vm>,
    guest: Arc<Guest>,
    signals: UnboundedSender<Signal>,
    vms: HashMap<ConversationId, State>,
    /// Stack of unoccupied slot indices.
    free: Vec<usize>,
    boots: Scope,
    booted: UnboundedSender<(ConversationId, Result<Booted, Unusable>)>,
    /// Pending non-blocking `systemctl stop` calls; a new boot for the same
    /// conversation awaits its entry first so the stop cannot cancel the start.
    stopping: HashMap<ConversationId, BoxFuture<'static, ()>>,
    /// Conversations whose VM is to be on: those max was told to keep on,
    /// those with resident systemd units, and those a caller asked a VM of.
    on: BTreeSet<ConversationId>,
    /// Conversations in `on` waiting for their turn to boot.
    queued: VecDeque<ConversationId>,
    /// Cold boots in flight.
    cold: usize,
    /// Recent boot/exit failure timestamps per conversation.
    failed: HashMap<ConversationId, Vec<Instant>>,
}

pub(super) async fn run(
    config: Arc<config::Vm>,
    guest: Guest,
    signals: UnboundedSender<Signal>,
    mut requests: UnboundedReceiver<Request>,
) {
    let (booted, mut booted_rx) = mpsc::unbounded_channel();
    let dir = config.dir.clone();
    let mut service = Service {
        free: (0..config.slots.len()).rev().collect(),
        config,
        guest: Arc::new(guest),
        signals,
        vms: HashMap::new(),
        boots: Scope::new(),
        booted,
        stopping: HashMap::new(),
        on: BTreeSet::new(),
        queued: VecDeque::new(),
        cold: 0,
        failed: HashMap::new(),
    };
    // Re-attach to compatible VMs left running by a previous Max instance and
    // clean up GC roots for VMs that are no longer active.
    let running = machine::running(&service.config).await;
    machine::unroot_ended(&service.config, &running);
    for conversation in running {
        service.attach(conversation).await;
    }
    // The VMs of conversations with resident units are on whether or not
    // max serves a chat of theirs.
    let had = tokio::task::spawn_blocking(move || with_units(&dir))
        .await
        .unwrap_or_default();
    for conversation in had {
        service.keep(conversation);
    }
    let mut sweep = interval(SWEEP);
    sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(Request::Vm { conversation, boot, reply }) => {
                    service.get(conversation, boot, reply);
                }
                Some(Request::Keep { conversation }) => service.keep(conversation),
                Some(Request::Shut { reply }) => {
                    service.shut().await;
                    let _ = reply.send(());
                }
                None => break,
            },
            Some((conversation, result)) = booted_rx.recv() => service.booted(conversation, result),
            _ = sweep.tick() => service.sweep(),
        }
    }
    // Leave running VMs alive so the next Max instance can attach to them.
    service.boots.close(Duration::ZERO).await;
}

impl Service {
    fn get(
        &mut self,
        conversation: ConversationId,
        boot: bool,
        reply: oneshot::Sender<Result<Vm, NoVm>>,
    ) {
        if boot {
            self.on.insert(conversation);
        }
        match self.vms.get_mut(&conversation) {
            Some(State::Running(running)) => {
                if !running.dead() {
                    let _ = reply.send(Ok(running.lend()));
                    return;
                }
                self.reattach(conversation, vec![Waiter { boot, reply }]);
                return;
            }
            Some(State::Booting { waiting, .. }) => {
                waiting.push(Waiter { boot, reply });
                return;
            }
            None => {}
        }
        if boot {
            self.start(conversation, vec![Waiter { boot, reply }]);
        } else {
            let _ = reply.send(Err(NoVm::NotRunning));
        }
    }

    /// Has `conversation`'s VM on from now: boots it when its turn comes, and
    /// again whenever it has ended.
    fn keep(&mut self, conversation: ConversationId) {
        self.on.insert(conversation);
        self.queue(conversation);
        self.pump();
    }

    fn queue(&mut self, conversation: ConversationId) {
        if !self.vms.contains_key(&conversation) && !self.queued.contains(&conversation) {
            self.queued.push_back(conversation);
        }
    }

    /// Boots queued VMs while fewer than [`BOOTS_AT_ONCE`] cold boots run.
    fn pump(&mut self) {
        while self.cold < BOOTS_AT_ONCE {
            let Some(conversation) = self.queued.pop_front() else {
                return;
            };
            if !self.vms.contains_key(&conversation) {
                self.start(conversation, Vec::new());
            }
        }
    }

    /// Boots `conversation`'s VM for `waiting`, disabling resident units if it
    /// has failed twice within [`FAILING`].
    fn start(&mut self, conversation: ConversationId, waiting: Waiting) {
        let Some(slot) = self.free.pop() else {
            warn!(%conversation, slots = self.config.slots.len(), "no slot is free for a VM");
            for waiter in waiting {
                let _ = waiter.reply.send(Err(NoVm::Full));
            }
            return;
        };
        self.cold += 1;
        let units = !self.failing(conversation);
        if !units {
            warn!(%conversation, "booting a VM without Max's units: it failed twice lately");
            self.failed.remove(&conversation);
        }
        self.vms.insert(
            conversation,
            State::Booting {
                slot,
                waiting,
                units,
                attached: false,
            },
        );
        let (config, guest, booted) = (
            Arc::clone(&self.config),
            Arc::clone(&self.guest),
            self.booted.clone(),
        );
        let stopping = self.stopping.remove(&conversation);
        self.boots.spawn(move |_| async move {
            // Wait for any in-flight `systemctl stop` to be queued by systemd
            // before starting, so the stop cannot cancel this boot.
            if let Some(stopping) = stopping {
                stopping.await;
            }
            let started = Instant::now();
            let slot = (slot, &config.slots[slot]);
            let booting = machine::boot(&config, &guest, conversation, slot, units);
            let result = match timeout(BOOT + Duration::from_secs(10), booting).await {
                Ok(result) => result.map_err(|error| format!("{error:#}")),
                Err(_) => Err(format!("the VM didn't boot within {BOOT:?}")),
            };
            match &result {
                Ok(_) => {
                    info!(%conversation, tap = %slot.1.tap, took = ?started.elapsed(), "a VM booted")
                }
                Err(error) => warn!(%conversation, %error, "a VM didn't boot"),
            }
            let _ = booted.send((conversation, result.map_err(Unusable::Failed)));
        });
    }

    /// Attaches to an already-running VM for `conversation` if its `boot.json`
    /// matches `self.config.guest` and its slot is available; otherwise stops
    /// it so the next demand boots a fresh VM on the current guest image.
    async fn attach(&mut self, conversation: ConversationId) {
        let machine = Machine::of(&self.config, conversation);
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
                warn!(%conversation, why, "a VM that runs can't be attached to, and is stopped");
                machine.stopped().await;
                return;
            }
        };
        self.vms.insert(
            conversation,
            State::Booting {
                slot: boot.slot,
                waiting: Vec::new(),
                units: boot.units,
                attached: true,
            },
        );
        self.attaching(conversation);
    }

    /// Re-attaches to `conversation`'s VM after its SSH connection drops (for
    /// example, if guest `sshd` restarted). If the VM is unreachable it is
    /// stopped; if it already exited, waiters requesting a boot trigger a fresh
    /// start.
    fn reattach(&mut self, conversation: ConversationId, waiting: Waiting) {
        let Some(State::Running(running)) = self.vms.remove(&conversation) else {
            return;
        };
        warn!(%conversation, "the connection to a VM is gone; attaching to it again");
        let (slot, units) = (running.slot, running.units);
        drop(running);
        self.vms.insert(
            conversation,
            State::Booting {
                slot,
                waiting,
                units,
                attached: true,
            },
        );
        self.attaching(conversation);
    }

    /// Spawns a background task to attach to `conversation`'s VM and report
    /// the outcome on `self.booted`.
    fn attaching(&mut self, conversation: ConversationId) {
        let (config, booted) = (Arc::clone(&self.config), self.booted.clone());
        self.boots.spawn(move |_| async move {
            let result = match machine::attach(&config, conversation).await {
                Ok(Some(booted)) => {
                    info!(%conversation, "attached to a VM that runs");
                    Ok(booted)
                }
                Ok(None) => {
                    warn!(%conversation, "a VM that ran has ended by itself");
                    Err(Unusable::Gone)
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    warn!(%conversation, error, "couldn't attach to a VM");
                    Err(Unusable::Failed(error))
                }
            };
            let _ = booted.send((conversation, result));
        });
    }

    /// Stops all tracked VMs synchronously (used by `vm-check` on exit).
    async fn shut(&mut self) {
        std::mem::replace(&mut self.boots, Scope::new())
            .close(Duration::ZERO)
            .await;
        self.on.clear();
        self.queued.clear();
        self.cold = 0;
        for (conversation, state) in std::mem::take(&mut self.vms) {
            let slot = match state {
                State::Booting { slot, .. } => slot,
                State::Running(running) => running.slot,
            };
            Machine::of(&self.config, conversation).stopped().await;
            self.free.push(slot);
        }
    }

    fn booted(&mut self, conversation: ConversationId, result: Result<Booted, Unusable>) {
        let Some(State::Booting {
            slot,
            waiting,
            units,
            attached,
        }) = self.vms.remove(&conversation)
        else {
            return;
        };
        if !attached {
            self.cold -= 1;
            self.pump();
        }
        let Booted {
            machine,
            connection,
        } = match result {
            Ok(booted) => booted,
            Err(unusable) => {
                let machine = Machine::of(&self.config, conversation);
                self.free.push(slot);
                self.fail(conversation);
                if !units {
                    // Recovery boot without units also failed; stop booting it
                    // on sweeps and wait for a caller to ask for it instead.
                    self.on.remove(&conversation);
                }
                match unusable {
                    Unusable::Failed(error) => {
                        // Ensure any partially booted or unattachable VM is stopped.
                        self.stopping.insert(conversation, machine.stop().boxed());
                        for waiter in waiting {
                            let _ = waiter.reply.send(Err(NoVm::Failed(error.clone())));
                        }
                    }
                    Unusable::Gone => {
                        // The unit already exited. Cold-boot for waiters that
                        // requested a boot and return `NotRunning` to the rest;
                        // a VM that is to be on boots at the next sweep.
                        machine.unroot();
                        let (boot, rest): (Waiting, Waiting) =
                            waiting.into_iter().partition(|waiter| waiter.boot);
                        for waiter in rest {
                            let _ = waiter.reply.send(Err(NoVm::NotRunning));
                        }
                        if !boot.is_empty() {
                            self.start(conversation, boot);
                        }
                    }
                }
                return;
            }
        };
        let connection = Arc::new(connection);
        let (closes, closed) = mpsc::unbounded_channel();
        let mut tasks = Scope::new();
        tasks.spawn(move |_| ssh::closer(closed));
        let vsock = machine.dir.join(machine::VSOCK).into();
        let running = Running {
            slot,
            connection,
            closes,
            _tasks: tasks,
            work: work(&self.config.dir, conversation).into(),
            vsock,
            units,
            version: self.guest.version.as_str().into(),
        };
        for waiter in waiting {
            let _ = waiter.reply.send(Ok(running.lend()));
        }
        self.vms
            .insert(conversation, State::Running(Box::new(running)));
        // Notify the conversation once on a fresh unitless recovery boot.
        if !units && !attached {
            let text = "这个群的 VM 最近两次没开起来，或者开着开着自己停了，这次开机就没装 /work/.max/systemd 里的 unit。多半是哪个 unit 的问题：用 systemctl、journalctl 查清楚、改好，再跑 maxx units apply。".to_owned();
            let _ = self.signals.send(Signal::Vm { conversation, text });
        }
    }

    /// Re-attaches to VMs with closed SSH connections and queues the VMs that
    /// are to be on and aren't.
    fn sweep(&mut self) {
        // Drop completed `systemctl stop --no-block` futures.
        self.stopping
            .retain(|_, stopping| stopping.as_mut().now_or_never().is_none());
        let lost: Vec<ConversationId> = self
            .vms
            .iter()
            .filter(|(_, state)| matches!(state, State::Running(running) if running.dead()))
            .map(|(&conversation, _)| conversation)
            .collect();
        for conversation in lost {
            self.reattach(conversation, Vec::new());
        }
        let down: Vec<ConversationId> = self
            .on
            .iter()
            .filter(|conversation| !self.vms.contains_key(conversation))
            .copied()
            .collect();
        for conversation in down {
            self.queue(conversation);
        }
        self.pump();
    }

    fn fail(&mut self, conversation: ConversationId) {
        self.failed
            .entry(conversation)
            .or_default()
            .push(Instant::now());
    }

    /// Returns whether `conversation` has failed at least twice within [`FAILING`].
    fn failing(&mut self, conversation: ConversationId) -> bool {
        let Some(times) = self.failed.get_mut(&conversation) else {
            return false;
        };
        times.retain(|at| at.elapsed() < FAILING);
        times.len() >= 2
    }
}
