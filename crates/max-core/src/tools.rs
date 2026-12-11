//! The one tool exposed to the LLM, `shell`.
//!
//! Keeping the tool list fixed across every request maximizes prompt-cache
//! prefix reuse. A command runs inside the conversation's VM, where Max's
//! own tools are the commands of `maxx`.

use std::sync::LazyLock;

use serde::Deserialize;

use crate::ids::CallId;
use crate::item::ToolCall;
use crate::limits::{BACKGROUND_TIME, BACKGROUND_TIME_MAX, RUN_TIME, RUN_TIME_MAX, SHOWN_BYTES};

/// Tool name for executing shell commands in the VM.
pub const SHELL: &str = "shell";

/// Tool declaration included in every model request.
#[derive(Debug)]
pub struct ToolSpec {
    /// Tool name exposed to the model.
    pub name: &'static str,
    /// Tool description interpolated once from [`crate::limits`].
    pub description: String,
    /// JSON Schema for tool arguments.
    pub parameters: &'static str,
}

/// Static tool declarations sent in fixed order with every model request.
pub static TOOLS: LazyLock<[ToolSpec; 1]> = LazyLock::new(|| {
    let run = RUN_TIME.as_secs();
    let run_max = RUN_TIME_MAX.as_millis();
    let shown = SHOWN_BYTES >> 10;
    let half = shown / 2;
    let background = BACKGROUND_TIME.as_secs() / 3600;
    let background_max = BACKGROUND_TIME_MAX.as_millis();
    [ToolSpec {
        name: SHELL,
        description: format!(
            "Runs a command with bash -lc in this chat's VM: its exit status and its output, stdout and \
                stderr together. Max's own tools are commands there, maxx <tool>; see them in the system \
                prompt. {run} seconds by default, timeout_ms at most {run_max}. An output over \
                {shown} KiB comes back as {half} KiB of its head and as much of its tail, the whole of it in \
                the file under /work/.max/out/ that the result names. The command gets no input: run nothing \
                interactive. A command not done at its limit is stopped. With background true it runs in the \
                background instead, as a unit of the VM's systemd whose name, max-job-…, comes back at once; \
                {background} hours by default, timeout_ms at most {background_max}; when it ends, its exit \
                status and the end of its output come back to you as [max-job-… 完成]."
        ),
        parameters: r#"{"type":"object","properties":{"command":{"type":"string"},"workdir":{"type":"string","description":"/work by default"},"timeout_ms":{"type":"integer","minimum":1},"background":{"type":"boolean","description":"run in the background and tell you when it ends; false by default"}},"required":["command"]}"#,
    }]
});

/// A validated tool call ready for execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// Provider-assigned call identifier.
    pub id: CallId,
    /// Parsed tool invocation.
    pub tool: Tool,
}

/// Parsed arguments of a `shell` call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tool {
    /// The command, run via `bash -lc`.
    pub command: String,
    /// Optional working directory (defaults to `/work`).
    pub workdir: Option<String>,
    /// Optional wall-clock timeout override in milliseconds.
    pub timeout_ms: Option<u64>,
    /// Run detached as a background systemd unit and wake Max on exit.
    pub background: bool,
}

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    workdir: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
}

/// Validation error returned directly to the model as a synthetic tool error
/// without executing the call.
#[derive(Debug, thiserror::Error)]
pub enum Malformed {
    /// JSON deserialization failed for the tool's argument schema.
    #[error("{tool}'s arguments are wrong: {error}")]
    Arguments {
        /// Target tool name.
        tool: &'static str,
        /// Underlying JSON deserialization error.
        error: serde_json::Error,
    },
    /// The required `command` string was blank.
    #[error("{tool}: {field} is empty")]
    Empty {
        /// Target tool name.
        tool: &'static str,
        /// Blank argument field name.
        field: &'static str,
    },
    /// Unrecognized tool name (typically one of Max's tools called
    /// directly instead of as a command).
    #[error(
        "there is no tool named {0}: only {SHELL}. One of Max's tools is a command: {SHELL} with a \
         command such as `maxx {0}`"
    )]
    Unknown(String),
}

/// Parses and validates a raw [`ToolCall`] emitted by the model.
///
/// # Errors
///
/// Returns [`Malformed`] if the tool name is unknown, JSON arguments fail to
/// deserialize, or required fields are blank.
pub fn parse(call: &ToolCall) -> Result<Call, Malformed> {
    let arguments = |tool| move |error| Malformed::Arguments { tool, error };
    let empty = |tool, field| Malformed::Empty { tool, field };
    if call.name != SHELL {
        return Err(Malformed::Unknown(call.name.clone()));
    }
    let ShellArgs {
        command,
        workdir,
        timeout_ms,
        background,
    } = serde_json::from_str(&call.arguments).map_err(arguments(SHELL))?;
    if command.trim().is_empty() {
        return Err(empty(SHELL, "command"));
    }
    let tool = Tool {
        command,
        workdir,
        timeout_ms,
        background,
    };
    Ok(Call {
        id: call.id.clone(),
        tool,
    })
}
