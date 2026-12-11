//! `io.maxx.Media` on the bus: the host's library of stickers.

use max_db::{recall, stickers};
use max_proto::ledger::{TERM_CHARS, TERMS};
use max_proto::media::{Refused, STICKERS, Sticker, Stickers};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::Caller;
use crate::conversation::Signal;
use crate::vm::events;

/// `io.maxx.Media`, for whichever conversation calls.
pub(super) struct Media {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
}

#[interface("io.maxx.Media")]
impl<Sock> Media
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// The stickers whose descriptions have any of `terms`.
    async fn stickers(
        &self,
        terms: Vec<String>,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Stickers, Refused> {
        let conversation = self.caller.of(&mut peer).await;
        let conversation = conversation.ok_or(Refused::NoConversation)?;
        let terms: Vec<String> = terms
            .iter()
            .map(|term| recall::fold(term).into_iter().collect())
            .collect();
        let long = |term: &String| term.is_empty() || term.chars().count() > TERM_CHARS;
        if terms.is_empty() || terms.len() > TERMS || terms.iter().any(long) {
            return Err(Refused::Invalid);
        }
        let follow = events::follow(&self.signals, conversation).await;
        let follow = follow.ok_or(Refused::Unavailable)?;
        let count = u8::try_from(count.min(STICKERS)).unwrap_or(u8::MAX);
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            stickers::matching(&mut conn, &terms, count).await
        };
        let found = read.await.map_err(|error| {
            warn!(%conversation, %error, "couldn't read the stickers a program asked for");
            Refused::Failed
        })?;
        let sticker = |sticker: stickers::Sticker| Sticker {
            message: sticker.message.get(),
            ordinal: u32::from(sticker.ordinal),
            description: sticker.caption,
        };
        Ok(Stickers {
            stickers: found.into_iter().map(sticker).collect(),
        })
    }
}
