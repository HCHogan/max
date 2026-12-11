//! What is told of a turn that failed: the error's line, and to whom it
//! goes. Whoever runs the turn says it, the agent inside `max` or the one
//! in the conversation's VM, so the wording is here.

use crate::ids::MessageId;
use crate::run::{Reason, Wake};

/// What is told of a turn that failed with wakes left unanswered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Notice {
    /// A line of the host's in the chat, in reply to the latest message that
    /// addressed Max and got no answer.
    Reply { to: MessageId, text: String },
    /// A row only later turns read: nobody addressed Max, so nobody in the
    /// chat is owed the error.
    Kept { text: String },
}

/// Maximum character count included from an error reason in failure notices
/// (provider error pages can be kilobytes long).
const REASON_CHARS: usize = 2000;

/// Formats a single-line error notice (`error: <what>: <reason>`), collapsing
/// whitespace and truncating long reasons to [`REASON_CHARS`].
#[must_use]
pub fn failure(what: &str, reason: &str) -> String {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut line = format!("error: {what}: ");
    line.extend(reason.chars().take(REASON_CHARS));
    if reason.chars().count() > REASON_CHARS {
        line.push('…');
    }
    line
}

/// What to tell of a turn that failed with the error line `why` and left
/// `unhandled` wakes: a reply to the latest direct trigger among them, or
/// else a note for later turns of the wakes left, or nothing if none is.
#[must_use]
pub fn unanswered(unhandled: &[Wake], why: &str) -> Option<Notice> {
    let trigger = unhandled
        .iter()
        .filter(|wake| wake.reason == Reason::Direct)
        .filter_map(|wake| wake.ids.last().copied())
        .max();
    if let Some(to) = trigger {
        let text = crate::command::fenced("text", why);
        return Some(Notice::Reply { to, text });
    }
    // A wake a program asked the agent for is no row, and has none to name.
    let left: Vec<String> = unhandled
        .iter()
        .filter_map(|wake| wake.ids.last())
        .map(|id| format!("#{id}"))
        .collect();
    let text = match left.is_empty() {
        true => format!("{why}（这一轮停在这里，叫醒它的事没处理完）"),
        false => format!("{why}（这一轮停在这里，没处理完的：{}）", left.join("、")),
    };
    (!unhandled.is_empty()).then_some(Notice::Kept { text })
}
