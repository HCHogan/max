//! The models Max can call, built from `[llm]`: a client per provider, the
//! models under it, and the selections. A [`Chosen`] model is all a call
//! needs; the conversation actor picks one when a core starts, and keeps it
//! for the turn.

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
use max_db::{PgPool, usage};
use max_llm::{Call, Options, Pictures};
use tracing::warn;

use crate::config::{self, ModelRef};

/// Starts a model call. A provider's client in service; a script in tests.
pub trait Caller: Send + Sync {
    /// Sends `request` and waits for the response to begin.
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

/// The configured models, and a client for each provider.
pub struct Models {
    llm: config::Llm,
    callers: BTreeMap<String, Arc<dyn Caller>>,
}

/// By the providers it has clients for.
impl fmt::Debug for Models {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Models")
            .field("providers", &self.callers.keys())
            .finish_non_exhaustive()
    }
}

/// A model and how to call it, for one turn or one classification.
#[derive(Clone)]
pub struct Chosen {
    /// Its provider's name in the configuration.
    pub provider: String,
    /// The protocol, and the id sent to the API.
    pub tag: ModelTag,
    /// Its context window, in tokens.
    pub window: u32,
    pub max_output: Option<u32>,
    /// Whether it watches videos.
    pub video: bool,
    /// The effort among them.
    pub options: Options,
    /// Attempts after the first, while nothing has been said.
    pub retries: u32,
    /// How long a core on this model waits idle before it ends.
    pub idle_window: Duration,
    /// Its provider's client.
    pub caller: Arc<dyn Caller>,
}

/// Without its caller.
impl fmt::Debug for Chosen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Chosen")
            .field("provider", &self.provider)
            .field("tag", &self.tag)
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

/// Where a model call from a VM goes. The service to its VM forwards it there
/// with the provider's key, which never enters the VM.
#[derive(Clone)]
pub struct Upstream {
    /// The provider's name in the configuration.
    pub provider: String,
    pub protocol: Protocol,
    /// Its API, up to and including `/v1`.
    pub base_url: String,
    /// Its key, which the host adds to the call.
    pub api_key: Option<String>,
    /// Headers every request to it carries.
    pub headers: Vec<(String, String)>,
    /// The id sent to the API.
    pub model: String,
    /// Its context window, in tokens.
    pub window: u32,
    pub max_output: Option<u32>,
    /// How long the provider may keep quiet, before its answer or within it.
    pub idle: Duration,
}

/// Without the key, and the headers, which may carry one.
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
    /// `provider/model`, as the configuration names it, and as a call
    /// from a VM does.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// The models what runs in a VM may call: every configured one, and the
/// one background agents run on unless they are run on another.
#[derive(Clone, Debug)]
pub struct Upstreams {
    /// The agents' own, `llm.job`, and how hard it is asked to think.
    pub default: Arc<Upstream>,
    /// How hard the agents' own model is asked to think.
    pub effort: Option<String>,
    /// Each by its `provider/model`, the agents' own among them.
    pub all: BTreeMap<String, Arc<Upstream>>,
}

impl Upstreams {
    /// The model a call names: the agents' own for no name, and for one
    /// that isn't configured, so that a program which knows nothing of
    /// the names here can call a model all the same.
    #[must_use]
    pub fn named(&self, name: Option<&str>) -> &Arc<Upstream> {
        name.and_then(|name| self.all.get(name))
            .unwrap_or(&self.default)
    }
}

impl Chosen {
    /// `provider/model`, as `/model` takes it.
    #[must_use]
    pub fn reference(&self) -> String {
        format!("{}/{}", self.provider, self.tag.model)
    }

    /// For `conversation`'s turns: their calls name it as their session,
    /// `max-<id>`, so that a gateway keeps them on one cache. Without one,
    /// agy-proxy makes up a new session for every call.
    #[must_use]
    pub fn in_conversation(mut self, conversation: ConversationId) -> Self {
        self.options.session = Some(format!("max-{conversation}"));
        self
    }

    /// A whole answer, for work outside a turn: what the model wrote, its
    /// usage recorded as `purpose`'s. Given up after `limit`; not retried.
    ///
    /// # Errors
    ///
    /// If the call fails, or gives no answer within `limit`.
    pub async fn complete(
        &self,
        pool: &PgPool,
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
        record(pool, &call).await;
        Ok(out
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect())
    }

    /// A call of this model's, for `llm_usage`.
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
    /// Reads each provider's key and makes its client.
    ///
    /// # Errors
    ///
    /// If a provider's key can't be read, or its client can't be made.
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

    /// As [`Models::new`], with `caller` making each provider's client: a
    /// script's, in tests.
    ///
    /// # Errors
    ///
    /// What `caller` fails with.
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

    /// What a turn uses: the conversation's choices where it made them,
    /// the defaults elsewhere.
    ///
    /// # Errors
    ///
    /// If the conversation's choice isn't `provider/model`, or names no
    /// configured model.
    pub fn turn(&self, model: Option<&str>, effort: Option<&str>) -> Result<Chosen> {
        let default = &self.llm.default;
        let effort = effort.or(default.effort.as_deref());
        match model {
            Some(reference) => self.choose(reference, effort),
            None => self.chosen(&default.model, effort),
        }
    }

    /// What a conversation's next turn runs on: as [`Models::turn`], and
    /// on the default model where the conversation's own is no longer
    /// configured, with the choice that is gone. A model taken out of
    /// the configuration then leaves no conversation unanswered.
    ///
    /// # Errors
    ///
    /// If the default names no configured model.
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

    /// The classifier's model.
    ///
    /// # Errors
    ///
    /// If `llm.intent` names no configured model.
    pub fn intent(&self) -> Result<Chosen> {
        let intent = &self.llm.intent;
        self.chosen(&intent.model, intent.effort.as_deref())
    }

    /// The caption worker's model, when one is configured.
    #[must_use]
    pub fn caption(&self) -> Option<Result<Chosen>> {
        let caption = self.llm.caption.as_ref()?;
        Some(self.chosen(&caption.model, caption.effort.as_deref()))
    }

    /// Where model calls from the VMs go, when background agents have a
    /// model: to any configured one, and to theirs unless another is
    /// named. Reads the providers' keys.
    #[must_use]
    pub fn job(&self) -> Option<Result<Upstreams>> {
        let job = self.llm.job.as_ref()?;
        Some(self.upstreams(job))
    }

    fn upstreams(&self, job: &config::Selection) -> Result<Upstreams> {
        let mut all = BTreeMap::new();
        for (name, provider) in &self.llm.providers {
            // fx in the guest is given connections of these two only
            // (nix/fx.sh).
            if provider.protocol == config::ProtocolName::Messages {
                continue;
            }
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
                };
                all.insert(upstream.reference(), Arc::new(upstream));
            }
        }
        let default = all
            .get(&job.model.to_string())
            .ok_or_else(|| eyre!("llm.job references unknown model: {}", job.model))?;
        Ok(Upstreams {
            default: Arc::clone(default),
            effort: job.effort.clone(),
            all,
        })
    }

    /// The list price of `provider`'s `model`, as `llm_usage` names them,
    /// if it is configured and has one.
    #[must_use]
    pub fn price(&self, provider: &str, model: &str) -> Option<config::Price> {
        self.llm.providers.get(provider)?.models.get(model)?.price
    }

    /// How long a core on `model` waits idle before it ends: its
    /// provider's window, or the default model's when it is None or no
    /// longer configured.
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

    /// What turns use where a conversation chose no model of its own:
    /// `llm.default`.
    #[must_use]
    pub fn default_model(&self) -> &ModelRef {
        &self.llm.default.model
    }

    /// Every `provider/model`, for `/model` to list.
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

    /// The model `reference` names, as `/model` and a conversation's
    /// setting have it.
    ///
    /// # Errors
    ///
    /// If `reference` isn't `provider/model`, or names no configured model.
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
            },
            retries: provider.retries,
            idle_window: Duration::from_secs(provider.idle_window_secs),
            caller: Arc::clone(&self.callers[&reference.provider]),
        })
    }
}

/// Records a model call's usage. What the call gave is used whether or
/// not its record goes in: one that doesn't is logged and let be, for a
/// turn and work outside a turn alike.
pub async fn record(pool: &PgPool, call: &usage::Call<'_>) {
    let recorded = async {
        let mut conn = pool.acquire().await?;
        usage::record(&mut conn, call).await
    };
    if let Err(error) = recorded.await {
        warn!(purpose = ?call.purpose, %error, "couldn't record a model call's usage");
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A provider that answers from a script, in the Chat protocol.

    use std::collections::VecDeque;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;

    /// One scripted answer.
    pub(crate) enum Answer {
        /// The model writes this, in these pieces.
        Says(Vec<String>),
        /// The model writes this, then the stream ends unfinished.
        Breaks(Vec<String>),
        /// The model calls a tool: its name and arguments.
        Calls(String, String),
        /// The call fails before anything streams.
        Fails(max_llm::Error),
        /// The response never starts.
        Hangs,
    }

    impl Answer {
        pub(crate) fn says(text: &str) -> Self {
            Self::Says(vec![text.to_owned()])
        }
    }

    /// Answers calls in order and keeps the requests it was sent, and
    /// the handles of the pictures each came with.
    #[derive(Default)]
    pub(crate) struct Script {
        answers: Mutex<VecDeque<Answer>>,
        pub requests: Mutex<Vec<Request>>,
    }

    impl Script {
        pub(crate) fn push(&self, answer: Answer) {
            self.answers.lock().unwrap().push_back(answer);
        }

        pub(crate) fn calls(&self) -> usize {
            self.requests.lock().unwrap().len()
        }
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

    /// A Chat completion stream that writes `pieces` one chunk each, and
    /// finishes if `complete`.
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

    /// A Chat completion stream that calls one tool.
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

    /// `[llm]` with one Chat provider, `test`, and two models.
    pub(crate) fn config() -> config::Llm {
        let text = r#"
            default = { model = "test/big", effort = "high" }
            intent = { model = "test/small" }
            [providers.test]
            base_url = "http://127.0.0.1:9/v1"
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
        toml::from_str(text).unwrap()
    }

    pub(crate) fn models(script: &Arc<Script>) -> Models {
        let script = Arc::clone(script);
        Models::with_callers(&config(), move |_, _| Ok(script.clone() as Arc<dyn Caller>)).unwrap()
    }
}
