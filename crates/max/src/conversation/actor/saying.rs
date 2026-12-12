//! Commits and dispatches what Max's account sends: what a VM's programs
//! ask for over the bus, a turn's words among them, and the host's answers
//! to its commands.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_core::ids::MessageId;
use max_core::message::{Draft, Message};
use tracing::warn;

use super::{Conversation, Outgoing};
use crate::conversation::ingest::{self, By};
use crate::conversation::{Act, Post, Receipt, Refused};

impl Conversation {
    /// Does what the [`Post`] of an act asks (a turn's or a background
    /// unit's), under the rules of `/stop` and `/kill`.
    pub(super) async fn post(&mut self, post: Post) -> Result<()> {
        let Post { act, receipt, seen } = post;
        // A command is answered under `/stop` too, whoever answers it, and
        // a turn that failed is told of.
        let act = match act {
            Act::Tell { draft } => {
                let said = self.say(draft, By::Host, None).await?;
                if let Some(receipt) = receipt {
                    let row = said.map(|(id, _)| id);
                    let _ = receipt.send(row.ok_or(Refused::NothingToSay));
                }
                return Ok(());
            }
            act => act,
        };
        if let Some(refused) = self.refuses() {
            if let Some(receipt) = receipt {
                let _ = receipt.send(Err(refused));
            }
            return Ok(());
        }
        // What was ended by a `/kill` says nothing after it, though whoever
        // says it may not have read the order yet.
        if seen.is_some() && self.killed > seen {
            if let Some(receipt) = receipt {
                let _ = receipt.send(Err(Refused::Killed));
            }
            return Ok(());
        }
        match act {
            Act::Say { draft } => {
                let said = self.say(draft, By::Max, None).await?;
                if let Some(receipt) = receipt {
                    let row = said.map(|(id, _)| id);
                    let _ = receipt.send(row.ok_or(Refused::NothingToSay));
                }
            }
            Act::Send {
                draft,
                via,
                options,
                unit,
                queued,
            } => {
                let by = By::Program {
                    via: Some(via),
                    quiet: options.quiet,
                    unit,
                    level: options.level,
                    title: options.title,
                    components: options.components,
                };
                if queued {
                    let said = self.say(draft, by, None).await?;
                    if let Some(receipt) = receipt {
                        let row = said.map(|(id, _)| id);
                        let _ = receipt.send(row.ok_or(Refused::NothingToSay));
                    }
                } else {
                    self.say(draft, by, receipt).await?;
                }
            }
            Act::Tell { .. } => unreachable!("said above"),
            Act::Unsend(target) => {
                self.unsend(target, receipt).await?;
            }
            Act::React {
                target,
                emoji,
                via,
                unit,
            } => {
                let by = match via {
                    Some(via) => By::Program {
                        via: Some(via),
                        quiet: false,
                        unit,
                        level: None,
                        title: None,
                        components: None,
                    },
                    None => By::Max,
                };
                self.react(target, emoji, by, receipt).await?;
            }
            Act::Edit {
                target,
                draft,
                components,
                via,
                unit,
            } => {
                let by = By::Program {
                    via: Some(via),
                    quiet: false,
                    unit,
                    level: None,
                    title: None,
                    components,
                };
                self.edit(target, draft, by, receipt).await?;
            }
        }
        Ok(())
    }

    /// Commits a draft emitted by `by` and enqueues it for outbound delivery,
    /// returning the committed row ID and timestamp if anything was sent.
    ///
    /// The agent reads the row in the ledger as it reads any other, so an
    /// open turn sees what the host and other programs said in the chat.
    pub(super) async fn say(
        &mut self,
        draft: Draft,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<Option<(MessageId, DateTime<Utc>)>> {
        let mut conn = self.shared.services.db.write().await?;
        let said = ingest::said(
            &mut conn,
            &self.place,
            draft,
            by,
            Utc::now(),
            self.shared.services.offset,
        )
        .await?;
        drop(conn);
        let Some(message) = self.hand_over(said, receipt, Refused::NothingToSay) else {
            return Ok(None);
        };
        Ok(Some((message.id, message.at)))
    }

    /// Commits a reaction to `target` and dispatches it to the outbound
    /// sender. Max's own is answered here, at its commit; a tool's when the
    /// platform has taken it.
    async fn react(
        &mut self,
        target: MessageId,
        emoji: String,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<()> {
        let own = matches!(by, By::Max);
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let row = ingest::react(&mut conn, &self.place, target, emoji, by, now, offset).await?;
        drop(conn);
        if !own {
            self.hand_over(row, receipt, Refused::NoSuchMessage);
            return Ok(());
        }
        let reacted = self.hand_over(row, None, Refused::NoSuchMessage);
        if let Some(receipt) = receipt {
            let row = reacted.map(|message| message.id);
            let _ = receipt.send(row.ok_or(Refused::NoSuchMessage));
        }
        Ok(())
    }

    /// Commits a recall for `target` and dispatches it to the outbound sender.
    pub(super) async fn unsend(
        &mut self,
        target: MessageId,
        receipt: Option<Receipt>,
    ) -> Result<Option<(MessageId, DateTime<Utc>)>> {
        let mut conn = self.shared.services.db.write().await?;
        let unsend = ingest::unsend(
            &mut conn,
            &self.place,
            target,
            Utc::now(),
            self.shared.services.offset,
        )
        .await?;
        drop(conn);
        let Some(message) = self.hand_over(unsend, receipt, Refused::NoSuchMessage) else {
            return Ok(None);
        };
        Ok(Some((message.id, message.at)))
    }

    /// Commits an edit to `target` (one of Max's messages) from a VM program
    /// and dispatches it to the outbound sender.
    async fn edit(
        &mut self,
        target: MessageId,
        draft: Draft,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<()> {
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let edited = ingest::edited(&mut conn, &self.place, target, draft, by, now, offset).await?;
        drop(conn);
        self.hand_over(edited, receipt, Refused::NoSuchMessage);
        Ok(())
    }

    /// Publishes a committed outbound row to subscribers and the platform sender,
    /// or fails `receipt` immediately with `why` if nothing was committed.
    pub(super) fn hand_over(
        &mut self,
        committed: Option<Message>,
        receipt: Option<Receipt>,
        why: Refused,
    ) -> Option<Arc<Message>> {
        let Some(message) = committed else {
            if let Some(receipt) = receipt {
                let _ = receipt.send(Err(why));
            }
            return None;
        };
        let message = Arc::new(message);
        self.committed(&message);
        let outgoing = Outgoing {
            place: Arc::clone(&self.place),
            message: Arc::clone(&message),
            receipt,
        };
        let sender = self.shared.outbound.get(&self.place.platform);
        let unsent = match sender {
            Some(sender) => sender.send(outgoing).err().map(|unsent| unsent.0),
            None => Some(outgoing),
        };
        if let Some(unsent) = unsent {
            warn!(message = %message.id, "the platform's sender is gone");
            if let Some(receipt) = unsent.receipt {
                let why = "the row is kept, and nothing sends it to the platform now";
                let _ = receipt.send(Err(Refused::Unsent(why.to_owned())));
            }
        }
        Some(message)
    }
}
