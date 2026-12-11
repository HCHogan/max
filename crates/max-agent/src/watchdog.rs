//! systemd's watchdog over the unit of the agent, and of the classifier.
//!
//! Each unit has `WatchdogSec=` (`nix/guest.nix`): systemd kills the
//! program and starts it again when it hasn't heard from it for that long.
//! The program says that it is there each time its loops come round, so one
//! that waits for something that never comes, as a call max doesn't answer,
//! is not left as it is. Without systemd's variables, as in a test or a run
//! by hand, nothing is sent.

use std::future::pending;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::time::Duration;

use tokio::time::{Interval, MissedTickBehavior, interval};
use tracing::warn;

/// Where systemd is told of the unit, and how often it wants to hear.
#[derive(Clone, Debug, Default)]
pub struct Watchdog {
    /// systemd's socket for the unit's notifications (`NOTIFY_SOCKET`).
    socket: Option<PathBuf>,
    /// A third of the unit's `WatchdogSec=` (`WATCHDOG_USEC`).
    every: Option<Duration>,
}

impl Watchdog {
    /// The watchdog systemd started the process under, if it did.
    #[must_use]
    pub fn of_the_unit() -> Self {
        // A socket in the abstract namespace is what a user's manager gives;
        // the agent's unit is the system's, whose socket is a file.
        let socket = std::env::var_os("NOTIFY_SOCKET")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        let every = std::env::var("WATCHDOG_USEC").ok();
        let every = every.and_then(|micros| micros.parse::<u64>().ok());
        Self {
            every: every
                .filter(|_| socket.is_some())
                .map(|micros| Duration::from_micros(micros / 3)),
            socket,
        }
    }

    /// The times a loop is to say that the program is there.
    pub(crate) fn beats(&self) -> Beats {
        Beats(self.every.map(|every| {
            let mut beats = interval(every);
            beats.set_missed_tick_behavior(MissedTickBehavior::Delay);
            beats
        }))
    }

    /// Tells systemd that the process has started.
    pub(crate) fn ready(&self) {
        self.tell("READY=1");
    }

    /// Tells systemd that the process is there.
    pub(crate) fn beat(&self) {
        if self.every.is_some() {
            self.tell("WATCHDOG=1");
        }
    }

    fn tell(&self, state: &str) {
        let Some(socket) = &self.socket else {
            return;
        };
        let sent = UnixDatagram::unbound().and_then(|from| from.send_to(state.as_bytes(), socket));
        if let Err(error) = sent {
            warn!(%error, state, "couldn't tell systemd of the unit");
        }
    }
}

/// The times the watchdog is to hear of the program, for a loop's `select!`.
pub(crate) struct Beats(Option<Interval>);

impl Beats {
    /// The next of them; never, with nobody watching. Cancel safe, as an
    /// interval's tick is.
    pub(crate) async fn tick(&mut self) {
        match &mut self.0 {
            Some(beats) => {
                beats.tick().await;
            }
            None => pending().await,
        }
    }
}
