//! The models a turn may be on, as max's `/llm` lists them, and the one a
//! turn is on.
//!
//! The agent has no provider's address or key: it calls every model at
//! `/llm`, by the name max gives it, and max passes the call on. What the
//! catalog says of a model is how a turn calls it.

use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use max_core::item::ModelTag;
use max_llm::{Options, Ttl};
use max_proto::llm::{About, Intent, Model, Turn};

/// The models of turns, and the classifier's, as max told them.
#[derive(Clone, Debug)]
pub(crate) struct Catalog(Turn, Option<Intent>);

/// The model a turn is on, and how its calls are made.
#[derive(Clone, Debug)]
pub(crate) struct Chosen {
    /// `provider/model`: what `/model` takes and `/llm` is asked for.
    pub(crate) reference: String,
    /// The protocol, and the model's name at its provider: what the turn's
    /// record says it ran on.
    pub(crate) tag: ModelTag,
    pub(crate) window: u32,
    pub(crate) max_output: Option<u32>,
    pub(crate) video: bool,
    pub(crate) options: Options,
    /// Retries after a failed attempt that said nothing yet.
    pub(crate) retries: u32,
    /// How long an idle turn on the model stays open.
    pub(crate) idle_window: Duration,
    /// How long max waits for the model's next chunk.
    pub(crate) stream_idle: Duration,
}

impl Catalog {
    /// Asks max at `host` for the models.
    ///
    /// # Errors
    ///
    /// Returns an error if max doesn't answer, or not with a catalog.
    pub(crate) async fn fetch(host: &str) -> Result<Self> {
        let url = format!("{host}/llm");
        let asked = async {
            let answer = reqwest::get(&url).await?.error_for_status()?;
            answer.json::<About>().await
        };
        let about = asked.await.wrap_err("asking max for the models")?;
        Ok(Self(about.turn, about.intent))
    }

    fn model(&self, reference: &str) -> Option<&Model> {
        self.0.models.iter().find(|model| model.model == reference)
    }

    /// The model `reference` names, called with `effort`.
    ///
    /// # Errors
    ///
    /// Returns an error if max has no such model.
    pub(crate) fn choose(&self, reference: &str, effort: Option<&str>) -> Result<Chosen> {
        let Some(model) = self.model(reference) else {
            bail!("unknown model: {reference}");
        };
        let name = reference
            .split_once('/')
            .map_or(reference, |(_, name)| name);
        Ok(Chosen {
            reference: reference.to_owned(),
            tag: ModelTag {
                protocol: model.protocol,
                model: name.to_owned(),
            },
            window: model.window,
            max_output: model.max_output,
            video: model.video,
            options: Options {
                effort: effort.map(str::to_owned),
                temperature: model.temperature,
                top_p: model.top_p,
                cache_breakpoints: model.cache_breakpoints,
                cache_ttl: if model.cache_hour {
                    Ttl::Hour
                } else {
                    Ttl::Short
                },
                session: None,
                named: Some(reference.to_owned()),
            },
            retries: model.retries,
            idle_window: Duration::from_secs(model.idle_window_secs),
            stream_idle: Duration::from_secs(model.stream_idle_timeout_secs),
        })
    }

    /// The model of a turn: the conversation's own `model` and `effort`
    /// over max's defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if max has no such model.
    pub(crate) fn turn(&self, model: Option<&str>, effort: Option<&str>) -> Result<Chosen> {
        let effort = effort.or(self.0.effort.as_deref());
        self.choose(model.unwrap_or(&self.0.model), effort)
    }

    /// Like [`Catalog::turn`], on the default model if the conversation's
    /// own is one max no longer has: that one is returned too, to be told.
    ///
    /// # Errors
    ///
    /// Returns an error if max doesn't have its own default.
    pub(crate) fn turn_or_default<'a>(
        &self,
        model: Option<&'a str>,
        effort: Option<&str>,
    ) -> Result<(Chosen, Option<&'a str>)> {
        match self.turn(model, effort) {
            Ok(chosen) => Ok((chosen, None)),
            Err(error) if model.is_none() => Err(error),
            Err(_) => {
                let default = self.turn(None, effort);
                let default = default.map_err(|error| eyre!("the default model: {error}"))?;
                Ok((default, model))
            }
        }
    }

    /// The model the classifier asks.
    ///
    /// # Errors
    ///
    /// Returns an error if max has none for it.
    pub(crate) fn intent(&self) -> Result<Chosen> {
        let Some(intent) = &self.1 else {
            bail!("max has no model for the classifier");
        };
        self.choose(&intent.model, intent.effort.as_deref())
    }

    /// The default model's name.
    pub(crate) fn default_model(&self) -> &str {
        &self.0.model
    }

    /// Every model's name, for `/model`.
    pub(crate) fn references(&self) -> Vec<&str> {
        let models = self.0.models.iter();
        models.map(|model| model.model.as_str()).collect()
    }

    /// How long an idle turn on `model` stays open: the default model's
    /// time for one that is unknown or not given.
    pub(crate) fn idle_window(&self, model: Option<&str>) -> Duration {
        let known = model.and_then(|reference| self.model(reference));
        let model = known.or_else(|| self.model(&self.0.model));
        Duration::from_secs(model.map_or(300, |model| model.idle_window_secs))
    }
}

impl Chosen {
    /// Names the calls' session, by which a provider that keeps a prompt
    /// cache by session keeps one for the conversation.
    pub(crate) fn in_conversation(mut self, conversation: i64) -> Self {
        self.options.session = Some(format!("max-{conversation}"));
        self
    }
}
