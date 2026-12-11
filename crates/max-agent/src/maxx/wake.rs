//! `wake`: wakes Max and shows it some text, for the programs Max leaves
//! running. See `docs/design/vm-and-jobs.md`.

use max_core::render::PROGRAM;
use max_proto::agent::{Agent as _, SOURCE_CHARS};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::say::LONGEST;
use super::tool::Tool;
use super::{Context, Failure};

pub(super) struct Wake;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WakeArgs {
    #[schemars(
        length(min = 1, max = LONGEST),
        description = "what Max is shown: what happened"
    )]
    text: String,
    #[schemars(
        length(min = 1, max = SOURCE_CHARS),
        description = "what the wake is from, as the records name it; the calling unit's name if left out"
    )]
    source: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Woken {
    /// That Max was woken.
    said: String,
}

impl Tool for Wake {
    const NAME: &'static str = "wake";
    const DESCRIPTION: &'static str =
        "Wakes Max and shows it some text; each wake is a turn of Max's.";
    const TURN: bool = false;

    type Args = WakeArgs;
    type Output = Woken;

    fn guide() -> String {
        "Wakes Max and shows it some text.".to_owned()
    }

    async fn run(context: &Context, WakeArgs { text, source }: WakeArgs) -> Result<Woken, Failure> {
        // Named by the unit that wakes, or as a program of a turn's own.
        let source = source
            .or_else(|| context.unit.clone())
            .unwrap_or_else(|| PROGRAM.to_owned());
        let source: String = source.chars().take(SOURCE_CHARS).collect();
        let mut agent = context.agent().await?;
        match agent.wake(&text, &source, &[]).await {
            Ok(Ok(())) => Ok(Woken {
                said: "woke Max".to_owned(),
            }),
            Ok(Err(refused)) => {
                let message = format!("Max wasn't woken: {refused:?}");
                Err(Failure::new("not_woken", message))
            }
            Err(error) => {
                let message = format!("Max's agent went away before it answered ({error})");
                Err(Failure::new("unreachable", message))
            }
        }
    }
}
