//! Static tool schemas exposed to the LLM (`run_code` and `shell`).
//!
//! Keeping the tool list fixed across every request maximizes prompt-cache
//! prefix reuse. Both tools execute inside the conversation's VM, where code
//! and shell commands can call any Max host tool.

use std::sync::LazyLock;

use serde::Deserialize;

use crate::ids::CallId;
use crate::item::ToolCall;
use crate::limits::{BACKGROUND_TIME, BACKGROUND_TIME_MAX, RUN_TIME, RUN_TIME_MAX, SHOWN_BYTES};

/// Tool name for executing JavaScript programs in the VM.
pub const RUN_CODE: &str = "run_code";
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
pub static TOOLS: LazyLock<[ToolSpec; 2]> = LazyLock::new(|| {
    let run = RUN_TIME.as_secs();
    let run_max = RUN_TIME_MAX.as_millis();
    let shown = SHOWN_BYTES >> 10;
    let half = shown / 2;
    let background = BACKGROUND_TIME.as_secs() / 3600;
    let background_max = BACKGROUND_TIME_MAX.as_millis();
    [
        ToolSpec {
            name: RUN_CODE,
            description: format!(
                "Runs JavaScript with Node in this chat's VM. code is the body of an async function: \
                what it returns is the result, and console output comes back beside it. The program calls \
                Max's tools as tools.<name>(args); see their declarations in the system prompt. \
                {run} seconds by default, timeout_ms at most {run_max}. A result or an output over \
                {shown} KiB comes back as its head and tail, the whole of it stored under /work/.max/out/."
            ),
            parameters: r#"{"type":"object","properties":{"code":{"type":"string","description":"the body of an async function"},"timeout_ms":{"type":"integer","minimum":1}},"required":["code"]}"#,
        },
        ToolSpec {
            name: SHELL,
            description: format!(
                "Runs a command with bash -lc in this chat's VM: its exit status and its output, stdout and \
                stderr together. {run} seconds by default, timeout_ms at most {run_max}. An output over \
                {shown} KiB comes back as {half} KiB of its head and as much of its tail, the whole of it in \
                the file under /work/.max/out/ that the result names. The command gets no input: run nothing \
                interactive. A command not done at its limit is stopped. With background true it runs in the \
                background instead, as a unit of the VM's systemd whose name, max-job-…, comes back at once; \
                {background} hours by default, timeout_ms at most {background_max}; when it ends, its exit \
                status and the end of its output come back to you as [max-job-… 完成]."
            ),
            parameters: r#"{"type":"object","properties":{"command":{"type":"string"},"workdir":{"type":"string","description":"/work by default"},"timeout_ms":{"type":"integer","minimum":1},"background":{"type":"boolean","description":"run in the background and tell you when it ends; false by default"}},"required":["command"]}"#,
        },
    ]
});

/// A validated tool call ready for execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    /// Provider-assigned call identifier.
    pub id: CallId,
    /// Parsed tool invocation.
    pub tool: Tool,
}

/// Parsed arguments for a supported LLM tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tool {
    /// JavaScript program executed by the codemode runner.
    RunCode {
        /// Body of an async JavaScript function.
        code: String,
        /// Optional wall-clock timeout override in milliseconds.
        timeout_ms: Option<u64>,
    },
    /// Shell command executed via `bash -lc`.
    Shell {
        command: String,
        /// Optional working directory (defaults to `/work`).
        workdir: Option<String>,
        /// Optional wall-clock timeout override in milliseconds.
        timeout_ms: Option<u64>,
        /// Run detached as a background systemd unit and wake Max on exit.
        background: bool,
    },
}

#[derive(Deserialize)]
struct RunCodeArgs {
    code: String,
    timeout_ms: Option<u64>,
}

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    workdir: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    background: bool,
}

impl Tool {
    /// Returns the canonical tool name exposed to the model.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::RunCode { .. } => RUN_CODE,
            Self::Shell { .. } => SHELL,
        }
    }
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
    /// Required `code` or `command` string was blank.
    #[error("{tool}: {field} is empty")]
    Empty {
        /// Target tool name.
        tool: &'static str,
        /// Blank argument field name.
        field: &'static str,
    },
    /// Unrecognized tool name (typically a host tool invoked directly instead
    /// of through `run_code`).
    #[error(
        "there is no tool named {0}: only {RUN_CODE} and {SHELL}. One of Max's tools is called from \
         a program: {RUN_CODE} with code such as `return await tools.{0}(args)`"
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
    let tool = match call.name.as_str() {
        RUN_CODE => {
            let RunCodeArgs { code, timeout_ms } =
                serde_json::from_str(&call.arguments).map_err(arguments(RUN_CODE))?;
            if code.trim().is_empty() {
                return Err(empty(RUN_CODE, "code"));
            }
            Tool::RunCode { code, timeout_ms }
        }
        SHELL => {
            let ShellArgs {
                command,
                workdir,
                timeout_ms,
                background,
            } = serde_json::from_str(&call.arguments).map_err(arguments(SHELL))?;
            if command.trim().is_empty() {
                return Err(empty(SHELL, "command"));
            }
            Tool::Shell {
                command,
                workdir,
                timeout_ms,
                background,
            }
        }
        other => return Err(Malformed::Unknown(other.to_owned())),
    };
    Ok(Call {
        id: call.id.clone(),
        tool,
    })
}
