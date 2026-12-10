//! `say` and `wake` tools for resident VM programs (omitted from the turn
//! system prompt since turns reply directly and are already awake, though any
//! VM caller may invoke them). See `docs/design/vm-and-jobs.md`.

use std::collections::BTreeSet;

use max_core::ids::PrincipalId;
use max_core::message;
use max_core::project;
use max_core::render::Via;
use max_core::segment::{self, Segmenter};
use max_db::platform;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure};
use crate::conversation::SayOptions;
use crate::conversation::ingest::Level;

/// Maximum text length in characters for `say` and `wake`.
const LONGEST: u32 = 4000;
/// Maximum card title length in characters for `say`.
const LONGEST_TITLE: u32 = 256;

pub(super) struct Say;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SayArgs {
    #[schemars(
        length(min = 1, max = LONGEST),
        description = "what to say, written as your own replies are: [reply#id], [mention#id], [sticker#id.n], [image#id.n], [react#id: emoji], [split], and a blank line between messages"
    )]
    text: String,
    #[schemars(
        description = "true: the chat isn't notified of it, where the platform can do that (Discord); elsewhere it goes as any message. For what nobody need be called over for: feeds, routine reports"
    )]
    quiet: Option<bool>,
    #[schemars(
        description = "status level (info, ok, warn, error): shows a coloured accent bar on Discord and a lightweight status icon on QQ; keeps the message as one card instead of splitting on blank lines"
    )]
    level: Option<Level>,
    #[schemars(
        length(min = 1, max = LONGEST_TITLE),
        description = "optional card title: shown as the card's heading on Discord and a bold header on QQ; keeps the message as one card instead of splitting on blank lines"
    )]
    title: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Said {
    /// The messages it became, in order.
    messages: Vec<i64>,
}

impl Tool for Say {
    const NAME: &'static str = "say";
    const DESCRIPTION: &'static str = "Says something in this chat as Max, written as Max's replies are; returns the numbers of the messages sent.";
    const TURN: bool = false;

    type Args = SayArgs;
    type Output = Said;

    fn guide() -> String {
        "Says something in this chat as Max, written as Max's replies are; as many messages as it is split into. [mention#number] @s someone of this chat for real: their number is in history's people, or a result's person; a typed @name is only text.".to_owned()
    }

    async fn run(
        context: &Context,
        SayArgs {
            text,
            quiet,
            level,
            title,
        }: SayArgs,
    ) -> Result<Said, Failure> {
        let Some(poster) = &context.poster else {
            return Err(Failure::new("unavailable", "nothing can be said from here"));
        };
        let title = title
            .map(|title| title.replace(['\n', '\r'], " ").trim().to_owned())
            .filter(|title| !title.is_empty());
        let known = known(context, &text).await?;
        let structured = level.is_some() || title.is_some();
        let segments = if structured {
            segment::card(&text, &known)
        } else {
            let mut segmenter = Segmenter::new(known);
            let mut segments = segmenter.push(&text);
            segments.extend(segmenter.finish());
            segments
        };
        if segments.is_empty() {
            return Err(Failure::new("nothing", "there was nothing in it to send"));
        }
        // Reject unfilled markers (e.g. from unexpanded shell `${...}` variables)
        // outside code spans before sending anything.
        let unfilled = segments.iter().flat_map(|segment| &segment.unfilled);
        if let Some(marker) = unfilled.into_iter().next() {
            return Err(unfilled_marker(marker, "sent"));
        }
        // Enqueue all segments before awaiting delivery so multi-segment sends
        // complete atomically even if the caller disconnects mid-call.
        let options = SayOptions {
            quiet: quiet.unwrap_or(false),
            level,
            title,
            components: None,
        };
        // Attach the title only to the first segment; keep `level` on all segments.
        let sendings: Vec<_> = segments
            .into_iter()
            .enumerate()
            .map(|(n, segment)| {
                let options = SayOptions {
                    title: options.title.clone().filter(|_| n == 0),
                    ..options.clone()
                };
                poster.say(segment.draft, Via::Say, options)
            })
            .collect();
        let mut messages = Vec::new();
        let (mut unsent, mut why) = (0, None);
        for sending in sendings {
            let outcome = match sending {
                Ok(sending) => sending.sent().await,
                Err(why) => Err(why),
            };
            match outcome {
                Ok(id) => messages.push(id.get()),
                Err(reason) => {
                    unsent += 1;
                    why.get_or_insert(reason);
                }
            }
        }
        let Some(why) = why else {
            return Ok(Said { messages });
        };
        if messages.is_empty() {
            return Err(Failure::new("not_sent", format!("not sent: {why}")));
        }
        let sent: Vec<String> = messages.iter().map(|id| format!("#{id}")).collect();
        let message = format!("sent {}; {unsent} not sent: {why}", sent.join(", "));
        Err(Failure::new("not_sent", message))
    }
}

/// The principals mentioned in `text` that this chat knows. Only they
/// become mentions; other `[mention#id]` markers stay text, as in a turn's
/// replies.
pub(super) async fn known(context: &Context, text: &str) -> Result<BTreeSet<PrincipalId>, Failure> {
    let mentioned: Vec<PrincipalId> = project::mentioned(text).into_iter().collect();
    if mentioned.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut conn = context.services.db.read().await?;
    let known = platform::roster(&mut conn, context.place.endpoint, &mentioned).await?;
    Ok(known.into_iter().map(|known| known.principal).collect())
}

/// Refuses text with `marker`, a reference whose id is empty or not a
/// number; `undone` says what didn't happen ("sent", "changed").
pub(super) fn unfilled_marker(marker: &str, undone: &str) -> Failure {
    Failure::new(
        "unfilled",
        format!(
            "{marker} has an empty id, or one that isn't a number: a variable the program didn't fill in? Nothing was {undone}."
        ),
    )
}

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
        length(min = 1, max = 64),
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
        let Some(poster) = &context.poster else {
            return Err(Failure::new("unavailable", "Max can't be woken from here"));
        };
        // The host's own sources say what only the host knows.
        if let Some(source) = &source
            && (source.is_empty()
                || source.chars().count() > 64
                || [message::DIRECT, message::VM].contains(&source.as_str()))
        {
            return Err(Failure::new(
                "bad_source",
                "a wake's source is 1 to 64 characters, and not `direct` or `vm`, which are the host's",
            ));
        }
        let said = poster
            .wake(text, source, Vec::new())
            .await
            .map_err(|why| Failure::new("not_woken", why.to_string()))?;
        Ok(Woken { said })
    }
}
