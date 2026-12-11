//! The classifier's question about a batch of rows, rendered for the
//! classifier in the conversation's VM (`max-intent`), which asks its model
//! and wakes Max. Prompt construction lives in `max-core`.

use std::collections::BTreeMap;

use chrono::FixedOffset;
use color_eyre::eyre::Result;
use max_core::ids::{MessageId, PrincipalId};
use max_core::intent::classify;
use max_core::message::Message;
use max_core::project::{self, Budgets};
use max_core::render::{Mark, Render};
use max_db::{Db, ledger, platform};

use super::Place;
use super::project::{direct_mark, people, shown_line};

/// Number of preceding ledger rows included as context before the judged batch.
const CONTEXT_LINES: i64 = 15;

/// The classifier's question about `batch`: the chat's lines before it and
/// its own, as the classifier's prompt has them, rendered within the budget
/// of a model with `window`. `None` if the batch is empty.
pub(super) async fn question(
    db: &Db,
    place: &Place,
    window: u32,
    batch: &[MessageId],
    offset: FixedOffset,
) -> Result<Option<String>> {
    let Some(first) = batch.first() else {
        return Ok(None);
    };
    let mut conn = db.read().await?;
    let mut new = Vec::new();
    for id in batch {
        if let Some(row) = ledger::row(&mut conn, place.conversation, *id).await? {
            let mark = direct_mark(&mut conn, place, &row.message).await?;
            new.push((row.message, mark));
        }
    }
    let context: Vec<(Message, Mark)> =
        ledger::recent(&mut conn, place.conversation, *first, CONTEXT_LINES)
            .await?
            .into_iter()
            // Exclude internal rows (wakes, VM notices, failures) not visible in chat.
            .filter(|row| !row.message.internal)
            .map(|row| (row.message, Mark::None))
            .collect();
    let messages = context.iter().chain(&new).map(|(message, _)| message);
    let people = people(&mut conn, messages, place).await?;

    let render = Render {
        people: &people,
        offset,
    };
    let single = Budgets::for_window(window).single;
    let lines = |rows: &[(Message, Mark)]| {
        rows.iter()
            .map(|(message, mark)| shown_line(&render, message, *mark, single))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (context, new) = (lines(&context), lines(&new));
    // Resolve mentioned principal IDs to display names for the classifier prompt.
    let mentioned: Vec<PrincipalId> = project::mentioned(&format!("{context}\n{new}"))
        .into_iter()
        .collect();
    let known = platform::roster(&mut conn, place.endpoint, &mentioned).await?;
    let mut names: BTreeMap<PrincipalId, String> = known
        .into_iter()
        .map(|known| (known.principal, known.name))
        .collect();
    names.insert(place.me.principal, place.my_name.clone());
    drop(conn);
    Ok(Some(classify::user(
        &classify::named(&context, &names),
        &classify::named(&new, &names),
    )))
}
