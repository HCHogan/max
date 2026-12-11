//! `io.maxx.Agent`: what the programs of a conversation ask its agent, at
//! a socket of the VM's own (`/run/max/agent.sock`).
//!
//! max serves none of it and knows none of it: a wake is the agent's to
//! keep and to act on. See `docs/design/vm-and-jobs.md`.

use zlink::{ReplyError, introspect, proxy};

/// The interface's name.
pub const INTERFACE: &str = "io.maxx.Agent";

/// The most characters of a wake's source.
pub const SOURCE_CHARS: usize = 64;

/// Why a call wasn't answered.
#[derive(Debug, Clone, PartialEq, Eq, ReplyError, introspect::ReplyError)]
#[zlink(interface = "io.maxx.Agent")]
pub enum Refused {
    /// The agent takes no wake now: the conversation is stopped, or the
    /// agent is stopping.
    Unavailable,
    /// What was given isn't a wake: no text, or no source or one over
    /// [`SOURCE_CHARS`].
    Invalid,
}

/// The calls of `io.maxx.Agent`.
#[proxy("io.maxx.Agent")]
pub trait Agent {
    /// Wakes Max with `text`, which only he reads, named `source`. With
    /// `rows`, the wake is for those rows of the ledger: they start the
    /// turn with it, and a wake for rows a model has all seen by then wakes
    /// nobody. Answered when the agent has kept the wake.
    async fn wake(
        &mut self,
        text: &str,
        source: &str,
        rows: &[i64],
    ) -> zlink::Result<Result<(), Refused>>;
}
