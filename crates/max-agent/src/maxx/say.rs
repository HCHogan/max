//! `say`: says something in the chat as Max, for the programs Max leaves
//! running. A turn's own replies are the model's text; this is the same
//! text, parsed and split here as the agent does a reply's.

use std::collections::BTreeSet;

use max_core::ids::PrincipalId;
use max_core::message::Draft;
use max_core::project;
use max_core::segment::{self, Segmenter};
use max_proto::Opaque;
use max_proto::chat::Sending;
use max_proto::members::Members as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::tool::Tool;
use super::{Context, Failure, answered};
use crate::bus::Conn;

/// Maximum length in characters of a text for the chat or for Max: what
/// `say` says, a wake's text, an edit's text and a picture's caption.
pub(super) const LONGEST: u32 = 4000;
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
        let mut bus = context.bus().await?;
        let known = known(&mut bus, &text).await?;
        let structured = level.is_some()
            || title
                .as_deref()
                .is_some_and(|title| !title.trim().is_empty());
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
        // A marker a program didn't fill in (a shell's `${...}`, say) is
        // refused before anything is sent.
        let unfilled = segments.iter().flat_map(|segment| &segment.unfilled);
        if let Some(marker) = unfilled.into_iter().next() {
            return Err(unfilled_marker(marker, "sent"));
        }
        // The title is the first message's; the level is every one's.
        let mut title = title;
        let mut messages = Vec::new();
        let count = segments.len();
        let mut failed: Option<Failure> = None;
        for segment in segments {
            let sending = Sending {
                level: level.map(|level| level.name().to_owned()),
                title: title.take(),
                ..context.sending(segment.draft, "say", quiet.unwrap_or(false))
            };
            match answered(crate::bus::send(&mut bus, sending).await) {
                Ok(sent) => messages.push(sent.id),
                // The platform didn't take this one: the rest may still
                // go, and the first refusal says why.
                Err(failure) if failure.code == "not_sent" => {
                    failed.get_or_insert(failure);
                }
                // max takes none, or is gone: the rest isn't tried.
                Err(failure) => {
                    failed = Some(failure);
                    break;
                }
            }
        }
        let Some(Failure { code, message }) = failed else {
            return Ok(Said { messages });
        };
        if messages.is_empty() {
            return Err(Failure::new(code, message));
        }
        // What went out is said with any failure: one who tries the whole
        // again would say it twice.
        let sent: Vec<String> = messages.iter().map(|id| format!("#{id}")).collect();
        let why = message.strip_prefix("not sent: ").unwrap_or(&message);
        let unsent = count - messages.len();
        let message = format!("sent {}; {unsent} not sent: {why}", sent.join(", "));
        Err(Failure::new(code, message))
    }
}

/// A status a message is shown with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

impl Level {
    fn name(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

impl Context {
    /// A message of `draft` for the bus to send, from the tool `via`, with
    /// nothing but that set.
    pub(super) fn sending(&self, draft: Draft, via: &str, quiet: bool) -> Sending {
        Sending {
            draft: Opaque(draft),
            quiet,
            level: None,
            title: None,
            components: None,
            queued: false,
            via: via.to_owned(),
            unit: self.unit.clone(),
        }
    }
}

/// The people `text` mentions that this chat knows. Only they become
/// mentions; another `[mention#id]` stays text, as in a turn's replies.
pub(super) async fn known(bus: &mut Conn, text: &str) -> Result<BTreeSet<PrincipalId>, Failure> {
    let mentioned: Vec<i64> = project::mentioned(text)
        .into_iter()
        .map(PrincipalId::get)
        .collect();
    if mentioned.is_empty() {
        return Ok(BTreeSet::new());
    }
    let got = answered(bus.get(&[], &mentioned).await)?;
    let known = got.known.into_iter();
    Ok(known
        .map(|known| PrincipalId::new(known.principal))
        .collect())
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
