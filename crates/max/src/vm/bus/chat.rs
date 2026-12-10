//! `io.maxx.Chat` on the bus: what an agent in the conversation's VM says
//! outside a turn. Each call is a post the agent inside `max` makes through
//! its `Poster`, put on the wire.

use max_core::ids::MessageId;
use max_proto::chat::Refused;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::calling;
use crate::conversation::{Act, Notice, Post, Signal};
use crate::service::Whose;

/// `io.maxx.Chat`, for whichever conversation calls.
pub(super) struct Chat {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) whose: Whose,
}

impl Chat {
    /// Hands `act` to the caller's conversation's actor, which posts it:
    /// like the agent inside `max`, the caller doesn't wait for the row.
    async fn post<Sock>(&self, peer: &mut PeerInfo<'_, Sock>, act: Act) -> Result<(), Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = calling(&self.whose, peer)
            .await
            .ok_or(Refused::NoConversation)?;
        let post = Post { act, receipt: None };
        let (taken, told) = oneshot::channel();
        let signal = Signal::Post {
            conversation,
            post,
            taken,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        told.await.map_err(|_| Refused::Unavailable)
    }
}

#[interface("io.maxx.Chat")]
impl<Sock> Chat
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// Posts `text` as the answer to a command.
    async fn answer(
        &self,
        text: String,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        self.post(&mut peer, Act::Answer { text }).await
    }

    /// Tells of a turn that failed.
    async fn notice(
        &self,
        to: Option<i64>,
        text: String,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let notice = match to {
            Some(to) => Notice::Reply {
                to: MessageId::new(to),
                text,
            },
            None => Notice::Kept { text },
        };
        self.post(&mut peer, Act::Notice(notice)).await
    }
}
