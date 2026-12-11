//! The conversation's own settings of the agent, its model, effort,
//! persona and idle window, where the context it projects begins, and the
//! classifier's setting, in files of the conversation's directory.
//!
//! The agent has no database. The file is in `/work`, so anything in the
//! VM can write it, Max included: who may change a setting by a command is
//! checked by the agent, and that is a convention, as everything in the VM
//! is the conversation's. What bounds a conversation is what max's `/llm`
//! takes.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr};
use max_core::ids::MessageId;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// Where the settings are, under the conversation's directory.
const FILE: &str = ".max/agent.json";

/// What a conversation set for its agent; what is `None` follows the
/// default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Settings {
    /// The model of turns, as `provider/model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) persona: Option<String>,
    /// Seconds a turn that waits for the chat stays open (`/idle`); as
    /// long as the prompt cache of the model's provider lasts if unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) idle_window_secs: Option<u64>,
}

/// Where the beginning of the context is kept, under the conversation's
/// directory.
const CONTEXT: &str = ".max/context.json";

/// Where the chat's tail begins in a turn's base: after the later of the
/// two rows, and among the agent's own wakes after the later of the two.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Tail {
    /// The last row a tail over its budget was cut at: what is cut stays
    /// cut, so that the next turn's base begins as this one's did and the
    /// provider's cache of it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tail_after: Option<MessageId>,
    /// The row of the `/clear` that is in force, which a base begins after.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cleared_upto: Option<MessageId>,
    /// The last of the agent's own wakes that was cut with `tail_after`:
    /// a base has those after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) tail_after_wake: Option<i64>,
    /// The last wake before the `/clear` that is in force.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cleared_upto_wake: Option<i64>,
}

impl Tail {
    /// Reads where the context begins under `work`: at the ledger's
    /// beginning if there is no file, or one that can't be read.
    pub(crate) async fn load(work: &Path) -> Self {
        load(work, CONTEXT).await
    }

    /// Writes where the context begins under `work`, whole or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub(crate) async fn save(&self, work: &Path) -> Result<()> {
        save(work, CONTEXT, self).await
    }
}

/// Where the classifier's own setting is, under the conversation's
/// directory.
const JUDGE: &str = ".max/intent.json";

/// What a conversation set for the classifier; what is `None` follows the
/// default.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Judging {
    /// Whether the classifier may wake Max (`/proactive`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) proactive: Option<bool>,
}

/// Reads `name` under `work`: the defaults if there is no file, or one that
/// can't be read.
async fn load<T: Default + DeserializeOwned>(work: &Path, name: &str) -> T {
    let file = work.join(name);
    match tokio::fs::read(&file).await {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            warn!(file = %file.display(), %error, "the settings aren't what was written: the defaults are used");
            T::default()
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => T::default(),
        Err(error) => {
            warn!(file = %file.display(), %error, "the settings can't be read: the defaults are used");
            T::default()
        }
    }
}

/// Writes `settings` as `name` under `work`, whole or not at all.
async fn save<T: Serialize>(work: &Path, name: &str, settings: &T) -> Result<()> {
    let file: PathBuf = work.join(name);
    let written = async {
        if let Some(dir) = file.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        let partial = file.with_extension("json.part");
        let json = serde_json::to_vec_pretty(settings).expect("settings are JSON");
        tokio::fs::write(&partial, json).await?;
        tokio::fs::rename(&partial, &file).await
    };
    written
        .await
        .wrap_err_with(|| format!("writing {}", file.display()))
}

impl Settings {
    /// Reads the settings under `work`: the defaults if there is no file,
    /// or one that can't be read.
    pub(crate) async fn load(work: &Path) -> Self {
        load(work, FILE).await
    }

    /// Writes the settings under `work`, whole or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub(crate) async fn save(&self, work: &Path) -> Result<()> {
        save(work, FILE, self).await
    }
}

impl Judging {
    /// Reads the classifier's setting under `work`.
    pub(crate) async fn load(work: &Path) -> Self {
        load(work, JUDGE).await
    }

    /// Writes the classifier's setting under `work`, whole or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub(crate) async fn save(&self, work: &Path) -> Result<()> {
        save(work, JUDGE, self).await
    }
}
