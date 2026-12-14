//! The models' proxy, `/llm`: what calls a model in a VM calls it here,
//! with the host's keys.
//!
//! A request's body goes on as it came but for `model`, which becomes the
//! provider's id of the model it names. The answer streams back, cut off
//! when the provider is quiet for its idle timeout, and is kept as it
//! passes, with when each chunk came: when it has ended, what it cost and
//! when its first output came are read from it (by avouch, which reads the
//! protocol) and recorded for the sandbox, with the effort the request
//! asked for. `GET /llm`
//! tells a background agent (`nix/fx.sh`) its model and those it can call.
//! See `docs/design/vm-and-jobs.md`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use std::{fmt, io};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use color_eyre::eyre::Result;
use futures_util::Stream;
use max_db::Db;
use max_db::usage::{self, Usage};
use max_wire::{Protocol, SandboxId};
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::json;
use serde_json::value::RawValue;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::config::{self, CacheTtl};
use crate::http::Caller;
use crate::scope::Scope;

/// The largest request: an agent's whole context.
pub(crate) const LARGEST: usize = 64 << 20;
pub(crate) const CONNECT: Duration = Duration::from_secs(10);
/// The most of an answer kept for the meter; a longer one isn't metered.
const METERED: usize = 32 << 20;
/// Every call from a sandbox goes with the sandbox's own session, for a
/// gateway that keeps a prompt cache by session or, as OpenCode Go does,
/// refuses a call without one; the guest's own value is never passed on, so
/// one sandbox can't name another's.
const SESSION: &str = "x-session-id";

/// A model, and how it is reached.
pub struct Upstream {
    pub provider: String,
    pub model: String,
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub idle: Duration,
    /// How a turn calls it, as `GET /info` lists it.
    pub listed: max_wire::Model,
}

impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

/// Every configured model by its `provider/model`, and the background
/// agents' own.
#[derive(Debug, Default)]
pub struct Upstreams {
    pub all: BTreeMap<String, Arc<Upstream>>,
    pub job: Option<(Arc<Upstream>, Option<String>)>,
}

impl Upstreams {
    /// The models of `llm`, their keys read.
    ///
    /// # Errors
    ///
    /// Returns an error if a key can't be read.
    pub fn new(llm: &config::Llm) -> Result<Self> {
        let mut all = BTreeMap::new();
        for (provider_name, provider) in &llm.providers {
            let api_key = provider
                .api_key_file
                .as_deref()
                .map(config::secret)
                .transpose()?;
            for (model_name, model) in &provider.models {
                let name = format!("{provider_name}/{model_name}");
                let listed = max_wire::Model {
                    model: name.clone(),
                    protocol: provider.protocol,
                    window: model.context_window,
                    max_output: model.max_output,
                    video: model.video,
                    retries: provider.retries,
                    idle_window_secs: provider.idle_window_secs,
                    stream_idle_timeout_secs: provider.stream_idle_timeout_secs,
                    temperature: model.temperature,
                    top_p: model.top_p,
                    cache_breakpoints: provider.cache_breakpoints,
                    cache_hour: provider.cache_ttl == CacheTtl::Hour,
                };
                let upstream = Upstream {
                    provider: provider_name.clone(),
                    model: model_name.clone(),
                    protocol: provider.protocol,
                    base_url: provider.base_url.to_string(),
                    api_key: api_key.clone(),
                    headers: provider.headers.clone().into_iter().collect(),
                    idle: Duration::from_secs(provider.stream_idle_timeout_secs),
                    listed,
                };
                all.insert(name, Arc::new(upstream));
            }
        }
        let job = (llm.job.as_ref())
            .and_then(|job| Some((Arc::clone(all.get(&job.model)?), job.effort.clone())));
        Ok(Self { all, job })
    }

    fn named(&self, name: Option<&str>) -> Option<&Arc<Upstream>> {
        let own = self.job.as_ref().map(|(model, _)| model);
        name.and_then(|name| self.all.get(name)).or(own)
    }
}

#[derive(Clone)]
struct Forward {
    models: Arc<Upstreams>,
    client: reqwest::Client,
    passed: UnboundedSender<Passed>,
}

/// The `/llm` routes, with the meter running in `scope`.
///
/// # Panics
///
/// Panics if the HTTP client can't be built, which its fixed settings
/// can't make happen.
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

/// An answer that passed: whose, which model's at what effort, and its
/// bytes.
struct Passed {
    sandbox: Option<SandboxId>,
    upstream: Arc<Upstream>,
    effort: Option<String>,
    started: Instant,
    last: Instant,
    /// The answer; `None` once it is over [`METERED`].
    recorded: Option<Vec<u8>>,
    /// Where in `recorded` each chunk ended, and when it came.
    arrivals: Vec<(usize, Instant)>,
}

/// An answer as it passes; dropped, it goes to the meter, so one whose
/// caller hung up at its last event is counted still.
pub(crate) struct Metered {
    passed: Option<Passed>,
    to: UnboundedSender<Passed>,
}

impl Metered {
    fn chunk(&mut self, chunk: &[u8]) {
        let Some(passed) = &mut self.passed else {
            return;
        };
        passed.last = Instant::now();
        match &mut passed.recorded {
            Some(recorded) if recorded.len() + chunk.len() <= METERED => {
                recorded.extend_from_slice(chunk);
                passed.arrivals.push((recorded.len(), passed.last));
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

/// Records what each answer cost until `stop`, and then those passed by
/// then.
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

async fn record(db: &Db, passed: Passed) {
    let Passed {
        sandbox,
        upstream,
        effort,
        started,
        last,
        recorded,
        arrivals,
    } = passed;
    let Some(recorded) = recorded else {
        return;
    };
    let codec: &dyn avouch::Codec = match upstream.protocol {
        Protocol::Responses => &avouch::responses::Responses,
        Protocol::Chat => &avouch::chat::Chat,
        Protocol::Messages => &avouch::messages::Messages,
    };
    let mut call = avouch::http::Call::replay(codec, &upstream.model, recorded.clone());
    let mut broke = None;
    loop {
        match call.next().await {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(error) => {
                broke = Some(error);
                break;
            }
        }
    }
    let first = match call.timing().first {
        Some(_) => first_output(codec, &upstream.model, &recorded, &arrivals).await,
        None => None,
    };
    let used = match broke {
        Some(error) => error.usage(),
        None => match call.finish() {
            Ok(output) => Some(output.usage),
            Err(error) => error.usage(),
        },
    };
    let Some(used) = used else {
        debug!(
            sandbox,
            model = upstream.model,
            "an answer passed without its usage"
        );
        return;
    };
    let millis = |took: Duration| i64::try_from(took.as_millis()).ok();
    let usage = Usage {
        sandbox,
        provider: upstream.provider.clone(),
        model: upstream.model.clone(),
        effort,
        input: used.input.into(),
        cached: used.cache_read.into(),
        cache_write: used.cache_write.unwrap_or(0).into(),
        output: used.output.into(),
        reasoning: used.reasoning.unwrap_or(0).into(),
        first_ms: first.and_then(|first| millis(first - started)),
        took_ms: millis(last - started),
    };
    let written = async {
        let mut conn = db.write().await?;
        usage::record(&mut conn, &usage).await
    };
    if let Err(error) = written.await {
        warn!(%error, "couldn't record what a model call cost");
    }
}

/// When the first output of `recorded` came: the arrival of the first
/// chunk that ends a prefix in which avouch sees output. A replay reads
/// its bytes at once, so its own timing can't tell; the chunks are halved
/// over, as a prefix that has output is followed only by longer ones that
/// have it too.
async fn first_output(
    codec: &dyn avouch::Codec,
    model: &str,
    recorded: &[u8],
    arrivals: &[(usize, Instant)],
) -> Option<Instant> {
    let (mut low, mut high) = (0, arrivals.len());
    while low < high {
        let mid = low + (high - low) / 2;
        let prefix = recorded[..arrivals[mid].0].to_vec();
        let mut call = avouch::http::Call::replay(codec, model, prefix);
        while let Ok(Some(_)) = call.next().await {}
        if call.timing().first.is_some() {
            high = mid;
        } else {
            low = mid + 1;
        }
    }
    arrivals.get(low).map(|&(_, at)| at)
}

const NONE: &str = "the call names no model max has, and none is set for background agents";

/// A model as `fx` is told of it.
fn described(upstream: &Upstream) -> serde_json::Value {
    let api = match upstream.protocol {
        Protocol::Chat => "openai-chat-completions",
        Protocol::Responses => "openai-responses",
        Protocol::Messages => "anthropic-messages",
    };
    json!({
        "api": api,
        "model": upstream.listed.model,
        "window": upstream.listed.window,
        "max_output": upstream.listed.max_output,
    })
}

/// `GET /llm`: the background agents' model with its effort, and under
/// `models` those `fx` can call, which speak Chat or Responses.
async fn about(State(forward): State<Forward>) -> Response {
    let models = &forward.models;
    let about = match &models.job {
        Some((model, effort)) => {
            let mut about = described(model);
            about["effort"] = json!(effort);
            about["models"] = (models.all.values())
                .filter(|upstream| upstream.protocol != Protocol::Messages)
                .map(|upstream| described(upstream))
                .collect();
            about
        }
        None => json!({}),
    };
    axum::Json(about).into_response()
}

async fn call(
    State(forward): State<Forward>,
    ConnectInfo(Caller(sandbox)): ConnectInfo<Caller>,
    Path(path): Path<String>,
    body: Bytes,
) -> Response {
    let Ok(Fields(mut fields)) = serde_json::from_slice::<Fields<'_>>(&body) else {
        return refuse(StatusCode::BAD_REQUEST, "the request isn't a JSON object");
    };
    // What a call cost is read from its stream: one answered whole would
    // be spent and not counted.
    if field::<bool>(&fields, "stream") != Some(true) {
        let message = "only streamed calls are passed on: send \"stream\": true";
        return refuse(StatusCode::BAD_REQUEST, message);
    }
    let named: Option<String> = field(&fields, "model");
    let Some(upstream) = forward.models.named(named.as_deref()) else {
        return refuse(StatusCode::NOT_FOUND, NONE);
    };
    let endpoint = match upstream.protocol {
        Protocol::Chat => "chat/completions",
        Protocol::Responses => "responses",
        Protocol::Messages => "messages",
    };
    if path != endpoint {
        let name = &upstream.listed.model;
        return refuse(
            StatusCode::NOT_FOUND,
            &format!("{name} is called at /llm/{endpoint}"),
        );
    }
    let effort = effort(upstream.protocol, &fields);
    let id = serde_json::value::to_raw_value(&upstream.model).expect("a string is JSON");
    // One `model`, the upstream's: a second key can't smuggle another id.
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
    let url = format!("{}/{endpoint}", upstream.base_url);
    let mut sending = forward.client.post(url).json(&Fields(fields));
    if upstream.protocol == Protocol::Messages {
        sending = sending.header("anthropic-version", avouch::messages::ANTHROPIC_VERSION);
    }
    if let Some(key) = &upstream.api_key {
        sending = match upstream.protocol {
            Protocol::Messages => sending.header("x-api-key", key),
            Protocol::Chat | Protocol::Responses => sending.bearer_auth(key),
        };
    }
    if let Some(sandbox) = sandbox {
        sending = sending.header(SESSION, format!("max-{sandbox}"));
    }
    for (name, value) in &upstream.headers {
        sending = sending.header(name, value);
    }
    let idle = upstream.idle;
    let started = Instant::now();
    let answer = match timeout(idle, sending.send()).await {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            // The provider's URL is the host's, not the guest's to read.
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
            sandbox,
            upstream: Arc::clone(upstream),
            effort,
            started,
            last: Instant::now(),
            recorded: Some(Vec::new()),
            arrivals: Vec::new(),
        }),
        to: forward.passed.clone(),
    });
    response
        .body(Body::from_stream(chunks(answer, idle, metered)))
        .unwrap_or_else(|_| refuse(StatusCode::BAD_GATEWAY, "the answer couldn't be passed on"))
}

/// The effort a request asks for, where avouch puts it in `protocol`.
fn effort(protocol: Protocol, fields: &[(String, &RawValue)]) -> Option<String> {
    #[derive(Deserialize)]
    struct Nested {
        effort: Option<String>,
    }
    let nested = |name| field::<Nested>(fields, name).and_then(|nested| nested.effort);
    match protocol {
        Protocol::Chat => field(fields, "reasoning_effort"),
        Protocol::Responses => nested("reasoning"),
        Protocol::Messages => nested("output_config"),
    }
}

/// A JSON object's fields in order, their values unread.
struct Fields<'a>(Vec<(String, &'a RawValue)>);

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

/// `answer`'s chunks, ended with `TimedOut` when none comes for `idle`;
/// each is kept in `metered` too.
pub(crate) fn chunks(
    answer: reqwest::Response,
    idle: Duration,
    metered: Option<Metered>,
) -> impl Stream<Item = io::Result<Bytes>> {
    futures_util::stream::unfold(Some((answer, metered)), move |passing| async move {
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

/// An OpenAI-shaped error, whose `message` `fx` shows.
pub(crate) fn refuse(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(json!({ "error": { "message": message } })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first output came with the chunk that ended the first event with
    /// text: not the role's before it, nor the half of that event.
    #[tokio::test]
    async fn first_output_is_the_chunk_that_ends_text() {
        let chunks = [
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hel",
            "lo\"}}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ];
        let base = Instant::now();
        let mut recorded = Vec::new();
        let mut arrivals = Vec::new();
        for (n, chunk) in (0..).zip(chunks) {
            recorded.extend_from_slice(chunk.as_bytes());
            arrivals.push((recorded.len(), base + Duration::from_secs(n)));
        }
        let first = first_output(&avouch::chat::Chat, "m", &recorded, &arrivals).await;
        assert_eq!(first, Some(base + Duration::from_secs(2)));
    }
}
