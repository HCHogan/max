//! Outbound message committing and dispatch for model turns, slash-command
//! replies, and VM tool actions.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_core::ids::{MessageId, TurnId};
use max_core::message::{Draft, DraftNode, Message};
use max_core::render::Via;
use tracing::warn;

use super::{Conversation, Does, Outgoing};
use crate::conversation::ingest::{self, By};
use crate::conversation::{Act, Notice, Post, Receipt, Refused};

impl Conversation {
    /// Executes an out-of-band [`Post`] requested by a VM tool (from either a
    /// turn's program or a background unit), enforcing stop/shutdown rules.
    pub(super) async fn post(&mut self, post: Post) -> Result<()> {
        let Post { act, receipt, seen } = post;
        // A command is answered under `/stop` too, whoever answers it, and
        // a turn that failed is told of.
        let act = match act {
            Act::Answer { text } => {
                let nodes = vec![DraftNode::Text { text }];
                let draft = Draft {
                    reply_to: None,
                    nodes,
                };
                self.say(draft, None, By::Host, receipt).await?;
                return Ok(());
            }
            Act::Notice(notice) => return self.notice(notice, receipt).await,
            act => act,
        };
        if let Some(refused) = self.refuses(Does::ACTS) {
            if let Some(receipt) = receipt {
                let _ = receipt.send(Err(refused.into()));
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
            Act::Speak { draft } => {
                let said = self.say(draft, None, By::Max, None).await?;
                if let Some(receipt) = receipt {
                    let row = said.map(|(id, _)| id);
                    let _ = receipt.send(row.ok_or(Refused::NothingToSay));
                }
            }
            Act::Say {
                draft,
                via,
                options,
                unit,
            } => {
                let by = By::Program {
                    via: Some(via),
                    quiet: options.quiet,
                    unit,
                    level: options.level,
                    title: options.title,
                    components: options.components,
                };
                self.say(draft, None, by, receipt).await?;
            }
            Act::Queue {
                draft,
                via,
                quiet,
                unit,
            } => {
                let by = By::Program {
                    via: Some(via),
                    quiet,
                    unit,
                    level: None,
                    title: None,
                    components: None,
                };
                let said = self.say(draft, None, by, None).await?;
                if let Some(receipt) = receipt {
                    let row = said.map(|(id, _)| id);
                    let _ = receipt.send(row.ok_or(Refused::NothingToSay));
                }
            }
            Act::Answer { .. } | Act::Notice(_) => unreachable!("said above"),
            Act::Unsend(target) => {
                self.unsend(target, receipt).await?;
            }
            Act::Edit {
                target,
                draft,
                components,
                unit,
            } => {
                let by = By::Program {
                    via: Some(Via::EditMessage),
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

    /// Tells of a turn that failed: the host's line in reply to whoever is
    /// owed it, or a row only later turns read, which wakes nobody.
    pub(super) async fn notice(&mut self, notice: Notice, receipt: Option<Receipt>) -> Result<()> {
        let (reply_to, text, by) = match notice {
            Notice::Reply { to, text } => (Some(to), text, By::Host),
            Notice::Kept { text } => (None, text, By::Failed),
        };
        let nodes = vec![DraftNode::Text { text }];
        let draft = Draft { reply_to, nodes };
        if by == By::Host {
            self.say(draft, None, by, receipt).await?;
            return Ok(());
        }
        let mut conn = self.shared.services.db.write().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let said = ingest::said(&mut conn, &self.place, draft, None, by, now, offset);
        let said = said.await?;
        drop(conn);
        let row = said.map(|message| {
            let message = Arc::new(message);
            self.committed(&message);
            message.id
        });
        if let Some(receipt) = receipt {
            let _ = receipt.send(row.ok_or(Refused::NothingToSay));
        }
        Ok(())
    }

    /// Commits a draft emitted by `by` and enqueues it for outbound delivery,
    /// returning the committed row ID and timestamp if anything was sent.
    ///
    /// A running core reads host and VM-program messages in the ledger, so it
    /// stays in sync with chat output; its own model output is in its transcript.
    pub(super) async fn say(
        &mut self,
        draft: Draft,
        turn: Option<TurnId>,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<Option<(MessageId, DateTime<Utc>)>> {
        let (reactions, draft) = reactions(draft);
        let mut receipt = receipt;
        if !reactions.is_empty() {
            // Attach the receipt to the main message, or to the first reaction if
            // the draft contains only reactions.
            let alone = draft.nodes.is_empty();
            let mut first = None;
            for (target, emoji) in reactions {
                let mut conn = self.shared.services.db.write().await?;
                let (now, offset) = (Utc::now(), self.shared.services.offset);
                let by = by.clone();
                let row =
                    ingest::react(&mut conn, &self.place, target, emoji, turn, by, now, offset);
                let row = row.await?;
                drop(conn);
                let told = if alone { receipt.take() } else { None };
                let Some(message) = self.hand_over(row, told, Refused::NoSuchMessage) else {
                    continue;
                };
                first.get_or_insert((message.id, message.at));
            }
            if alone {
                return Ok(first);
            }
        }
        let mut conn = self.shared.services.db.write().await?;
        let said = ingest::said(
            &mut conn,
            &self.place,
            draft,
            turn,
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
            None,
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
        if sender.is_none_or(|sender| sender.send(outgoing).is_err()) {
            warn!(message = %message.id, "the platform's sender is gone");
        }
        Some(message)
    }
}

/// Extracts reaction nodes from `draft` (each committed as its own row) and
/// returns the remaining draft content.
fn reactions(draft: Draft) -> (Vec<(MessageId, String)>, Draft) {
    let (reactions, mut nodes): (Vec<_>, Vec<_>) = draft
        .nodes
        .into_iter()
        .partition(|node| matches!(node, DraftNode::React { .. }));
    // Trim whitespace left behind after stripping reaction nodes.
    if !reactions.is_empty() {
        Draft::trim(&mut nodes);
    }
    let reactions = reactions
        .into_iter()
        .filter_map(|node| match node {
            DraftNode::React { target, emoji } => Some((target, emoji)),
            _ => None,
        })
        .collect();
    let draft = Draft {
        reply_to: draft.reply_to,
        nodes,
    };
    (reactions, draft)
}
