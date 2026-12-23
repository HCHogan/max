//! What the gateways, the routes and the host's commands share: the
//! ledger, the store, the adapters, and the newest event, which an event
//! stream waits on.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use chrono::FixedOffset;
use max_db::events::{self, NewEvent, Recorded};
use max_db::sandboxes::{self, Source};
use max_db::{Conn, Db};
use max_wire::{Attachment, EventId, Kind, Platform, PrincipalId, Sender};
use tokio::sync::watch;

use crate::config::Price;
use crate::host::Codes;
use crate::quote;
use crate::source::{Adapter, Adapters, Inbound, Said, Speaker};
use crate::store::Store;
use crate::vm::Vms;

pub struct Hub {
    pub db: Db,
    pub store: Store,
    /// What a chat's files are fetched with ([`crate::fetch::client`]).
    pub fetch: reqwest::Client,
    pub adapters: Adapters,
    /// The bot's owners, `(platform, account)`.
    pub owners: HashSet<(Platform, String)>,
    /// Who else may chat with the bot directly.
    pub direct: HashSet<(Platform, String)>,
    pub offset: FixedOffset,
    /// The models, background-agent default, and keyed APIs, as `GET /info` lists them.
    pub models: Vec<max_wire::Model>,
    pub job: Option<max_wire::JobModel>,
    pub apis: Vec<max_wire::Api>,
    /// Each `provider/model`'s price, which `/host usage` reckons by.
    pub prices: HashMap<String, Price>,
    pub vms: Option<Vms>,
    pub codes: Codes,
    /// The newest event of all.
    pub head: watch::Sender<EventId>,
    /// When each source was last shown typing.
    pub typed: Mutex<HashMap<String, Instant>>,
    /// The bot's principal by platform and account, once it is known.
    pub mine: Mutex<HashMap<(Platform, String), PrincipalId>>,
}

impl std::fmt::Debug for Hub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hub").finish_non_exhaustive()
    }
}

impl Hub {
    /// Records `inbound`, in `source`, with its files as fetched; not an
    /// edit, recall or reaction of a message the ledger doesn't have. A
    /// recall told without who did it is put down to the message's sender.
    /// A message that quotes the bot's addresses it, whether or not the
    /// platform says so, and one whose quote isn't found starts with what
    /// the quote shows.
    ///
    /// # Errors
    ///
    /// Returns an error if the ledger can't be written.
    pub async fn record(
        &self,
        source: &Source,
        inbound: &Inbound,
        attachments: &[Attachment],
    ) -> sqlx::Result<Option<Recorded>> {
        let mut conn = self.db.write().await?;
        let platform = source.platform;
        let mut target = match &inbound.target {
            Some(native) => events::by_native(&mut conn, source, native).await?,
            None => None,
        };
        if target.is_none()
            && let Some(quoted) = &inbound.quoted
        {
            target = quote::find(&mut conn, source, quoted).await?;
        }
        if target.is_none() && !matches!(inbound.kind, Kind::Message | Kind::Other) {
            return Ok(None);
        }
        let of_target = match target {
            Some(target) if inbound.sender.native_id.is_empty() => {
                events::get(&mut conn, source.sandbox, target).await?
            }
            _ => None,
        };
        let sender = match of_target {
            Some(event) => event.sender,
            None => self.sender(&mut conn, platform, &inbound.sender).await?,
        };
        let addressed = inbound.addressed
            || self
                .quotes_me(&mut conn, source, inbound.kind, target, &sender)
                .await?;
        let mut text = String::new();
        // A command is known by how its message starts.
        if target.is_none()
            && !is_command(&inbound.said)
            && let Some(line) = inbound.quoted.as_ref().and_then(quote::line)
        {
            text.push_str(&line);
            text.push('\n');
        }
        let mut mentions = BTreeMap::new();
        for piece in &inbound.said {
            match piece {
                Said::Text(said) => text.push_str(said),
                Said::Mention { native_id, name } => {
                    let principal =
                        sandboxes::principal_of(&mut conn, platform, native_id, name).await?;
                    text.push_str(&format!("<@{principal}>"));
                    mentions.insert(principal, name.clone());
                }
                Said::All => text.push_str("<@all>"),
            }
        }
        let event = NewEvent {
            sandbox: source.sandbox,
            source: &source.id,
            at: inbound.at,
            kind: inbound.kind,
            sender: &sender,
            addressed,
            target,
            text: &text,
            mentions: &mentions,
            attachments,
            native_id: inbound.native_id.as_deref(),
            quote_id: inbound.quote_id.as_deref(),
            raw: &inbound.raw,
        };
        self.write(&mut conn, &event).await.map(Some)
    }

    /// Whether an event of `kind` by `sender` is a message that quotes one of
    /// the bot's, `target`.
    async fn quotes_me(
        &self,
        conn: &mut Conn,
        source: &Source,
        kind: Kind,
        target: Option<EventId>,
        sender: &Sender,
    ) -> sqlx::Result<bool> {
        let (Kind::Message, Some(target), Some(adapter)) =
            (kind, target, self.adapter(source.platform))
        else {
            return Ok(false);
        };
        let me = self.me(conn, adapter).await?;
        if sender.principal == me {
            return Ok(false);
        }
        let quoted = events::get(conn, source.sandbox, target).await?;
        Ok(quoted.is_some_and(|quoted| quoted.sender.principal == me))
    }

    /// Writes `event` and tells the streams of it.
    ///
    /// # Errors
    ///
    /// Returns an error if the ledger can't be written.
    pub async fn write(&self, conn: &mut Conn, event: &NewEvent<'_>) -> sqlx::Result<Recorded> {
        let recorded = events::record(conn, event).await?;
        if recorded.new {
            self.head.send_if_modified(|head| {
                let newer = recorded.id > *head;
                *head = (*head).max(recorded.id);
                newer
            });
        }
        Ok(recorded)
    }

    /// The sender `speaker` is in the ledger.
    ///
    /// # Errors
    ///
    /// Returns an error if the ledger can't be written.
    pub async fn sender(
        &self,
        conn: &mut Conn,
        platform: Platform,
        speaker: &Speaker,
    ) -> sqlx::Result<Sender> {
        let principal =
            sandboxes::principal_of(conn, platform, &speaker.native_id, &speaker.name).await?;
        Ok(Sender {
            principal,
            name: speaker.name.clone(),
            role: speaker.role,
            is_owner: self.owners.contains(&(platform, speaker.native_id.clone())),
        })
    }

    /// The bot as the sender of what it sends on `platform`.
    #[must_use]
    pub fn bot(&self, adapter: &dyn Adapter) -> Speaker {
        let me = adapter.me();
        Speaker {
            native_id: me.id.clone(),
            name: me.name.clone(),
            role: None,
        }
    }

    /// The adapter of `platform`.
    #[must_use]
    pub fn adapter(&self, platform: Platform) -> Option<&dyn Adapter> {
        self.adapters.get(&platform).map(AsRef::as_ref)
    }

    /// The bot's principal on `platform`.
    ///
    /// # Errors
    ///
    /// Returns an error if the ledger can't be written.
    pub async fn me(&self, conn: &mut Conn, adapter: &dyn Adapter) -> sqlx::Result<PrincipalId> {
        if let Some(principal) = self.known_me(adapter) {
            return Ok(principal);
        }
        let me = adapter.me();
        let principal = sandboxes::principal_of(conn, adapter.platform(), &me.id, &me.name).await?;
        let mut mine = self.mine.lock().unwrap_or_else(PoisonError::into_inner);
        mine.insert((adapter.platform(), me.id.clone()), principal);
        Ok(principal)
    }

    /// The bot's principal on `platform`, if [`Self::me`] has found it.
    #[must_use]
    pub fn known_me(&self, adapter: &dyn Adapter) -> Option<PrincipalId> {
        let mine = self.mine.lock().unwrap_or_else(PoisonError::into_inner);
        mine.get(&(adapter.platform(), adapter.me().id.clone()))
            .copied()
    }
}

/// Whether a message is a command, the agent's or the host's: it starts with
/// a slash, after any mentions.
fn is_command(said: &[Said]) -> bool {
    (said.iter())
        .find_map(|piece| match piece {
            Said::Text(text) => Some(text.trim_start()).filter(|text| !text.is_empty()),
            Said::Mention { .. } | Said::All => None,
        })
        .is_some_and(|text| text.starts_with('/'))
}
