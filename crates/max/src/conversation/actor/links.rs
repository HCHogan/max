//! `/link` and `/unlink` commands for managing directed cross-conversation VM
//! access links. Authorized for group owners, direct-chat participants, and bot
//! owners. See `docs/design/vm-and-jobs.md`.

use chrono::Utc;
use color_eyre::eyre::Result;
use max_core::ids::ConversationId;
use max_db::links::{self, Peer};
use max_db::platform::ConversationKind;

use super::Conversation;
use crate::command;

impl Conversation {
    /// Handles `/link`: without an argument, issues a single-use code to redeem
    /// in the target conversation; with `code`, grants the issuing conversation
    /// one-way access to this conversation's VM.
    pub(super) async fn link(&mut self, code: Option<&str>) -> Result<String> {
        let here = self.place.conversation;
        let codes = &self.shared.links;
        let now = std::time::Instant::now();
        let Some(code) = code else {
            let code = codes.issue(here, now);
            let how = command::how(ConversationKind::Group, &self.place.my_name, "/link");
            return Ok(format!(
                "link code: {code} (valid 10m, single-use)\n\
                 run in target chat: /link {code} (in a group: {how} {code})\n\
                 access: one-way (this chat -> target VM)"
            ));
        };
        // Peek before redeeming so accidental self-redemption leaves the code valid.
        if codes.peek(code, now) == Some(here) {
            return Ok(format!(
                "error: code was issued in this chat; run /link {code} in the target chat"
            ));
        }
        let Some(from) = codes.redeem(code, now) else {
            return Ok("error: invalid or expired code".to_owned());
        };
        let mut conn = self.shared.services.pool.acquire().await?;
        let made = links::link(&mut conn, from, here, Utc::now()).await?;
        let from = peer(&mut conn, from).await?;
        if !made {
            return Ok(format!("already linked with {from}"));
        }
        let unlink = format!("/unlink c#{}", from.conversation);
        let how = command::how(self.place.kind, &self.place.my_name, &unlink);
        Ok(format!(
            "linked: {from} -> this VM (one-way, full access)\nrun {how} to revoke"
        ))
    }

    /// Handles `/unlink c#N`, revoking VM access links in both directions between
    /// this conversation and `c#N`.
    pub(super) async fn unlink(&mut self, handle: Option<&str>) -> Result<String> {
        let Some(other) = handle.and_then(links::named) else {
            let (kind, me) = (self.place.kind, &self.place.my_name);
            let how = command::how(kind, me, "/unlink c#N");
            let status = command::how(kind, me, "/status");
            return Ok(format!("usage: {how} (run {status} to see linked chats)"));
        };
        let mut conn = self.shared.services.pool.acquire().await?;
        if links::unlink(&mut conn, self.place.conversation, other).await? == 0 {
            return Ok(format!("not linked with c#{other}"));
        }
        let other = peer(&mut conn, other).await?;
        Ok(format!("unlinked: {other}"))
    }

    /// Returns formatted lists of `[outgoing, incoming]` linked conversations
    /// (by `c#N` ID) for `/status`, or `None` when empty.
    pub(super) async fn linked(&self) -> Result<[Option<String>; 2]> {
        let here = self.place.conversation;
        let mut conn = self.shared.services.pool.acquire().await?;
        let enterable = links::enterable(&mut conn, here).await?;
        let enterers = links::enterers(&mut conn, here).await?;
        Ok([enterable, enterers].map(|peers| {
            let number = |peer: &Peer| format!("c#{}", peer.conversation);
            let peers: Vec<String> = peers.iter().map(number).collect();
            (!peers.is_empty()).then(|| peers.join(" · "))
        }))
    }
}

/// Loads peer metadata for `conversation`, falling back to an untitled [`Peer`].
pub(super) async fn peer(
    conn: &mut max_db::PgConnection,
    conversation: ConversationId,
) -> Result<Peer> {
    let peer = links::peer(conn, conversation).await?;
    Ok(peer.unwrap_or(Peer {
        conversation,
        title: None,
    }))
}
