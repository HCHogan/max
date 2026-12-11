//! Configured LLM providers, clients, and model selections built from `[llm]`.
//! The conversation actor resolves a [`Chosen`] model when a core starts and
//! reuses it for the duration of the turn.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use color_eyre::eyre::{Result, WrapErr, eyre};
use max_core::ids::{ConversationId, TurnId};
use max_core::item::{ItemKind, ModelTag, Protocol, Timing, Usage};
use max_core::run::Request;
use max_db::{Db, usage};
use max_llm::{Call, Options, Pictures};
use tracing::warn;

use crate::config::{self, ModelRef};

/// Transport interface for executing a model call (`max_llm::Client` in
/// production, scripted fake in tests).
pub trait Caller: Send + Sync {
    /// Sends `request` and awaits the start of the response stream.
    fn call<'a>(
        &'a self,
        request: &'a Request,
        options: &'a Options,
        pictures: &'a Pictures,
    ) -> Pin<Box<dyn Future<Output = Result<Call, max_llm::Error>> + Send + 'a>>;
}

impl Caller for max_llm::Client {
    fn call<'a>(
        &'a self,
        request: &'a Request,
        options: &'a Options,
        pictures: &'a Pictures,
    ) -> Pin<Box<dyn Future<Output = Result<Call, max_llm::Error>> + Send + 'a>> {
        Box::pin(Self::call(self, request, options, pictures))
    }
}

/// Registry of configured models and per-provider clients.
pub struct Models {
    llm: config::Llm,
    callers: BTreeMap<String, Arc<dyn Caller>>,
}

/// Formats only the configured provider names.
impl fmt::Debug for Models {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Models")
            .field("providers", &self.callers.keys())
            .finish_non_exhaustive()
    }
}

/// Resolved model configuration and client for a single turn or classification call.
#[derive(Clone)]
pub struct Chosen {
    /// Provider name from configuration.
    pub provider: String,
    /// Protocol and API model ID.
    pub tag: ModelTag,
    /// Context window size in tokens.
    pub window: u32,
    pub max_output: Option<u32>,
    /// Whether the model supports video inputs.
    pub video: bool,
    /// Request options (including reasoning effort and caching settings).
    pub options: Options,
    /// Retry count after initial attempt for retryable errors before any output is emitted.
    pub retries: u32,
    /// Core idle timeout for this model.
    pub idle_window: Duration,
    /// Provider client.
    pub caller: Arc<dyn Caller>,
}

/// Omits `caller` from debug output.
impl fmt::Debug for Chosen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chosen")
            .field("provider", &self.provider)
            .field("tag", &self.tag)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// Upstream provider target for LLM calls proxied from a VM. The host service
/// injects credentials so API keys never enter the guest.
#[derive(Clone)]
pub struct Upstream {
    /// Provider name from configuration.
    pub provider: String,
    pub protocol: Protocol,
    /// Provider API base URL including `/v1`.
    pub base_url: String,
    /// API key injected by the host on forwarded requests.
    pub api_key: Option<String>,
    /// Static headers attached to every request.
    pub headers: Vec<(String, String)>,
    /// Model ID sent to the upstream API.
    pub model: String,
    /// Context window size in tokens.
    pub window: u32,
    pub max_output: Option<u32>,
    /// Stream idle timeout before first byte and between chunks.
    pub idle: Duration,
    /// How a turn calls the model, which `/llm` tells the agent.
    pub turns: TurnCalls,
}

/// How a turn calls a model: the agent's to go by, not the proxy's.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnCalls {
    /// Whether the model takes video.
    pub video: bool,
    /// Retries after a failed attempt that said nothing yet.
    pub retries: u32,
    /// How long an idle turn stays open.
    pub idle_window: Duration,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub cache_breakpoints: bool,
    pub cache_ttl: max_llm::Ttl,
}

/// Omits `api_key` and `headers` to avoid logging secrets.
impl fmt::Debug for Upstream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Upstream")
            .field("provider", &self.provider)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .finish_non_exhaustive()
    }
}

impl Upstream {
    /// Returns the `provider/model` identifier used in configuration and VM requests.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// The configured models as `/llm` passes calls to them, with the two a
/// caller in a VM gets without naming one.
#[derive(Clone, Debug)]
pub struct Upstreams {
    /// The background agents' own (`llm.job`), if one is configured.
    pub job: Option<Selected>,
    /// The one a turn is on when its conversation chose none
    /// (`llm.default`).
    pub turn: Selected,
    /// The classifier's (`llm.intent`), if it is a configured model.
    pub intent: Option<Selected>,
    /// Every configured model keyed by `provider/model`.
    pub all: BTreeMap<String, Arc<Upstream>>,
}

/// A model with the reasoning effort chosen for it.
#[derive(Clone, Debug)]
pub struct Selected {
    pub model: Arc<Upstream>,
    pub effort: Option<String>,
}

impl Upstreams {
    /// Looks up a model by `provider/model` name, falling back to the
    /// background agents' own when omitted or unknown, so VM programs need
    /// not know host model names; `None` if there is neither.
    #[must_use]
    pub fn named(&self, name: Option<&str>) -> Option<&Arc<Upstream>> {
        let own = self.job.as_ref().map(|job| &job.model);
        name.and_then(|name| self.all.get(name)).or(own)
    }
}

impl Chosen {
    /// Returns the `provider/model` identifier accepted by `/model`.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.tag.model)
    }

    /// Binds calls to a `max-<id>` session identifier so gateways (such as
    /// `agy-proxy`) reuse the same prompt cache across turns.
    #[must_use]
    pub fn in_conversation(mut self, conversation: ConversationId) -> Self {
        self.options.session = Some(format!("max-{conversation}"));
        self
    }

    /// Runs a single non-streaming completion outside a turn, recording token
    /// usage under `purpose`. Fails after `limit` without retrying.
    ///
    /// # Errors
    ///
    /// Returns an error if the model call fails or times out after `limit`.
    pub async fn complete(
        &self,
        db: &Db,
        purpose: usage::Purpose,
        conversation: Option<ConversationId>,
        request: &Request,
        pictures: &Pictures,
        limit: Duration,
    ) -> Result<String> {
        let (out, timing) = tokio::time::timeout(limit, async {
            let mut call = self.caller.call(request, &self.options, pictures).await?;
            while call.next().await?.is_some() {}
            let timing = call.timing();
            Ok::<_, max_llm::Error>((call.finish()?, timing))
        })
        .await
        .map_err(|_| eyre!("model request timed out after {limit:?}"))??;
        let call = self.usage(purpose, conversation, None, out.usage, Some(timing));
        record(db, &call).await;
        Ok(out
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect())
    }

    /// Builds a `llm_usage` row for a call made with this model.
    #[must_use]
    pub fn usage(
        &self,
        purpose: usage::Purpose,
        conversation: Option<ConversationId>,
        turn: Option<TurnId>,
        usage: Usage,
        timing: Option<Timing>,
    ) -> usage::Call<'_> {
        usage::Call {
            conversation,
            turn,
            purpose,
            provider: &self.provider,
            model: &self.tag.model,
            effort: self.options.effort.as_deref(),
            usage,
            timing,
            at: Utc::now(),
        }
    }
}

impl Models {
    /// Reads each provider's API key and constructs its HTTP client.
    ///
    /// # Errors
    ///
    /// Returns an error if a provider API key cannot be read or client
    /// initialization fails.
    pub fn new(llm: &config::Llm) -> Result<Self> {
        Self::with_callers(llm, |name, provider| {
            let client = max_llm::Client::new(max_llm::Endpoint {
                base_url: provider.base_url.as_str().to_owned(),
                api_key: provider.api_key()?,
                headers: provider
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect(),
                idle_timeout: Duration::from_secs(provider.stream_idle_timeout_secs),
            })
            .wrap_err_with(|| format!("failed to initialize client for provider {name}"))?;
            Ok(Arc::new(client))
        })
    }

    /// Like [`Models::new`], using `caller` to construct each provider's
    /// client (used for test scripts).
    ///
    /// # Errors
    ///
    /// Returns any error produced by `caller`.
    pub fn with_callers(
        llm: &config::Llm,
        caller: impl Fn(&str, &config::Provider) -> Result<Arc<dyn Caller>>,
    ) -> Result<Self> {
        let callers = llm
            .providers
            .iter()
            .map(|(name, provider)| Ok((name.clone(), caller(name, provider)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            llm: llm.clone(),
            callers,
        })
    }

    /// Resolves the model for a turn, applying conversation overrides over
    /// configured defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if `model` is not a valid `provider/model` reference
    /// or is not configured.
    pub fn turn(&self, model: Option<&str>, effort: Option<&str>) -> Result<Chosen> {
        let default = &self.llm.default;
        let effort = effort.or(default.effort.as_deref());
        match model {
            Some(reference) => self.choose(reference, effort),
            None => self.chosen(&default.model, effort),
        }
    }

    /// Like [`Models::turn`], falling back to the default model if a
    /// conversation's override was removed from configuration (returning the
    /// stale reference so the caller can warn without blocking replies).
    ///
    /// # Errors
    ///
    /// Returns an error if the default model is not configured.
    pub fn turn_or_default<'a>(
        &self,
        model: Option<&'a str>,
        effort: Option<&str>,
    ) -> Result<(Chosen, Option<&'a str>)> {
        match self.turn(model, effort) {
            Ok(chosen) => Ok((chosen, None)),
            Err(error) if model.is_none() => Err(error),
            Err(_) => Ok((self.turn(None, effort)?, model)),
        }
    }

    /// Resolves the intent classifier model (`llm.intent`).
    ///
    /// # Errors
    ///
    /// Returns an error if `llm.intent` references an unknown model.
    pub fn intent(&self) -> Result<Chosen> {
        let intent = &self.llm.intent;
        self.chosen(&intent.model, intent.effort.as_deref())
    }

    /// Resolves the media captioning model (`llm.caption`), if configured.
    #[must_use]
    pub fn caption(&self) -> Option<Result<Chosen>> {
        let caption = self.llm.caption.as_ref()?;
        Some(self.chosen(&caption.model, caption.effort.as_deref()))
    }

    /// Builds the targets `/llm` passes a VM's calls to: every configured
    /// model, reading provider API keys.
    ///
    /// # Errors
    ///
    /// Returns an error if a provider's API key can't be read, or
    /// `llm.default` or `llm.job` names a model that isn't configured.
    pub fn upstreams(&self) -> Result<Upstreams> {
        let mut all = BTreeMap::new();
        for (name, provider) in &self.llm.providers {
            let api_key = provider.api_key()?;
            for (model, settings) in &provider.models {
                let upstream = Upstream {
                    provider: name.clone(),
                    protocol: provider.protocol.into(),
                    base_url: provider.base_url.as_str().to_owned(),
                    api_key: api_key.clone(),
                    headers: provider
                        .headers
                        .iter()
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect(),
                    model: model.clone(),
                    window: settings.context_window,
                    max_output: settings.max_output,
                    idle: Duration::from_secs(provider.stream_idle_timeout_secs),
                    turns: TurnCalls {
                        video: settings.video,
                        retries: provider.retries,
                        idle_window: Duration::from_secs(provider.idle_window_secs),
                        temperature: settings.temperature,
                        top_p: settings.top_p,
                        cache_breakpoints: provider.cache_breakpoints,
                        cache_ttl: provider.cache_ttl.into(),
                    },
                };
                all.insert(upstream.reference(), Arc::new(upstream));
            }
        }
        let selected = |what: &str, selection: &config::Selection| {
            let model = all
                .get(&selection.model.to_string())
                .ok_or_else(|| eyre!("{what} references unknown model: {}", selection.model))?;
            Ok::<_, color_eyre::eyre::Report>(Selected {
                model: Arc::clone(model),
                effort: selection.effort.clone(),
            })
        };
        let job = self.llm.job.as_ref();
        Ok(Upstreams {
            job: job.map(|job| selected("llm.job", job)).transpose()?,
            turn: selected("llm.default", &self.llm.default)?,
            intent: selected("llm.intent", &self.llm.intent).ok(),
            all,
        })
    }

    /// Returns the configured pricing for `(provider, model)` as recorded in
    /// `llm_usage`, if available.
    #[must_use]
    pub fn price(&self, provider: &str, model: &str) -> Option<config::Price> {
        self.llm.providers.get(provider)?.models.get(model)?.price
    }

    /// Returns the core idle window for `model`, falling back to `llm.default`
    /// and then [`config::IDLE_WINDOW_SECS`].
    #[must_use]
    pub fn idle_window(&self, model: Option<&str>) -> Duration {
        let window = |reference: &ModelRef| {
            let (provider, _) = self.llm.model(reference).ok()?;
            Some(provider.idle_window_secs)
        };
        let secs = model
            .and_then(|reference| window(&reference.parse().ok()?))
            .or_else(|| window(&self.llm.default.model))
            .unwrap_or(config::IDLE_WINDOW_SECS);
        Duration::from_secs(secs)
    }

    /// Returns the default turn model (`llm.default`).
    #[must_use]
    pub fn default_model(&self) -> &ModelRef {
        &self.llm.default.model
    }

    /// Returns all configured `provider/model` identifiers for `/model list`.
    #[must_use]
    pub fn references(&self) -> Vec<String> {
        self.llm
            .providers
            .iter()
            .flat_map(|(name, provider)| {
                provider
                    .models
                    .keys()
                    .map(move |model| format!("{name}/{model}"))
            })
            .collect()
    }

    /// Resolves a `provider/model` string and optional reasoning effort.
    ///
    /// # Errors
    ///
    /// Returns an error if `reference` is malformed or not configured.
    pub fn choose(&self, reference: &str, effort: Option<&str>) -> Result<Chosen> {
        self.chosen(&reference.parse()?, effort)
    }

    fn chosen(&self, reference: &ModelRef, effort: Option<&str>) -> Result<Chosen> {
        let (provider, settings) = self.llm.model(reference)?;
        Ok(Chosen {
            provider: reference.provider.clone(),
            tag: ModelTag {
                protocol: provider.protocol.into(),
                model: reference.model.clone(),
            },
            window: settings.context_window,
            max_output: settings.max_output,
            video: settings.video,
            options: Options {
                effort: effort.map(str::to_owned),
                temperature: settings.temperature,
                top_p: settings.top_p,
                cache_breakpoints: provider.cache_breakpoints,
                cache_ttl: provider.cache_ttl.into(),
                session: None,
                named: None,
            },
            retries: provider.retries,
            idle_window: Duration::from_secs(provider.idle_window_secs),
            caller: Arc::clone(&self.callers[&reference.provider]),
        })
    }
}

/// Records LLM token usage in the database, logging and ignoring storage
/// errors so completed calls are not discarded.
pub async fn record(db: &Db, call: &usage::Call<'_>) {
    let recorded = async {
        let mut conn = db.write().await?;
        usage::record(&mut conn, call).await
    };
    if let Err(error) = recorded.await {
        warn!(purpose = ?call.purpose, %error, "couldn't record a model call's usage");
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! Scripted Chat-protocol mock provider for tests.

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    /// Scripted model response.
    pub(crate) enum Answer {
        /// Emits the given text chunks and completes normally.
        Says(Vec<String>),
        /// Emits the given text chunks and terminates the stream prematurely.
        Breaks(Vec<String>),
        /// Emits a single tool call with `(name, arguments)`.
        Calls(String, String),
        /// Fails before streaming begins.
        Fails(max_llm::Error),
        /// Never resolves.
        Hangs,
    }

    impl Answer {
        pub(crate) fn says(text: &str) -> Self {
            Self::Says(vec![text.to_owned()])
        }
    }

    /// Mock [`Caller`] that replays queued [`Answer`]s in order and records
    /// all incoming requests.
    #[derive(Default)]
    pub(crate) struct Script {
        answers: Mutex<VecDeque<Answer>>,
        pub requests: Mutex<Vec<Request>>,
        /// The bodies of the requests that came over HTTP, to [`provider`].
        pub bodies: Mutex<Vec<serde_json::Value>>,
    }

    impl Script {
        pub(crate) fn push(&self, answer: Answer) {
            self.answers.lock().unwrap().push_back(answer);
        }

        pub(crate) fn calls(&self) -> usize {
            self.requests.lock().unwrap().len() + self.bodies.lock().unwrap().len()
        }

        /// The text of each user message of the `n`-th request that came
        /// over HTTP.
        pub(crate) fn user_texts(&self, n: usize) -> Vec<String> {
            let bodies = self.bodies.lock().unwrap();
            let messages = bodies[n]["messages"].as_array().unwrap();
            let users = messages.iter().filter(|message| message["role"] == "user");
            users
                .map(|message| match &message["content"] {
                    serde_json::Value::String(text) => text.clone(),
                    parts => parts
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|part| part["text"].as_str())
                        .collect(),
                })
                .collect()
        }
    }

    /// The script as a Chat Completions provider: each request is recorded
    /// and answered with the next [`Answer`], as an upstream would.
    pub(crate) fn provider(script: Arc<Script>) -> axum::Router {
        use axum::http::StatusCode;
        use axum::http::header::CONTENT_TYPE;
        use axum::response::IntoResponse;

        let answers = move |body: String| {
            let body = serde_json::from_str(&body).unwrap();
            script.bodies.lock().unwrap().push(body);
            let answer = script.answers.lock().unwrap().pop_front();
            async move {
                let stream = |bytes: Vec<u8>| ([(CONTENT_TYPE, "text/event-stream")], bytes);
                match answer {
                    Some(Answer::Says(pieces)) => {
                        stream(chat_stream(&pieces, true)).into_response()
                    }
                    Some(Answer::Breaks(pieces)) => {
                        stream(chat_stream(&pieces, false)).into_response()
                    }
                    Some(Answer::Calls(name, arguments)) => {
                        stream(tool_call_stream(&name, &arguments)).into_response()
                    }
                    Some(Answer::Fails(max_llm::Error::Status { status, body })) => {
                        (StatusCode::from_u16(status).unwrap(), body).into_response()
                    }
                    Some(Answer::Fails(error)) => {
                        (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()).into_response()
                    }
                    Some(Answer::Hangs) => std::future::pending().await,
                    None => {
                        (StatusCode::INTERNAL_SERVER_ERROR, "the script ran out").into_response()
                    }
                }
            }
        };
        axum::Router::new().route("/v1/chat/completions", axum::routing::post(answers))
    }

    impl Caller for Script {
        fn call<'a>(
            &'a self,
            request: &'a Request,
            _: &'a Options,
            _: &'a Pictures,
        ) -> Pin<Box<dyn Future<Output = Result<Call, max_llm::Error>> + Send + 'a>> {
            self.requests.lock().unwrap().push(Request {
                model: request.model.clone(),
                items: request.items.clone(),
                tools: request.tools,
                max_output: request.max_output,
                roster: request.roster.clone(),
            });
            let answer = self.answers.lock().unwrap().pop_front();
            let model = request.model.clone();
            Box::pin(async move {
                match answer {
                    Some(Answer::Says(pieces)) => {
                        Ok(Call::replay(model, chat_stream(&pieces, true)))
                    }
                    Some(Answer::Breaks(pieces)) => {
                        Ok(Call::replay(model, chat_stream(&pieces, false)))
                    }
                    Some(Answer::Calls(name, arguments)) => {
                        Ok(Call::replay(model, tool_call_stream(&name, &arguments)))
                    }
                    Some(Answer::Fails(error)) => Err(error),
                    Some(Answer::Hangs) => std::future::pending().await,
                    None => Err(max_llm::Error::Malformed("the script ran out".into())),
                }
            })
        }
    }

    /// Builds a Chat Completions SSE payload streaming `pieces`, appending a
    /// stop chunk and `[DONE]` when `complete` is true.
    pub(crate) fn chat_stream(pieces: &[String], complete: bool) -> Vec<u8> {
        let mut out = String::new();
        let chunk = |delta: serde_json::Value, finish: Option<&str>, usage| {
            json!({
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                "usage": usage,
            })
        };
        for piece in pieces {
            let data = chunk(json!({"content": piece}), None, serde_json::Value::Null);
            out += &format!("data: {data}\n\n");
        }
        if complete {
            let usage = json!({"prompt_tokens": 1000, "completion_tokens": 10});
            let data = chunk(json!({}), Some("stop"), usage);
            out += &format!("data: {data}\n\ndata: [DONE]\n\n");
        }
        out.into_bytes()
    }

    /// Builds a Chat Completions SSE payload emitting a single tool call.
    pub(crate) fn tool_call_stream(name: &str, arguments: &str) -> Vec<u8> {
        let call = json!({"tool_calls": [{
            "index": 0, "id": "call_1", "type": "function",
            "function": {"name": name, "arguments": arguments},
        }]});
        let usage = json!({"prompt_tokens": 1000, "completion_tokens": 10});
        let chunks = [
            json!({"choices": [{"index": 0, "delta": call, "finish_reason": null}]}),
            json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}], "usage": usage}),
        ];
        let mut out = String::new();
        for chunk in chunks {
            out += &format!("data: {chunk}\n\n");
        }
        out += "data: [DONE]\n\n";
        out.into_bytes()
    }

    /// Returns a test `[llm]` configuration with one Chat provider (`test`)
    /// and three models.
    pub(crate) fn config() -> config::Llm {
        config_at("http://127.0.0.1:9/v1")
    }

    /// [`config`], with the provider at `base_url`.
    pub(crate) fn config_at(base_url: &str) -> config::Llm {
        let text = r#"
            default = { model = "test/big", effort = "high" }
            intent = { model = "test/small" }
            [providers.test]
            base_url = "BASE_URL"
            protocol = "chat"
            idle_window_secs = 300
            [providers.test.models.big]
            context_window = 100000
            max_output = 8000
            price = { input = 0.5, cached = 0.05, output = 3 }
            [providers.test.models.small]
            context_window = 8000
            # Another the turns may switch to, with room for the prompt.
            [providers.test.models.wide]
            context_window = 200000
        "#;
        toml::from_str(&text.replace("BASE_URL", base_url)).unwrap()
    }

    pub(crate) fn models(script: &Arc<Script>) -> Models {
        let script = Arc::clone(script);
        Models::with_callers(&config(), move |_, _| Ok(script.clone() as Arc<dyn Caller>)).unwrap()
    }
}
