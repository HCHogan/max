//! LLM proxy (`/llm` and `/llm/{*path}`) for what calls a model from inside
//! a VM: background agents (`fx`), and an agent that runs Max's turns.
//!
//! Forwards request bodies verbatim except for rewriting `model` to the
//! upstream provider's model ID and attaching host-held API keys. Responses
//! stream back with the upstream's idle timeout; timeouts or Max restarts close
//! the stream so `fx` retries (queuing on the systemd-held socket across
//! restarts). `GET /llm` tells `nix/fx.sh` the default `llm.job` model and
//! the models `fx` can call, and under `turn` an agent every configured
//! model with how a turn calls it (`max_proto::llm`).
//!
//! A streamed answer is also kept as it passes, and when it has ended the
//! meter reads what it cost from it and records that for the caller's
//! conversation.
//!
//! A call says what it is for (`X-Max-Purpose`), which it is counted as: a
//! turn's, the classifier's, or else a background agent's. See
//! `docs/design/vm-and-jobs.md`.

use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fmt, io};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use chrono::Utc;
use futures_util::Stream;
use max_core::ids::ConversationId;
use max_core::item::{ModelTag, Protocol, Timing};
use max_db::Db;
use max_db::usage::{self, Purpose};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::http::Caller;
use crate::llm::{self, Upstream, Upstreams};
use crate::scope::Scope;

pub mod api;

/// Maximum request body size (must accommodate an agent's full context).
const LARGEST: usize = 64 << 20;
const CONNECT: Duration = Duration::from_secs(10);
/// The most of an answer that is kept for the meter; a longer one passes
/// unmetered.
const METERED: usize = 32 << 20;

/// The request header that says what a call is for: `turn` for a turn's,
/// `intent` for the classifier's; anything else is a background agent's.
const PURPOSE: &str = "x-max-purpose";

#[derive(Clone)]
struct Forward {
    /// The configured models.
    models: Arc<Upstreams>,
    client: reqwest::Client,
    /// Where an answer that has passed goes to be metered.
    passed: UnboundedSender<Passed>,
}

/// Builds the `/llm` and `/llm/{*path}` proxy router for background agents,
/// and starts the meter in `scope`: it records in `db` what each answer cost.
///
/// # Panics
///
/// Panics if constructing the `reqwest::Client` fails (unexpected with only a
/// connect timeout configured).
pub fn router(models: Arc<Upstreams>, db: Db, scope: &mut Scope) -> Router {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT)
        .build()
        .expect("a client with a connect timeout builds");
    let (passed, answers) = unbounded_channel();
    scope.spawn(move |stop| meter(db, answers, stop));
    let forward = Forward {
        models,
        client,
        passed,
    };
    Router::new()
        .route("/llm", get(about))
        .route("/llm/{*path}", post(call))
        .layer(DefaultBodyLimit::max(LARGEST))
        .with_state(forward)
}

/// An answer the proxy passed on: who asked, which model answered, and the
/// answer's bytes.
struct Passed {
    conversation: Option<ConversationId>,
    purpose: Purpose,
    provider: String,
    model: ModelTag,
    /// When the request was sent.
    started: Instant,
    /// When the last chunk came, and the longest wait for one.
    last: Instant,
    quiet: Duration,
    /// The answer so far; `None` once it is over [`METERED`].
    recorded: Option<Vec<u8>>,
}

/// An answer as it passes. Dropping it gives it to the meter, so one whose
/// caller hung up at its last event is still counted.
struct Metered {
    passed: Option<Passed>,
    to: UnboundedSender<Passed>,
}

impl Metered {
    fn chunk(&mut self, chunk: &[u8]) {
        let Some(passed) = &mut self.passed else {
            return;
        };
        let now = Instant::now();
        passed.quiet = passed.quiet.max(now - passed.last);
        passed.last = now;
        match &mut passed.recorded {
            Some(recorded) if recorded.len() + chunk.len() <= METERED => {
                recorded.extend_from_slice(chunk);
            }
            _ => passed.recorded = None,
        }
    }
}

impl Drop for Metered {
    fn drop(&mut self) {
        if let Some(passed) = self.passed.take() {
            let _ = self.to.send(passed);
        }
    }
}

/// Records what each answer cost, until `stop`; those that have passed by
/// then are still recorded.
async fn meter(db: Db, mut answers: UnboundedReceiver<Passed>, stop: CancellationToken) {
    loop {
        tokio::select! {
            passed = answers.recv() => match passed {
                Some(passed) => record(&db, passed).await,
                None => return,
            },
            () = stop.cancelled() => break,
        }
    }
    answers.close();
    while let Some(passed) = answers.recv().await {
        record(&db, passed).await;
    }
}

/// Records one answer's cost, if it says: an answer that broke off before
/// its provider counted it has none.
async fn record(db: &Db, passed: Passed) {
    let Passed {
        conversation,
        purpose,
        provider,
        model,
        started,
        last,
        quiet,
        recorded,
    } = passed;
    let Some(recorded) = recorded else {
        return;
    };
    let Some(usage) = max_llm::metered(model.clone(), recorded).await else {
        debug!(?conversation, %provider, model = %model.model, "an answer passed without its usage");
        return;
    };
    let timing = Timing {
        first: None,
        took: last - started,
        quiet,
    };
    let call = usage::Call {
        conversation,
        purpose,
        provider: &provider,
        model: &model.model,
        effort: None,
        usage,
        timing: Some(timing),
        at: Utc::now(),
    };
    llm::record(db, &call).await;
}

/// What a call that names no configured model is told when no `llm.job`
/// model is configured to take it.
const NONE: &str = "the call names no model max has, and none is configured for background agents";

/// Serializes an upstream's `fx`-compatible protocol name, reference, context
/// window, and max output tokens.
fn described(name: &str, upstream: &Upstream) -> serde_json::Value {
    let api = match upstream.protocol {
        Protocol::Chat => "openai-chat-completions",
        Protocol::Responses => "openai-responses",
        Protocol::Messages => "anthropic-messages",
    };
    json!({
        "api": api,
        "model": name,
        "window": upstream.window,
        "max_output": upstream.max_output,
    })
}

/// What `GET /llm` says under `turn`: every model, as a turn calls it.
fn turn(upstreams: &Upstreams) -> max_proto::llm::Turn {
    let model = |(name, upstream): (&String, &Arc<Upstream>)| max_proto::llm::Model {
        model: name.clone(),
        protocol: upstream.protocol,
        window: upstream.window,
        max_output: upstream.max_output,
        video: upstream.turns.video,
        retries: upstream.turns.retries,
        idle_window_secs: upstream.turns.idle_window.as_secs(),
        stream_idle_timeout_secs: upstream.idle.as_secs(),
        temperature: upstream.turns.temperature,
        top_p: upstream.turns.top_p,
        cache_breakpoints: upstream.turns.cache_breakpoints,
        cache_hour: upstream.turns.cache_ttl == max_llm::Ttl::Hour,
    };
    max_proto::llm::Turn {
        models: upstreams.all.iter().map(model).collect(),
    }
}

/// `GET /llm`: for `fx`, the background agents' own model with its effort
/// and under `models` those it can call, which are the ones of the two
/// protocols it speaks; for an agent and the classifier beside it, under
/// `turn`, every model with how it is called. Which of them a
/// conversation is on is theirs to say.
async fn about(State(forward): State<Forward>) -> Response {
    let upstreams = &forward.models;
    let mut about = match &upstreams.job {
        Some(job) => {
            let mut about = described(&job.model.reference(), &job.model);
            about["effort"] = json!(job.effort);
            about["models"] = upstreams
                .all
                .iter()
                .filter(|(_, upstream)| upstream.protocol != Protocol::Messages)
                .map(|(name, upstream)| described(name, upstream))
                .collect();
            about
        }
        None => json!({}),
    };
    about["turn"] = serde_json::to_value(turn(upstreams)).expect("the models are JSON");
    let json = [(header::CONTENT_TYPE, "application/json")];
    (json, about.to_string()).into_response()
}

async fn call(
    State(forward): State<Forward>,
    ConnectInfo(Caller(conversation)): ConnectInfo<Caller>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let models = &forward.models;
    let named = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let purpose = match named(PURPOSE) {
        Some("turn") => Purpose::Turn,
        Some("intent") => Purpose::Intent,
        _ => Purpose::Job,
    };
    let Ok(Fields(mut fields)) = serde_json::from_slice::<Fields<'_>>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "the request isn't a JSON object");
    };
    // What an answer cost is read from its stream as it passes: a call
    // answered in one piece would be spent and not counted.
    if field::<bool>(&fields, "stream") != Some(true) {
        let message = "only streamed calls are passed on: send \"stream\": true";
        return refuse(StatusCode::BAD_REQUEST, message);
    }
    let named: Option<String> = field(&fields, "model");
    let Some(upstream) = models.named(named.as_deref()) else {
        return refuse(StatusCode::NOT_FOUND, NONE);
    };
    let endpoint = match upstream.protocol {
        Protocol::Chat => "chat/completions",
        Protocol::Responses => "responses",
        Protocol::Messages => "messages",
    };
    if path != endpoint {
        let name = upstream.reference();
        return refuse(
            StatusCode::NOT_FOUND,
            &format!("{name} is called at /llm/{endpoint}"),
        );
    }
    let id = serde_json::value::to_raw_value(&upstream.model).expect("a string is JSON");
    // Deduplicate and replace `model` so duplicate JSON keys cannot smuggle an
    // unapproved model ID to the upstream provider.
    let mut named = false;
    fields.retain_mut(|(name, value)| {
        if name != "model" {
            return true;
        }
        *value = &id;
        !std::mem::replace(&mut named, true)
    });
    if !named {
        fields.push(("model".to_owned(), &id));
    }
    let url = format!("{}/{endpoint}", upstream.base_url.trim_end_matches('/'));
    let mut sending = forward.client.post(url).json(&Fields(fields));
    if upstream.protocol == Protocol::Messages {
        sending = sending.header("anthropic-version", max_llm::ANTHROPIC_VERSION);
    }
    if let Some(key) = &upstream.api_key {
        sending = match upstream.protocol {
            Protocol::Messages => sending.header("x-api-key", key),
            Protocol::Chat | Protocol::Responses => sending.bearer_auth(key),
        };
    }
    // A conversation's turns are one session to a gateway that keeps a
    // prompt cache by it.
    if let (Purpose::Turn, Some(conversation)) = (purpose, conversation) {
        sending = sending.header("x-session-id", format!("max-{conversation}"));
    }
    for (name, value) in &upstream.headers {
        sending = sending.header(name, value);
    }
    let idle = upstream.idle;
    let started = Instant::now();
    let answer = match timeout(idle, sending.send()).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            // The error's URL is the provider's, which is the host's
            // configuration and no guest's to read.
            let error = error.without_url();
            return refuse(
                StatusCode::BAD_GATEWAY,
                &format!("can't reach the model: {error}"),
            );
        }
        Err(_) => {
            let quiet = format!("the model said nothing for {} seconds", idle.as_secs());
            return refuse(StatusCode::GATEWAY_TIMEOUT, &quiet);
        }
    };
    let mut response = Response::builder().status(answer.status());
    if let Some(kind) = answer.headers().get(header::CONTENT_TYPE) {
        response = response.header(header::CONTENT_TYPE, kind);
    }
    let metered = answer.status().is_success().then(|| Metered {
        passed: Some(Passed {
            conversation,
            purpose,
            provider: upstream.provider.clone(),
            model: ModelTag {
                protocol: upstream.protocol,
                model: upstream.model.clone(),
            },
            started,
            last: Instant::now(),
            quiet: started.elapsed(),
            recorded: Some(Vec::new()),
        }),
        to: forward.passed.clone(),
    });
    response
        .body(Body::from_stream(chunks(answer, idle, metered)))
        .unwrap_or_else(|_| {
            refuse(
                StatusCode::BAD_GATEWAY,
                "the model's answer couldn't be passed on",
            )
        })
}

/// Preserves top-level JSON object fields in order with unparsed raw values.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

/// Deserializes the first field matching `name` into `T`, if present.
fn field<T: for<'de> Deserialize<'de>>(fields: &[(String, &RawValue)], name: &str) -> Option<T> {
    let (_, value) = fields.iter().find(|(field, _)| field == name)?;
    serde_json::from_str(value.get()).ok()
}

impl<'de> Deserialize<'de> for Fields<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = Fields<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields<'de>, A::Error> {
                let mut fields = Vec::new();
                while let Some(field) = map.next_entry()? {
                    fields.push(field);
                }
                Ok(Fields(fields))
            }
        }

        deserializer.deserialize_map(Object)
    }
}

impl Serialize for Fields<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

/// Streams `answer` chunks, aborting with `TimedOut` if no chunk arrives
/// within `idle`. Each chunk is also kept in `metered`, which goes to the
/// meter when the stream ends, however it ends.
fn chunks(
    answer: reqwest::Response,
    idle: Duration,
    metered: Option<Metered>,
) -> impl Stream<Item = io::Result<Bytes>> {
    let passing = Some((answer, metered));
    futures_util::stream::unfold(passing, move |passing| async move {
        let (mut answer, mut metered) = passing?;
        match timeout(idle, answer.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if let Some(metered) = &mut metered {
                    metered.chunk(&chunk);
                }
                Some((Ok(chunk), Some((answer, metered))))
            }
            Ok(Ok(None)) => None,
            Ok(Err(error)) => Some((Err(io::Error::other(error)), None)),
            Err(_) => {
                let quiet = io::Error::new(io::ErrorKind::TimedOut, "the provider kept quiet");
                Some((Err(quiet), None))
            }
        }
    })
}

/// Formats an OpenAI-style JSON error response whose `message` `fx` displays.
fn refuse(status: StatusCode, message: &str) -> Response {
    let body = json!({ "error": { "message": message } }).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
