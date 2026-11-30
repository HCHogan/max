//! `help`: a manual for what takes more than one tool and is seldom done,
//! which the system prompt only names. See "Manuals" in
//! docs/design/tools.md.

use max_core::prompt::{AGENT_MANUAL, BROWSER_MANUAL, units_manual};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};

pub(super) struct Help;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "units, agent or browser")]
    topic: Topic,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Topic {
    Units,
    Agent,
    Browser,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Manual {
    text: String,
}

impl Tool for Help {
    const NAME: &'static str = "help";
    const DESCRIPTION: &'static str = "A manual for what takes more than one tool: maxx help units, maxx help agent, maxx help browser.";

    type Args = Args;
    type Output = Manual;

    fn guide() -> String {
        "A manual for what takes more than one tool, which the rules above only name: units, programs that keep running (units, waking you, saying things, the chat's new messages); agent, handing work to a background agent; browser, its launch flags and extensions, ready-made site tools, and the browser in a script of your own. From shell, maxx help units prints it."
            .to_owned()
    }

    async fn run(_: &Context, Args { topic }: Args) -> Result<Manual, Failure> {
        let text = match topic {
            Topic::Units => units_manual(),
            Topic::Agent => AGENT_MANUAL.to_owned(),
            Topic::Browser => BROWSER_MANUAL.to_owned(),
        };
        Ok(Manual { text })
    }
}
