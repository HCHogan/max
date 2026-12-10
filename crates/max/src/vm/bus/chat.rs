//! `io.maxx.Chat` on the bus: what an agent in the conversation's VM says
//! outside a turn. Each call is a post the agent inside `max` makes through
//! its `Poster`, put on the wire.

use max_core::ids::MessageId;
use max_core::message::ConversationKind;
use max_proto::chat::{About, Refused};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::calling;
use crate::conversation::{Act, Notice, Post, Signal};
use crate::service::{self, Whose};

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
    /// What an agent in the caller's VM goes by.
    async fn about(
        &self,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<About, Refused> {
        let conversation = calling(&self.whose, &mut peer)
            .await
            .ok_or(Refused::NoConversation)?;
        let (reply, answer) = oneshot::channel();
        let signal = Signal::About {
            conversation,
            reply,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        let about = answer.await.map_err(|_| Refused::Unavailable)?;
        Ok(About {
            conversation: conversation.get(),
            group: about.place.kind == ConversationKind::Group,
            me: about.place.me.identity.get(),
            agent: about.agent,
            stopped: about.stopped,
            idle_window_secs: about.idle_window_secs,
            tools: service::tool::DECLARATIONS.clone(),
            served: service::tool::TOOLS
                .iter()
                .map(|tool| tool.name.to_owned())
                .collect(),
            platform: about.notes,
            apis: about.apis,
        })
    }

    /// Shows the chat that Max is typing.
    async fn typing(
        &self,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let conversation = calling(&self.whose, &mut peer)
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
}
