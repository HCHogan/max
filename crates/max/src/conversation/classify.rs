//! The intent classifier task: one at a time per conversation, in the
//! actor's `side` scope. It reads the context from the ledger, asks the
//! small model, records the call, and answers with one `Verdict`, None if
//! anything failed. The prompt and the parse are max-core's.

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
use max_db::{PgPool, ledger, platform, usage};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use super::project::{direct_mark, people, shown_line};
use super::report::Report;
use super::{Event, Place, ingest};
use crate::causes;
use crate::llm::Chosen;

/// Enough for the one line of JSON, and for a model that reasons a
/// little first: deepseek-v4.1-flash at low effort thinks up to ~280
/// tokens, and stopped at 300 one call in eight (2026-11-04).
const MAX_OUTPUT: u32 = 1000;
/// The longest a verdict may take; the batch waits for it.
const CALL: Duration = Duration::from_secs(60);

/// Rows of context the classifier reads before the ones it judges.
pub const CONTEXT_LINES: i64 = 15;

/// One classification: what its task needs.
#[derive(Debug)]
pub struct Job {
    pub pool: PgPool,
    pub place: Arc<Place>,
    /// The classifier's model.
    pub chosen: Chosen,
    /// Which batch it is: the verdict says so.
    pub id: BatchId,
    /// The rows to judge.
    pub batch: Vec<MessageId>,
    /// How many rows before them it is shown.
    pub context_lines: i64,
    /// Local time, for the lines' clocks.
    pub offset: FixedOffset,
}

/// Judges `job`'s batch and sends the verdict, as that batch's, to
/// `mailbox`; None if it couldn't.
pub async fn classify(job: Job, mailbox: UnboundedSender<Event>) {
    let batch = job.id;
    let answer = move |verdict| Event::Verdict { batch, verdict };
    // None if the task never got there.
    let report = Report::new(mailbox, move || answer(None));
    match run(&job).await {
        Ok(verdict) => report.send(answer(verdict)),
        Err(error) => {
            let error = causes::chain(&*error);
            warn!(conversation = %job.place.conversation, error, "classifying failed");
        }
    }
}

async fn run(job: &Job) -> Result<Option<Verdict>> {
    let Some(first) = job.batch.first() else {
        return Ok(None);
    };
    let place = &job.place;
    let mut conn = job.pool.acquire().await?;
    let mut new = Vec::new();
    for id in &job.batch {
        if let Some(row) = ledger::row(&mut conn, place.conversation, *id).await? {
            let mark = direct_mark(&mut conn, place, &row.message).await?;
            new.push((row.message, mark));
        }
    }
    let context: Vec<(Message, Mark)> =
        ledger::recent(&mut conn, place.conversation, *first, job.context_lines)
            .await?
            .into_iter()
            // What woke Max wasn't said in the chat the classifier reads.
            .filter(|row| ingest::by(&row.message).sends())
            .map(|row| (row.message, Mark::None))
            .collect();
    let messages = context.iter().chain(&new).map(|(message, _)| message);
    let people = people(&mut conn, messages, place).await?;

    let render = Render {
        people: &people,
        offset: job.offset,
    };
    let single = Budgets::for_window(job.chosen.window).single;
    let lines = |rows: &[(Message, Mark)]| {
        rows.iter()
            .map(|(message, mark)| shown_line(&render, message, *mark, single))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let (context, new) = (lines(&context), lines(&new));
    // Whom each @ is to, by name.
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
    let system = classify::SYSTEM.to_owned();
    let user = classify::user(
        &classify::named(&context, &names),
        &classify::named(&new, &names),
    );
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
            &job.pool,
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
