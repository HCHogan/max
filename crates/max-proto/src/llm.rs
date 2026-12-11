//! What `GET /llm` says to an agent that runs Max's turns: the models a
//! turn may be on and how each is called.
//!
//! This is HTTP, not Varlink: `/llm` is where a model's own protocol is
//! spoken, and its catalog is beside it. The answer's other fields are for
//! the background agents' wrapper (`nix/fx.sh`).

use max_core::item::Protocol;
use serde::{Deserialize, Serialize};

/// The part of `GET /llm`'s answer an agent reads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct About {
    pub turn: Turn,
    /// The classifier's model, one of `turn.models`, if it is configured
    /// there.
    #[serde(default)]
    pub intent: Option<Intent>,
}

/// The model the classifier asks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    /// As `provider/model`.
    pub model: String,
    pub effort: Option<String>,
}

/// The models of turns.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    /// The model a turn is on when its conversation chose none, as
    /// `provider/model`.
    pub model: String,
    /// The reasoning effort that goes with it, if one is set.
    pub effort: Option<String>,
    /// Every model a conversation may choose.
    pub models: Vec<Model>,
}

/// A model, and how a turn calls it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Model {
    /// The name it is called by at `/llm` and chosen by: `provider/model`.
    pub model: String,
    /// The protocol it speaks, which says the path under `/llm`.
    pub protocol: Protocol,
    /// Context window in tokens.
    pub window: u32,
    pub max_output: Option<u32>,
    /// Whether it takes video.
    pub video: bool,
    /// Retries after a failed attempt that said nothing yet.
    pub retries: u32,
    /// Seconds an idle turn on it stays open: its provider's prompt cache
    /// lasts that long.
    pub idle_window_secs: u64,
    /// Seconds `/llm` waits for the model's next chunk before it gives up.
    pub stream_idle_timeout_secs: u64,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// Whether its server wants explicit cache breakpoints (Chat).
    pub cache_breakpoints: bool,
    /// Whether its prompt cache is asked to last an hour (Messages).
    pub cache_hour: bool,
}
