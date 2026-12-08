//! `help` tool: returns on-demand topic manuals omitted from the base system
//! prompt. See `docs/design/tools.md`.

use max_core::prompt::{AGENT_MANUAL, BROWSER_MANUAL, COMPONENTS_MANUAL, units_manual};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};

pub(super) struct Help;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    #[schemars(description = "units, agent, browser or components")]
    topic: Topic,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum Topic {
    Units,
    Agent,
    Browser,
    Components,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Manual {
    text: String,
}

impl Tool for Help {
    const NAME: &'static str = "help";
    const DESCRIPTION: &'static str = "A manual for what takes more than one tool: maxx help units, maxx help agent, maxx help browser, maxx help components.";

    type Args = Args;
    type Output = Manual;

    fn guide() -> String {
        "Returns a detailed manual for topic: units (systemd units, maxx wake/say/events), agent (background fx), browser (flags, extensions, site CLIs, scripts), or components (Discord Components V2 cards; Discord only). CLI: maxx help <topic>."
            .to_owned()
    }

    async fn run(_: &Context, Args { topic }: Args) -> Result<Manual, Failure> {
        let text = match topic {
            Topic::Units => units_manual(),
            Topic::Agent => AGENT_MANUAL.to_owned(),
            Topic::Browser => BROWSER_MANUAL.to_owned(),
            Topic::Components => COMPONENTS_MANUAL.to_owned(),
        };
        Ok(Manual { text })
    }
}
