//! `max-intent`'s loop: it follows the sandbox's live events, passes the
//! messages of others that don't wake Max by themselves through
//! [`Intent`], asks the image's intent model about each batch, and wakes
//! Max for a yes as `maxx wake` does: a wake row in the agent's database
//! and a poke at the agent's socket.
//!
//! It keeps each event in that database too, so that the lines it shows
//! the model don't wait for the agent, and reads `/proactive` there; the
//! agent answers the commands. It starts at the head and keeps nothing of
//! its own: what came before it ran is never judged, and a restart drops
//! the batch it had.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use max_wire::{Event, EventId, Info, Kind, PrincipalId};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;
use tokio::time::sleep;
use tracing::warn;

use super::{Decision, Intent, SYSTEM, Verdict, parse, user};
use crate::agent::{self, Error};
use crate::db::{self, Db};
use crate::host::{Events, Host};
use crate::item::Item;
use crate::llm::Client;
use crate::render::{Render, named};
use crate::settings::{self, Command, Defaults, IntentModel, Settings};

/// What the classifier runs with.
#[derive(Clone, Debug)]
pub struct Config {
    pub host: Host,
    /// The agent's database.
    pub db: String,
    /// Where the agent is told of a wake.
    pub socket: PathBuf,
    /// The image's intent model; none judges nothing.
    pub model: Option<IntentModel>,
}

impl Config {
    /// The configuration in a VM: `MAX_URL`, `MAX_AGENT_DB`,
    /// `MAX_AGENT_SOCK` and `MAX_AGENT_CONFIG`, each with its default, as
    /// the agent's.
    #[must_use]
    pub fn from_env() -> Self {
        let var = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_owned());
        Self {
            host: Host::from_env(),
            db: var("MAX_AGENT_DB", db::PATH),
            socket: agent::socket_path().into(),
            model: Defaults::load(&var("MAX_AGENT_CONFIG", "/etc/max/agent.json")).intent,
        }
    }
}

/// Runs the classifier until SIGTERM, or until it can't go on.
///
/// # Errors
///
/// [`Error`] when the host or the database fails.
pub async fn serve(config: Config) -> Result<(), Error> {
    let db = Db::open(&config.db).await?;
    let info = config.host.info().await?;
    let mut last = info.head;
    let mut events = config.host.events(last).await?;
    let client = Arc::new(Client::new(
        &format!("{}/llm", config.host.base()),
        Duration::from_secs(120),
    )?);
    let mut classifier = Classifier {
        render: Render::new(&info),
        config,
        db,
        info,
        client,
        intent: Intent::new(),
        addressed: HashSet::new(),
    };
    let mut judging: JoinSet<(u64, Option<Verdict>)> = JoinSet::new();
    let mut term = signal(SignalKind::terminate())?;
    loop {
        // Every branch is cancel safe: the event stream keeps a line read
        // in part, and the rest are a join and a signal.
        tokio::select! {
            event = events.next() => match event {
                Ok(Some(event)) => {
                    last = event.id;
                    classifier.event(event, &mut judging).await?;
                }
                Ok(None) | Err(_) => events = classifier.reconnect(last).await?,
            },
            Some(judged) = judging.join_next() => {
                if let Ok((batch, verdict)) = judged {
                    let decisions = classifier.intent.verdict(batch, verdict, Instant::now());
                    for decision in decisions {
                        classifier.decide(decision, &mut judging).await?;
                    }
                }
            }
            _ = term.recv() => return Ok(()),
        }
    }
}

struct Classifier {
    config: Config,
    db: Db,
    info: Info,
    render: Render,
    client: Arc<Client>,
    intent: Intent,
    /// Who addressed Max since the last turn ended: the agent wakes the
    /// running turn for what they say, without the classifier.
    addressed: HashSet<PrincipalId>,
}

impl Classifier {
    /// Follows the events again after `last`, once the host is back.
    async fn reconnect(&mut self, last: EventId) -> Result<Events, Error> {
        loop {
            warn!("the event stream ended; following it again");
            sleep(Duration::from_secs(2)).await;
            let Ok(info) = self.config.host.info().await else {
                continue;
            };
            self.render = Render::new(&info);
            self.info = info;
            if let Ok(events) = self.config.host.events(last).await {
                return Ok(events);
            }
        }
    }

    fn is_me(&self, principal: PrincipalId) -> bool {
        self.info
            .sources
            .iter()
            .any(|source| source.me.principal == principal)
    }

    async fn event(
        &mut self,
        event: Event,
        judging: &mut JoinSet<(u64, Option<Verdict>)>,
    ) -> Result<(), Error> {
        self.db.add_event(&event).await?;
        let sender = event.sender.principal;
        if event.kind != Kind::Message || event.id <= self.info.resumed_after || self.is_me(sender)
        {
            return Ok(());
        }
        if let Some(command) = settings::parse(&event.text, |id| self.is_me(id)) {
            if command == Command::Kill {
                self.intent.forget();
            }
            return Ok(());
        }
        if !self.db.turn_runs().await? {
            self.addressed.clear();
        }
        if event.addressed {
            self.addressed.insert(sender);
        } else if !self.addressed.contains(&sender)
            && Settings::load(&self.db).await?.proactive
            && let Some(decision) = self.intent.observe(event.id)
        {
            self.decide(decision, judging).await?;
        }
        Ok(())
    }

    async fn decide(
        &mut self,
        decision: Decision,
        judging: &mut JoinSet<(u64, Option<Verdict>)>,
    ) -> Result<(), Error> {
        match decision {
            Decision::Classify { id, batch } => {
                let Some(judge) = self.judge() else {
                    self.intent.forget();
                    return Ok(());
                };
                judging.spawn(async move {
                    let verdict = judge.verdict(&batch).await.unwrap_or_else(|error| {
                        warn!(%error, "the classifier failed");
                        None
                    });
                    (id, verdict)
                });
            }
            // `/proactive off` may have come while the batch was judged.
            Decision::Wake { note, .. } => {
                if Settings::load(&self.db).await?.proactive {
                    let text = format!("[判定：{note}]");
                    agent::add_wake(&self.db, &self.config.socket, "intent", &text).await?;
                }
            }
        }
        Ok(())
    }

    /// A call on the image's intent model, if `/info` lists it.
    fn judge(&self) -> Option<Judge> {
        let chosen = self.config.model.as_ref()?;
        let model = (self.info.models.iter()).find(|model| model.model == chosen.model)?;
        Some(Judge {
            client: Arc::clone(&self.client),
            db: self.db.clone(),
            render: self.render.clone(),
            model: model.clone(),
            effort: chosen.effort.clone(),
            session: format!("sandbox-{}-intent", self.info.sandbox),
        })
    }
}

/// A classifier call: the lines before a batch and the batch, and what the
/// model says of them.
struct Judge {
    client: Arc<Client>,
    db: Db,
    render: Render,
    model: max_wire::Model,
    effort: Option<String>,
    session: String,
}

impl Judge {
    async fn verdict(
        &self,
        ids: &[EventId],
    ) -> Result<Option<Verdict>, Box<dyn std::error::Error + Send + Sync>> {
        let Some(&first) = ids.first() else {
            return Ok(None);
        };
        let mut before = self
            .db
            .events(
                "SELECT json FROM events WHERE id < ? ORDER BY id DESC LIMIT 20".to_owned(),
                &[first.to_string()],
            )
            .await?;
        before.reverse();
        let shown = |events: &[Event]| -> String {
            let lines = events
                .iter()
                .map(|event| named(&self.render.event(event), &event.mentions));
            lines.map(|line| line + "\n").collect()
        };
        let mut new = Vec::new();
        for &id in ids {
            new.extend(self.db.event(id).await?);
        }
        let items = [
            Arc::new(Item::system(SYSTEM)),
            Arc::new(Item::user(user(&shown(&before), &shown(&new)))),
        ];
        let mut call = self
            .client
            .call(
                &self.model,
                self.effort.as_deref(),
                &self.session,
                &items,
                &[],
            )
            .await?;
        let mut text = String::new();
        while let Some(piece) = call.next().await? {
            text.push_str(&piece);
        }
        Ok(parse(&text))
    }
}
