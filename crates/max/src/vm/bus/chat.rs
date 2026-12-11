//! `io.maxx.Chat` on the bus: what a program of the conversation does in
//! the chat as Max's account.

use max_core::message::Draft;
use max_proto::Opaque;
use max_proto::chat::{Origin, Refused, Sending, Sent};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::{Caller, Undone, act};
use crate::conversation::Signal;
use crate::service::acts;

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
        let args = json!({ "draft": draft, "seen": seen });
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::SAY,
            args,
            None,
        );
        Ok(acted.await?)
    }

    /// Sends `draft` to the caller's chat as the system's line.
    async fn tell(
        &self,
        draft: Opaque<Draft>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let args = json!({ "draft": draft });
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::TELL,
            args,
            None,
        );
        Ok(acted.await?)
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

    /// Reacts to the message `target` of the caller's chat with `emoji`.
    async fn react(
        &self,
        target: i64,
        emoji: String,
        from: Option<Origin>,
        seen: Option<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let (via, unit) = match from {
            Some(Origin { via, unit }) => (Some(via), unit),
            None => (None, None),
        };
        let args = json!({ "target": target, "emoji": emoji, "via": via, "seen": seen });
        let acted = act(
            &self.signals,
            &self.caller,
            &mut peer,
            acts::REACT,
            args,
            unit,
        );
        Ok(acted.await?)
    }
}
