//! LLM proxy (`/llm` and `/llm/{*path}`) for background agents (`fx`) running
//! inside VMs.
//!
//! Forwards request bodies verbatim except for rewriting `model` to the
//! upstream provider's model ID and attaching host-held API keys. Responses
//! stream back with the upstream's idle timeout; timeouts or Max restarts close
//! the stream so `fx` retries (queuing on the systemd-held socket across
//! restarts). `GET /llm` exposes the default `llm.job` model and all
//! configured `provider/model` targets to `nix/fx.sh`. See
//! `docs/design/vm-and-jobs.md`.

use std::sync::Arc;
use std::time::Duration;
use std::{fmt, io};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::Stream;
use max_core::item::Protocol;
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::time::timeout;

use crate::llm::{Upstream, Upstreams};

pub mod api;

/// Maximum request body size (must accommodate an agent's full context).
const LARGEST: usize = 64 << 20;
const CONNECT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct Forward {
    /// Configured upstream models available to VM agents.
    models: Option<Arc<Upstreams>>,
    client: reqwest::Client,
}

/// Builds the `/llm` and `/llm/{*path}` proxy router for background agents.
///
/// # Panics
///
/// Panics if constructing the `reqwest::Client` fails (unexpected with only a
/// connect timeout configured).
pub fn router(models: Option<Arc<Upstreams>>) -> Router {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT)
        .build()
        .expect("a client with a connect timeout builds");
    Router::new()
        .route("/llm", get(about))
        .route("/llm/{*path}", post(call))
        .layer(DefaultBodyLimit::max(LARGEST))
        .with_state(Forward { models, client })
}

/// Error message returned when no `llm.job` model is configured.
const NONE: &str = "no model is configured for background agents";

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

/// Returns the default agent model, effort level, and full `models` list for `GET /llm`.
async fn about(State(forward): State<Forward>) -> Response {
    let Some(upstreams) = &forward.models else {
        return refuse(StatusCode::NOT_FOUND, NONE);
    };
    let mut about = described(&upstreams.default.reference(), &upstreams.default);
    about["effort"] = json!(upstreams.effort);
    about["models"] = upstreams
        .all
        .iter()
        .map(|(name, upstream)| described(name, upstream))
        .collect();
    let json = [(header::CONTENT_TYPE, "application/json")];
    (json, about.to_string()).into_response()
}

async fn call(State(forward): State<Forward>, Path(path): Path<String>, body: Bytes) -> Response {
    let Some(models) = &forward.models else {
        return refuse(StatusCode::NOT_FOUND, NONE);
    };
    let Ok(Fields(mut fields)) = serde_json::from_slice::<Fields<'_>>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "the request isn't a JSON object");
    };
    let named: Option<String> = field(&fields, "model");
    let upstream = models.named(named.as_deref());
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
    for (name, value) in &upstream.headers {
        sending = sending.header(name, value);
    }
    let idle = upstream.idle;
    let answer = match timeout(idle, sending.send()).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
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
    response
        .body(Body::from_stream(chunks(answer, idle)))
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
/// within `idle`.
fn chunks(answer: reqwest::Response, idle: Duration) -> impl Stream<Item = io::Result<Bytes>> {
    futures_util::stream::unfold(Some(answer), move |answer| async move {
        let mut answer = answer?;
        match timeout(idle, answer.chunk()).await {
            Ok(Ok(Some(chunk))) => Some((Ok(chunk), Some(answer))),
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
