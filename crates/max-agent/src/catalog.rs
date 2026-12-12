//! The models a turn may be on, as max's `/llm` lists them, and the one a
//! turn is on.
//!
//! The agent has no provider's address or key: it calls every model at
//! `/llm`, by the name max gives it, and max passes the call on. What the
//! catalog says of a model is how a turn calls it. Which of them a turn is
//! on when its conversation chose none, and which the classifier asks, is
//! the image's to say ([`Defaults`]): max doesn't know.

use std::path::Path;
use std::time::Duration;

use color_eyre::eyre::{Result, WrapErr, bail, eyre};
use max_core::item::ModelTag;
use max_llm::{Endpoint, Options, Ttl};
use max_proto::llm::{About, Model};
use serde::Deserialize;

use crate::Config;

/// How much longer than max a program waits for a model's next chunk, so
/// that max is the one to give up and say why.
const MARGIN: Duration = Duration::from_secs(30);

/// What the agent and the classifier run on where a conversation set
/// nothing: a file of the image, the same in every VM.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Defaults {
    /// The model of turns, as `provider/model`.
    model: Option<String>,
    /// The reasoning effort that goes with it, if one is set.
    effort: Option<String>,
    /// The classifier's model.
    intent: Option<Selection>,
}

/// A model with the reasoning effort it is called with.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    /// As `provider/model`.
    model: String,
    effort: Option<String>,
}

impl Defaults {
    /// Reads the defaults at `file`.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or isn't what is
    /// expected.
    async fn load(file: &Path) -> Result<Self> {
        let read = async {
            let text = tokio::fs::read(file).await?;
            Ok::<_, color_eyre::eyre::Report>(serde_json::from_slice(&text)?)
        };
        let read = read.await;
        read.wrap_err_with(|| format!("reading the agent's defaults at {}", file.display()))
    }
}

/// The models max passes calls on to, as it told them, and which of them
/// the image has turns and the classifier on.
#[derive(Clone, Debug)]
pub(crate) struct Catalog {
    models: Vec<Model>,
    defaults: Defaults,
}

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
    /// Asks max for the models, and reads the image's defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if max doesn't answer, or not with a catalog, or
    /// the defaults can't be read.
    pub(crate) async fn fetch(config: &Config) -> Result<Self> {
        let url = format!("{}/llm", config.host);
        let asked = async {
            let answer = reqwest::get(&url).await?.error_for_status()?;
            answer.json::<About>().await
        };
        let about = asked.await.wrap_err("asking max for the models")?;
        Ok(Self {
            models: about.turn.models,
            defaults: Defaults::load(&config.defaults).await?,
        })
    }

    fn model(&self, reference: &str) -> Option<&Model> {
        self.models.iter().find(|model| model.model == reference)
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
    /// over the image's defaults.
    ///
    /// # Errors
    ///
    /// Returns an error if max has no such model, or neither names one.
    pub(crate) fn turn(&self, model: Option<&str>, effort: Option<&str>) -> Result<Chosen> {
        let effort = effort.or(self.defaults.effort.as_deref());
        let Some(model) = model.or(self.defaults.model.as_deref()) else {
            bail!("the image names no default model");
        };
        self.choose(model, effort)
    }

    /// Like [`Catalog::turn`], on the default model if the conversation's
    /// own is one max no longer has: that one is returned too, to be told.
    ///
    /// # Errors
    ///
    /// Returns an error if max doesn't have the default.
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
        let Some(intent) = &self.defaults.intent else {
            bail!("the image names no model for the classifier");
        };
        self.choose(&intent.model, intent.effort.as_deref())
    }

    /// The default model's name.
    pub(crate) fn default_model(&self) -> &str {
        self.defaults.model.as_deref().unwrap_or("none")
    }

    /// Every model's name, for `/model`.
    pub(crate) fn references(&self) -> Vec<&str> {
        let models = self.models.iter();
        models.map(|model| model.model.as_str()).collect()
    }

    /// How long an idle turn on `model` stays open: the default model's
    /// time for one that is unknown or not given.
    pub(crate) fn idle_window(&self, model: Option<&str>) -> Duration {
        let known = model.and_then(|reference| self.model(reference));
        let default = || self.model(self.defaults.model.as_deref()?);
        let model = known.or_else(default);
        Duration::from_secs(model.map_or(300, |model| model.idle_window_secs))
    }
}

impl Chosen {
    /// The client for calls of the model through max's `/llm` at `host`.
    /// `purpose` is what max counts the calls as, which a header says:
    /// `turn` for a turn's, `intent` for the classifier's.
    ///
    /// # Errors
    ///
    /// Returns an error if the client can't be made.
    pub(crate) fn client(&self, host: &str, purpose: &str) -> Result<max_llm::Client> {
        let client = max_llm::Client::new(Endpoint {
            base_url: format!("{host}/llm"),
            api_key: None,
            headers: vec![("x-max-purpose".to_owned(), purpose.to_owned())],
            idle_timeout: self.stream_idle + MARGIN,
        });
        client.wrap_err("making the model client")
    }

    /// Names the calls' session, by which a provider that keeps a prompt
    /// cache by session keeps one for the conversation.
    pub(crate) fn in_conversation(mut self, conversation: i64) -> Self {
        self.options.session = Some(format!("max-{conversation}"));
        self
    }
}
