//! `io.maxx.Chat` on the bus: what a program of the conversation does in
//! the chat as Max's account, what an agent in its VM says outside a turn,
//! and what it asks about the chat and its people.

use max_core::ids::MessageId;
use max_core::message::Draft;
use max_proto::Opaque;
use max_proto::chat::{Refused, Sending, Sent};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::{Caller, Undone, act};
use crate::conversation::{Act, Notice, Post, Signal};
use crate::service::acts;

/// `io.maxx.Chat`, for whichever conversation calls.
pub(super) struct Chat {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
}

impl Chat {
    /// Hands `act` to the caller's conversation's actor, which posts it:
    /// like the agent inside `max`, the caller doesn't wait for the row.
    async fn post<Sock>(&self, peer: &mut PeerInfo<'_, Sock>, act: Act) -> Result<(), Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.caller.of(peer).await.ok_or(Refused::NoConversation)?;
        let post = Post {
            act,
            receipt: None,
            seen: None,
        };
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

impl From<Undone> for Refused {
    fn from(undone: Undone) -> Self {
        match undone {
            Undone::NoConversation => Self::NoConversation,
            Undone::Unavailable => Self::Unavailable,
            Undone::Failed { code, message } => Self::Failed { code, message },
        }
    }
}

#[interface("io.maxx.Chat")]
impl<Sock> Chat
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// Shows the chat that Max is typing.
    async fn typing(
        &self,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let conversation = self
            .caller
            .of(&mut peer)
            .await
            .ok_or(Refused::NoConversation)?;
        let signal = Signal::Typing { conversation };
        self.signals.send(signal).map_err(|_| Refused::Unavailable)
    }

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

    /// Sends `message` to the caller's chat as Max's account.
    async fn send(
        &self,
        message: Sending,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let unit = message.unit.clone();
        let args = serde_json::to_value(message).map_err(|_| Refused::Unavailable)?;
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::SEND,
            args,
            unit,
        );
        Ok(acted.await?)
    }

    /// Changes the message `target` of the caller's chat.
    async fn edit(
        &self,
        target: i64,
        draft: Option<Opaque<Draft>>,
        components: Option<Vec<Opaque<Value>>>,
        unit: Option<String>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let args = json!({ "target": target, "draft": draft, "components": components });
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::EDIT,
            args,
            unit,
        );
        Ok(acted.await?)
    }

    /// Recalls the message `target` of the caller's chat.
    async fn recall(
        &self,
        target: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let args = json!({ "target": target });
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::RECALL,
            args,
            None,
        );
        Ok(acted.await?)
    }
}
