//! The conversation's own settings of the agent: its model, effort and
//! persona, in a file of the conversation's directory.
//!
//! The agent has no database. The file is in `/work`, so anything in the
//! VM can write it, Max included: who may change a setting by a command is
//! checked by the agent, and that is a convention, as everything in the VM
//! is the conversation's. What bounds a conversation is what max's `/llm`
//! takes.

use std::path::{Path, PathBuf};

use color_eyre::eyre::{Result, WrapErr};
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
}

fn file(work: &Path) -> PathBuf {
    work.join(FILE)
}

impl Settings {
    /// Reads the settings under `work`: the defaults if there is no file,
    /// or one that can't be read.
    pub(crate) async fn load(work: &Path) -> Self {
        let file = file(work);
        match tokio::fs::read(&file).await {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                warn!(file = %file.display(), %error, "the agent's settings aren't what it wrote: the defaults are used");
                Self::default()
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                warn!(file = %file.display(), %error, "the agent's settings can't be read: the defaults are used");
                Self::default()
            }
        }
    }

    /// Writes the settings under `work`, whole or not at all.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be written.
    pub(crate) async fn save(&self, work: &Path) -> Result<()> {
        let file = file(work);
        let written = async {
            if let Some(dir) = file.parent() {
                tokio::fs::create_dir_all(dir).await?;
            }
            let partial = file.with_extension("json.part");
            let json = serde_json::to_vec_pretty(self).expect("settings are JSON");
            tokio::fs::write(&partial, json).await?;
            tokio::fs::rename(&partial, &file).await
        };
        written
            .await
            .wrap_err_with(|| format!("writing {}", file.display()))
    }
}
