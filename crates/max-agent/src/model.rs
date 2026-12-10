//! Model call task spawned per `Step::CallModel` among the open turn's tasks.
//!
//! Streams deltas through the segmenter, emitting `Did::Said` for each
//! complete segment, and always finishes with a single `Did::ModelDone`.

use std::sync::Arc;
use std::time::Duration;

use max_core::item::{ItemKind, ModelOutput, Timing};
use max_core::run::Request;
use max_core::segment::Segmenter;
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

use crate::agent::{Did, TaskId};
use crate::catalog::Chosen;
use crate::causes;
use crate::pictures::Pictures;
use crate::report::Report;

/// Maximum delay between retry attempts.
const MAX_BACKOFF: Duration = Duration::from_secs(8);

/// Failure reason for a model call that produced no output.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ModelFailed {
    /// Underlying `max-llm` error from the final attempt.
    #[error(transparent)]
    Call(#[from] max_llm::Error),
    /// The model replied with neither text nor a tool call. A deliberate
    /// silence is the text `[silence]`, so an empty reply is a failure.
    #[error("the model's reply was empty")]
    Empty,
    /// Task was aborted or panicked before reporting a result.
    #[error("model request aborted unexpectedly")]
    Lost,
}

impl ModelFailed {
    /// Whether the same request might succeed if sent again.
    fn is_retryable(&self) -> bool {
        match self {
            Self::Call(error) => error.is_retryable(),
            Self::Empty => true,
            Self::Lost => false,
        }
    }
}

/// Executes `request` against `chosen` through `client`, retrying retryable
/// errors while no output has been emitted yet, and sends `Did::Said` /
/// `Did::ModelDone` to `mailbox`.
pub(crate) async fn call(
    client: Arc<max_llm::Client>,
    pictures: Arc<Pictures>,
    chosen: Chosen,
    request: Request,
    task: TaskId,
    mailbox: UnboundedSender<Did>,
) {
    let report = Report::new(mailbox.clone(), move || Did::ModelDone {
        task,
        out: Err(ModelFailed::Lost),
    });
    let pictures = pictures.read(&request).await;
    let mut attempt = 0;
    let out = loop {
        let mut said = false;
        let failed = match once(
            &client, &chosen, &request, &pictures, task, &mailbox, &mut said,
        )
        .await
        {
            Ok((out, timing)) if !is_empty(&out) => break Ok((out, timing)),
            Ok(_) => ModelFailed::Empty,
            Err(error) => ModelFailed::Call(error),
        };
        // Never retry after emitting output, or already-sent segments would duplicate.
        if !said && failed.is_retryable() && attempt < chosen.retries {
            let wait = backoff(attempt);
            let error = causes::chain(&failed);
            warn!(%task, model = chosen.reference, error, ?wait, "retrying the model call");
            tokio::time::sleep(wait).await;
            attempt += 1;
        } else {
            break Err(failed);
        }
    };
    report.send(Did::ModelDone { task, out });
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
    client: &max_llm::Client,
    chosen: &Chosen,
    request: &Request,
    pictures: &max_llm::Pictures,
    task: TaskId,
    mailbox: &UnboundedSender<Did>,
    said: &mut bool,
) -> Result<(ModelOutput, Timing), max_llm::Error> {
    let mut call = client.call(request, &chosen.options, pictures).await?;
    let mut segmenter = Segmenter::new(request.roster.clone());
    let mut say = |segments: Vec<max_core::segment::Segment>| {
        for segment in segments {
            *said = true;
            let _ = mailbox.send(Did::Said { task, segment });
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
