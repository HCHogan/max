//! What Max's account says in the chat: rows the actor commits and hands
//! to the sender, for a turn, a command's answer or a tool.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use color_eyre::eyre::Result;
use max_core::ids::{MessageId, TurnId};
use max_core::message::{Draft, DraftNode, Message};
use max_core::render::{Mark, Via};
use tracing::warn;

use super::{Conversation, Does, Outgoing};
use crate::conversation::ingest::{self, By};
use crate::conversation::project;
use crate::conversation::{Act, Post, Receipt, Refused};

impl Conversation {
    /// What a tool says or does, called from the VM: by a turn's program,
    /// whose result tells the core what it did, or by any other there.
    pub(super) async fn post(&mut self, post: Post) -> Result<()> {
        let Post { act, receipt } = post;
        if let Some(refused) = self.refuses(Does::ACTS) {
            if let Some(receipt) = receipt {
                let _ = receipt.send(Err(refused.into()));
            }
            return Ok(());
        }
        match act {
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
            Act::Queue { draft, via, unit } => {
                let by = By::Program {
                    via: Some(via),
                    quiet: false,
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

    /// Commits what Max's account says, `by` whom, and hands it to the
    /// sender; the row and when it was committed, if it was. A running
    /// core is fed what a tool from the VM or the host said, as it is
    /// others' rows: the chat has it. Its own words are in its transcript.
    pub(super) async fn say(
        &mut self,
        draft: Draft,
        turn: Option<TurnId>,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<Option<(MessageId, DateTime<Utc>)>> {
        // What a running core is fed, as it is others' rows.
        let fed = matches!(by, By::Program { .. } | By::Host).then(|| project::by_mark(&by));
        let (reactions, draft) = reactions(draft);
        let mut receipt = receipt;
        if !reactions.is_empty() {
            // The receipt hears of the message, or of the first reaction
            // when that is all there is.
            let alone = draft.nodes.is_empty();
            let mut first = None;
            for (target, emoji) in reactions {
                let mut conn = self.shared.services.pool.acquire().await?;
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
                if let Some(mark) = fed {
                    self.feed(&[(&message, mark)]).await?;
                }
                first.get_or_insert((message.id, message.at));
            }
            if alone {
                return Ok(first);
            }
        }
        let mut conn = self.shared.services.pool.acquire().await?;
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
        if let Some(mark) = fed {
            self.feed(&[(&message, mark)]).await?;
        }
        Ok(Some((message.id, message.at)))
    }

    /// Takes back `target`, as `say` says something, and shows a running
    /// core that it went.
    pub(super) async fn unsend(
        &mut self,
        target: MessageId,
        receipt: Option<Receipt>,
    ) -> Result<Option<(MessageId, DateTime<Utc>)>> {
        let mut conn = self.shared.services.pool.acquire().await?;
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
        // The chat sees the message go.
        self.feed(&[(&message, Mark::None)]).await?;
        Ok(Some((message.id, message.at)))
    }

    /// Changes `target`, a message of Max's account, to `draft`, `by` a
    /// program, and shows a running core the change, as the chat sees it.
    async fn edit(
        &mut self,
        target: MessageId,
        draft: Draft,
        by: By,
        receipt: Option<Receipt>,
    ) -> Result<()> {
        let fed = project::by_mark(&by);
        let mut conn = self.shared.services.pool.acquire().await?;
        let (now, offset) = (Utc::now(), self.shared.services.offset);
        let edited = ingest::edited(&mut conn, &self.place, target, draft, by, now, offset).await?;
        drop(conn);
        if let Some(message) = self.hand_over(edited, receipt, Refused::NoSuchMessage) {
            self.feed(&[(&message, fed)]).await?;
        }
        Ok(())
    }

    /// A row of Max's that was committed, for the sender: the row; if
    /// none was, the receipt hears `why` at once.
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

/// The reactions in `draft`, each a row of its own, and what else it says.
fn reactions(draft: Draft) -> (Vec<(MessageId, String)>, Draft) {
    let (reactions, mut nodes): (Vec<_>, Vec<_>) = draft
        .nodes
        .into_iter()
        .partition(|node| matches!(node, DraftNode::React { .. }));
    // What stood between a reaction and the words.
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
