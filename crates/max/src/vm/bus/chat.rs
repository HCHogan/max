//! `io.maxx.Chat` on the bus: what a program of the conversation does in
//! the chat as Max's account.

use max_core::message::Draft;
use max_proto::Opaque;
use max_proto::chat::{Refused, Sending, Sent};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::{Caller, Undone, act, row};
use crate::conversation::Signal;
use crate::service::acts::Call;

/// `io.maxx.Chat`, for whichever conversation calls.
pub(super) struct Chat {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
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

    /// Sends `draft` to the caller's chat as Max's own words.
    async fn say(
        &self,
        draft: Opaque<Draft>,
        seen: Option<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let call = Call::Say {
            draft: draft.0,
            seen,
        };
        let acted = act(&self.signals, &self.caller, &mut peer, call, None);
        Ok(row(acted.await?)?)
    }

    /// Sends `draft` to the caller's chat as the system's line.
    async fn tell(
        &self,
        draft: Opaque<Draft>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let call = Call::Tell { draft: draft.0 };
        let acted = act(&self.signals, &self.caller, &mut peer, call, None);
        Ok(row(acted.await?)?)
    }

    /// Sends `message` to the caller's chat as Max's account.
    async fn send(
        &self,
        message: Sending,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let unit = message.unit.clone();
        let call = Call::Send(message);
        let acted = act(&self.signals, &self.caller, &mut peer, call, unit);
        Ok(row(acted.await?)?)
    }

    /// Changes the message `target` of the caller's chat.
    async fn edit(
        &self,
        target: i64,
        draft: Option<Opaque<Draft>>,
        components: Option<Vec<Opaque<Value>>>,
        via: String,
        unit: Option<String>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let call = Call::Edit {
            target,
            via,
            draft: draft.map(|draft| draft.0),
            components: components.map(|all| all.into_iter().map(|one| one.0).collect()),
        };
        act(&self.signals, &self.caller, &mut peer, call, unit).await?;
        Ok(())
    }

    /// Recalls the message `target` of the caller's chat.
    async fn recall(
        &self,
        target: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let call = Call::Recall { target };
        act(&self.signals, &self.caller, &mut peer, call, None).await?;
        Ok(())
    }

    /// Reacts to the message `target` of the caller's chat with `emoji`,
    /// as Max's own.
    async fn react(
        &self,
        target: i64,
        emoji: String,
        seen: Option<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let call = Call::React {
            target,
            emoji,
            seen,
        };
        let acted = act(&self.signals, &self.caller, &mut peer, call, None);
        Ok(row(acted.await?)?)
    }

    /// Reacts to the message `target` of the caller's chat with `emoji`,
    /// as the caller's tool `via`.
    async fn send_reaction(
        &self,
        target: i64,
        emoji: String,
        via: String,
        unit: Option<String>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let call = Call::SendReaction { target, emoji, via };
        let acted = act(&self.signals, &self.caller, &mut peer, call, unit);
        Ok(row(acted.await?)?)
    }
}
