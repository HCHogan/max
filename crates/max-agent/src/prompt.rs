//! System prompt and on-demand `maxx help` manuals.
//!
//! The system prompt heads every request and stays identical across turns so
//! prompt caching keeps the prefix; dynamic fields live in the volatile block
//! (`project`). Longer topic manuals are kept out of the system prompt and
//! printed by `maxx help <topic>`.
//!
//! The text lives in `crates/max-agent/prompts/`, compiled in with
//! `include_str!`, each file without its final newline. Values filled in
//! here are written `{name}` in a file: `{shown_kib}` and `{shown_files}`
//! in `tools.md`, `{recall}` in `qq.md`; every other brace is text.

use max_wire::{Info, Platform};

use crate::shell::SHOWN_FILES;
use crate::tools::SHOWN_BYTES;

/// Default persona used when a chat has not set `/persona`.
pub const PERSONA: &str = include_str!("../prompts/persona.md").trim_ascii_end();

const SCENE: &str = include_str!("../prompts/scene.md").trim_ascii_end();
const TOOLS: &str = include_str!("../prompts/tools.md").trim_ascii_end();
const MEMORY: &str = include_str!("../prompts/memory.md").trim_ascii_end();
const CHAT_RULES: &str = include_str!("../prompts/chat-rules.md").trim_ascii_end();
const QQ: &str = include_str!("../prompts/qq.md").trim_ascii_end();
const DISCORD: &str = include_str!("../prompts/discord.md").trim_ascii_end();
const APIS: &str = include_str!("../prompts/apis.md").trim_ascii_end();

const MANUAL_INDEX: &str = include_str!("../prompts/help/index.md").trim_ascii_end();
const UNITS_MANUAL: &str = include_str!("../prompts/help/units.md").trim_ascii_end();
const AGENT_MANUAL: &str = include_str!("../prompts/help/agent.md").trim_ascii_end();
const BROWSER_MANUAL: &str = include_str!("../prompts/help/browser.md").trim_ascii_end();
const DISCORD_MANUAL: &str = include_str!("../prompts/help/discord.md").trim_ascii_end();

fn tools() -> String {
    TOOLS
        .replace("{shown_kib}", &(SHOWN_BYTES >> 10).to_string())
        .replace("{shown_files}", &SHOWN_FILES.to_string())
}

fn platform(platform: Platform, recall_minutes: Option<i64>) -> String {
    match platform {
        Platform::Qq => {
            let recall = match recall_minutes {
                Some(mins) => format!(
                    "\n  - 撤回（`maxx delete`）自己的消息时只支持 {mins} 分钟内的消息。通过管理员权限撤回群成员消息时不限。"
                ),
                None => String::new(),
            };
            QQ.replace("{recall}", &recall)
        }
        Platform::Discord => DISCORD.to_owned(),
    }
}

/// Builds the system prompt for a sandbox with the given `persona` and `info`.
#[must_use]
pub fn system(persona: &str, info: &Info) -> String {
    let mut prompt = format!(
        "{}\n\n{SCENE}\n\n{}\n\n{MEMORY}\n\n{CHAT_RULES}\n",
        persona.trim(),
        tools()
    );
    let mut platforms: Vec<Platform> = info.sources.iter().map(|source| source.platform).collect();
    platforms.sort_by_key(|platform| *platform as u8);
    platforms.dedup();
    for one in platforms {
        let recall = info
            .sources
            .iter()
            .find(|source| source.platform == one)
            .and_then(|source| source.limits.recall_minutes);
        prompt.push('\n');
        prompt.push_str(&platform(one, recall));
        prompt.push('\n');
    }
    if !info.apis.is_empty() {
        prompt.push('\n');
        prompt.push_str(APIS);
        prompt.push('\n');
        for api in &info.apis {
            prompt.push_str(&format!("- {}: {}\n", api.name, api.about.trim()));
        }
    }
    prompt
}

/// Available `maxx help <topic>` names.
pub const HELP_TOPICS: &[&str] = &["units", "agent", "browser", "discord"];

/// Returns the on-demand manual for `topic`, or `None` if unknown.
#[must_use]
pub fn manual(topic: &str) -> Option<&'static str> {
    match topic.to_ascii_lowercase().as_str() {
        "units" => Some(UNITS_MANUAL),
        "agent" | "fx" => Some(AGENT_MANUAL),
        "browser" => Some(BROWSER_MANUAL),
        "discord" | "components" | "native" => Some(DISCORD_MANUAL),
        _ => None,
    }
}

/// Lists available `maxx help` topics.
#[must_use]
pub fn manual_index() -> &'static str {
    MANUAL_INDEX
}
