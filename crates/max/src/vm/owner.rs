//! Background owner task for the VM service.
//!
//! Manages VM lifecycle transitions: booting on demand, attaching to VMs from
//! a previous Max instance that match the current guest image, lending leases
//! to callers, evicting idle VMs when slots are full, and keeping VMs with
//! resident systemd units running.

use std::collections::{BTreeSet, HashMap};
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
use super::{NoVm, Request, Vm, busy, idle, units, with_units, work};
use crate::config;
use crate::conversation::Signal;
use crate::scope::Scope;

/// Interval between sweeps for idle/dead VMs and restarting downed kept VMs.
const SWEEP: Duration = Duration::from_secs(60);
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
    machine: Machine,
    connection: Arc<Connection>,
    closes: Closes,
    /// Owns the SSH channel-closer and background-job probe tasks; cancelled
    /// when this VM handle is dropped.
    _tasks: Scope,
    work: Arc<Path>,
    /// Host path to the VM's hybrid vsock socket.
    vsock: Arc<Path>,
    lent: Arc<()>,
    idle_since: Instant,
    /// Timestamp of the last probe reporting active background jobs in the guest.
    busy: Option<Instant>,
    /// Whether this VM was booted with resident units enabled.
    units: bool,
}

impl Running {
    fn lend(&mut self) -> Vm {
        self.idle_since = Instant::now();
        Vm {
            connection: Arc::clone(&self.connection),
            closes: self.closes.clone(),
            work: Arc::clone(&self.work),
            vsock: Arc::clone(&self.vsock),
            _lent: Arc::clone(&self.lent),
        }
    }

    fn lent(&self) -> bool {
        Arc::strong_count(&self.lent) > 1
    }

    /// Returns whether the guest reported an active background job within the
    /// last two sweep intervals.
    fn busy(&self) -> bool {
        self.busy.is_some_and(|said| said.elapsed() < 2 * SWEEP)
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
    idle: Duration,
    vms: HashMap<ConversationId, State>,
    /// Stack of unoccupied slot indices.
    free: Vec<usize>,
    boots: Scope,
    booted: UnboundedSender<(ConversationId, Result<Booted, Unusable>)>,
    /// Pending non-blocking `systemctl stop` calls; a new boot for the same
    /// conversation awaits its entry first so the stop cannot cancel the start.
    stopping: HashMap<ConversationId, BoxFuture<'static, ()>>,
    /// Channel receiving busy heartbeats from per-VM background-job probes.
    busy: UnboundedSender<ConversationId>,
    /// Conversations kept running because they have resident systemd units.
    kept: BTreeSet<ConversationId>,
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
    let (busy, mut busy_rx) = mpsc::unbounded_channel();
    let dir = config.dir.clone();
    let mut service = Service {
        idle: idle(&config),
        free: (0..config.slots.len()).rev().collect(),
        config,
        guest: Arc::new(guest),
        signals,
        vms: HashMap::new(),
        boots: Scope::new(),
        booted,
        stopping: HashMap::new(),
        busy,
        kept: BTreeSet::new(),
        failed: HashMap::new(),
    };
    // Re-attach to compatible VMs left running by a previous Max instance and
    // clean up GC roots for VMs that are no longer active.
    match machine::running(&service.config).await {
        Ok(running) => {
            machine::unroot_ended(&service.config, &running);
            for conversation in running {
                service.attach(conversation).await;
            }
        }
        Err(error) => warn!(
            error = format!("{error:#}"),
            "couldn't list the VMs that run"
        ),
    }
    // Restore kept-alive VMs for conversations with resident units.
    let had = tokio::task::spawn_blocking(move || with_units(&dir))
        .await
        .unwrap_or_default();
    for conversation in had.into_iter().take(service.config.kept) {
        service.kept.insert(conversation);
        if !service.vms.contains_key(&conversation) {
            service.start(conversation, Vec::new());
        }
    }
    let mut sweep = interval(SWEEP);
    sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some(Request::Vm { conversation, boot, reply }) => {
                    service.get(conversation, boot, reply);
                }
                Some(Request::Shut { reply }) => {
                    service.shut().await;
                    let _ = reply.send(());
                }
                None => break,
            },
            Some((conversation, result)) = booted_rx.recv() => service.booted(conversation, result),
            Some(conversation) = busy_rx.recv() => service.busy(conversation),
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

    /// Marks `conversation`'s VM as active due to running background jobs.
    fn busy(&mut self, conversation: ConversationId) {
        if let Some(State::Running(running)) = self.vms.get_mut(&conversation) {
            let now = Instant::now();
            running.idle_since = now;
            running.busy = Some(now);
        }
    }

    /// Boots `conversation`'s VM for `waiting`, disabling resident units if it
    /// has failed twice within [`FAILING`].
    fn start(&mut self, conversation: ConversationId, waiting: Waiting) {
        let Some(slot) = self
            .free
            .pop()
            .or_else(|| evict(&mut self.vms, &self.kept, &mut self.stopping))
        else {
            for waiter in waiting {
                let _ = waiter.reply.send(Err(NoVm::Full));
            }
            return;
        };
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
                    // Recovery boot without units also failed; stop auto-restarting
                    // on sweeps and wait for an explicit tool demand instead.
                    self.kept.remove(&conversation);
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
                        // kept VMs restart on the next sweep.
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
        // Background jobs do not hold a `Vm` lease, so poll the guest to keep
        // it from being treated as idle. Resident units under
        // `/work/.max/systemd` are handled separately via `self.kept`.
        let (asked, said) = (Arc::clone(&connection), self.busy.clone());
        tasks.spawn(move |stop| async move {
            let mut every = interval(SWEEP);
            every.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = stop.cancelled() => return,
                    _ = every.tick() => {}
                }
                if busy(&asked).await && said.send(conversation).is_err() {
                    return;
                }
            }
        });
        let vsock = machine.dir.join(machine::VSOCK).into();
        let mut running = Running {
            slot,
            machine,
            connection,
            closes,
            _tasks: tasks,
            work: work(&self.config.dir, conversation).into(),
            vsock,
            lent: Arc::new(()),
            idle_since: Instant::now(),
            busy: None,
            units,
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

    /// Refreshes the `kept` set from `/work/.max/systemd`, stops idle non-kept
    /// VMs, re-attaches to VMs with closed SSH connections, and starts downed
    /// kept VMs.
    fn sweep(&mut self) {
        let now = Instant::now();
        // `/work/.max/systemd` only changes while the VM runs; scan directly.
        for (&conversation, state) in &self.vms {
            if let State::Running(running) = state {
                let has = !units(&running.work).is_empty();
                let was = self.kept.contains(&conversation);
                match (
                    was,
                    keep(&mut self.kept, self.config.kept, conversation, has),
                ) {
                    (false, true) => info!(%conversation, "a VM is kept on for its units"),
                    (true, false) => info!(%conversation, "a VM is no longer kept on"),
                    _ => {}
                }
            }
        }
        // Drop completed `systemctl stop --no-block` futures.
        self.stopping
            .retain(|_, stopping| stopping.as_mut().now_or_never().is_none());
        let mut lost = Vec::new();
        self.vms.retain(|conversation, state| {
            let State::Running(running) = state else {
                return true;
            };
            let kept = self.kept.contains(conversation);
            let keep = if running.dead() {
                lost.push(*conversation);
                return true;
            } else if running.lent() {
                running.idle_since = now;
                true
            } else if !kept && now >= running.idle_since + self.idle {
                info!(%conversation, "stopped an idle VM");
                false
            } else {
                true
            };
            if !keep {
                self.stopping
                    .insert(*conversation, running.machine.stop().boxed());
                self.free.push(running.slot);
            }
            keep
        });
        for conversation in lost {
            self.reattach(conversation, Vec::new());
        }
        let down: Vec<ConversationId> = self
            .kept
            .iter()
            .filter(|conversation| !self.vms.contains_key(conversation))
            .copied()
            .collect();
        for conversation in down {
            self.start(conversation, Vec::new());
        }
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

/// Updates `kept` for `conversation` based on whether it `has` resident units,
/// respecting the `most` cap. Returns whether `conversation` is now kept.
/// Conversations beyond `most` are not kept and stop when idle.
fn keep(
    kept: &mut BTreeSet<ConversationId>,
    most: usize,
    conversation: ConversationId,
    has: bool,
) -> bool {
    if !has {
        kept.remove(&conversation);
        false
    } else if kept.contains(&conversation) || kept.len() < most {
        kept.insert(conversation);
        true
    } else {
        false
    }
}

/// Evicts the least-recently-used VM that is neither lent, busy, nor kept,
/// returning its freed slot index.
fn evict(
    vms: &mut HashMap<ConversationId, State>,
    kept: &BTreeSet<ConversationId>,
    stopping: &mut HashMap<ConversationId, BoxFuture<'static, ()>>,
) -> Option<usize> {
    let (&conversation, _) = vms
        .iter()
        .filter(|(conversation, _)| !kept.contains(conversation))
        .filter_map(|(conversation, state)| match state {
            State::Running(running) if !running.lent() && !running.busy() => {
                Some((conversation, running.idle_since))
            }
            _ => None,
        })
        .min_by_key(|(_, idle_since)| *idle_since)?;
    let Some(State::Running(running)) = vms.remove(&conversation) else {
        return None;
    };
    info!(%conversation, "stopped a VM to make room");
    stopping.insert(conversation, running.machine.stop().boxed());
    Some(running.slot)
}
