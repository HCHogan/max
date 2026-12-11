//! A call of the intent classifier (at most one at a time for a conversation,
//! started by the one in `intent` that follows its ledger).
//!
//! Reads recent ledger context, invokes the configured classifier model, records
//! token usage, and sends back a single answer (`None` on failure).
//! Prompt construction and response parsing live in `max-core`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::FixedOffset;
use color_eyre::eyre::{Result, eyre};
use max_core::ids::{MessageId, PrincipalId};
use max_core::intent::classify;
use max_core::intent::{BatchId, Verdict};
use max_core::item::{Item, ItemKind};
use max_core::message::Message;
use max_core::project::{self, Budgets};
use max_core::render::{Mark, Render};
use max_core::run::Request;
use max_db::{Db, ledger, platform, usage};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use super::Place;
use super::intent::Answered;
use super::project::{direct_mark, people, shown_line};
use super::report::Report;
use crate::causes;
use crate::llm::Chosen;

/// Output token budget for the one-line JSON verdict plus brief reasoning
/// tokens (`deepseek-v4.1-flash` at low effort uses up to ~280 reasoning tokens
/// and frequently truncated at 300).
const MAX_OUTPUT: u32 = 1000;
/// Timeout for a single classifier model request.
const CALL: Duration = Duration::from_secs(60);

/// Number of preceding ledger rows included as context before the judged batch.
pub const CONTEXT_LINES: i64 = 15;

/// Input parameters for a single intent-classification task.
#[derive(Debug)]
pub struct Job {
    pub db: Db,
    pub place: Arc<Place>,
    /// Classifier model configuration.
    pub chosen: Chosen,
    /// Batch identifier echoed back with the answer.
    pub id: BatchId,
    /// Message IDs to evaluate.
    pub batch: Vec<MessageId>,
    /// Local timezone offset used for rendering message timestamps.
    pub offset: FixedOffset,
}

/// Evaluates `job.batch` and sends the answer to `mailbox` (`None` on error).
pub(super) async fn classify(job: Job, mailbox: UnboundedSender<Answered>) {
    let batch = job.id;
    let answer = move |verdict| (batch, verdict);
    // Send `None` on drop if the task panics or is cancelled before replying.
    let report = Report::new(mailbox, move || answer(None));
    match run(&job).await {
        Ok(verdict) => report.send(answer(verdict)),
        Err(error) => {
            let error = causes::chain(&*error);
            warn!(conversation = %job.place.conversation, error, "classifying failed");
        }
    }
}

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

async fn run(job: &Job) -> Result<Option<Verdict>> {
    let place = &job.place;
    let window = job.chosen.window;
    let asked = question(&job.db, place, window, &job.batch, job.offset).await?;
    let Some(user) = asked else {
        return Ok(None);
    };
    let system = classify::SYSTEM.to_owned();
    let request = Request {
        model: job.chosen.tag.clone(),
        items: [
            Item::new(ItemKind::System { text: system }, 0),
            Item::new(ItemKind::user(user), 0),
        ]
        .map(Arc::new)
        .into(),
        tools: &[],
        max_output: Some(MAX_OUTPUT),
        roster: Default::default(),
    };
    let (purpose, pictures) = (usage::Purpose::Intent, max_llm::Pictures::default());
    let text = job
        .chosen
        .complete(
            &job.db,
            purpose,
            Some(place.conversation),
            &request,
            &pictures,
            CALL,
        )
        .await?;
    let verdict = classify::parse(&text);
    if verdict.is_none() {
        return Err(eyre!("the classifier answered {text:.200}"));
    }
    Ok(verdict)
}
