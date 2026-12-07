//! Model call task spawned per `Step::CallModel` in the core's `io` scope.
//!
//! Streams deltas through the segmenter, emitting `Event::Said` for each
//! complete segment, and always finishes with a single `Event::ModelDone`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use max_core::item::{ItemKind, ModelOutput, Timing};
use max_core::run::Request;
use max_core::segment::Segmenter;
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use super::report::Report;
use super::{Event, ModelFailed, TaskId};
use crate::causes;
use crate::llm::Chosen;
use crate::media::pictures::{Pictures, Seen};

/// Maximum delay between retry attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(8);

/// Executes `request` against `chosen`, retrying retryable errors while no
/// output has been emitted yet, and sends `Event::Said` / `Event::ModelDone`
/// to `mailbox`.
pub async fn call(
    chosen: Chosen,
    pictures: Option<Arc<Pictures>>,
    seen: Arc<Mutex<Seen>>,
    request: Request,
    task: TaskId,
    mailbox: UnboundedSender<Event>,
) {
    let report = Report::new(mailbox.clone(), move || Event::ModelDone {
        task,
        out: Err(ModelFailed::Lost),
        billed: Vec::new(),
    });
    let pictures = match pictures {
        Some(pictures) => pictures.read(&request, &seen).await,
        None => max_llm::Pictures::default(),
    };
    let mut attempt = 0;
    let mut billed = Vec::new();
    let out = loop {
        let mut said = false;
        let failed = match once(&chosen, &request, &pictures, task, &mailbox, &mut said).await {
            Ok((out, timing)) if !is_empty(&out) => break Ok((out, timing)),
            Ok((out, _)) => {
                billed.push(out.usage);
                ModelFailed::Empty
            }
            Err(error) => {
                // A call that stopped early (output limit, refusal) is billed.
                billed.extend(error.usage().map(max_llm::usage));
                ModelFailed::Call(error)
            }
        };
        // Never retry after emitting output, or already-sent segments would duplicate.
        if !said && failed.is_retryable() && attempt < chosen.retries {
            let wait = backoff(attempt);
            let error = causes::chain(&failed);
            warn!(%task, model = %chosen.reference(), error, ?wait, "retrying the model call");
            tokio::time::sleep(wait).await;
            attempt += 1;
        } else {
            break Err(failed);
        }
    };
    report.send(Event::ModelDone { task, out, billed });
}

/// Whether `out` has neither visible text nor a tool call.
fn is_empty(out: &ModelOutput) -> bool {
    !out.items.iter().any(|item| match &item.kind {
        ItemKind::Assistant { text } => !text.trim().is_empty(),
        ItemKind::ToolCall(_) => true,
        _ => false,
    })
}

async fn once(
    chosen: &Chosen,
    request: &Request,
    pictures: &max_llm::Pictures,
    task: TaskId,
    mailbox: &UnboundedSender<Event>,
    said: &mut bool,
) -> Result<(ModelOutput, Timing), max_llm::Error> {
    let mut call = chosen
        .caller
        .call(request, &chosen.options, pictures)
        .await?;
    let mut segmenter = Segmenter::new(request.roster.clone());
    let mut say = |segments: Vec<max_core::segment::Segment>| {
        for segment in segments {
            *said = true;
            let _ = mailbox.send(Event::Said { task, segment });
        }
    };
    while let Some(delta) = call.next().await? {
        say(segmenter.push(&delta));
    }
    let timing = call.timing();
    let out = call.finish()?;
    say(segmenter.finish());
    Ok((out, timing))
}

/// Exponential backoff: 1s, 2s, 4s, capped at 8s.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.min(3)).min(MAX_BACKOFF)
}

#[cfg(test)]
mod tests;
