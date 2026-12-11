//! `io.maxx.Chat` on the bus: what a program of the conversation does in
//! the chat as Max's account, what an agent in its VM says outside a turn,
//! and what it asks about the chat and its people.

use max_core::ids::{IdentityId, MessageId, PrincipalId};
use max_core::message::{self, ConversationKind, Draft};
use max_db::platform;
use max_proto::Opaque;
use max_proto::chat::{About, Known, People, Person, Refused, Roster, Sending, Sent};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tracing::warn;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::Caller;
use crate::conversation::Follow;
use crate::conversation::{Act, Notice, Post, Request, Signal};
use crate::service::{self, acts};
use crate::vm::events;

/// `io.maxx.Chat`, for whichever conversation calls.
pub(super) struct Chat {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
}

impl Chat {
    /// The caller's conversation: its place, and the database.
    async fn follow<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Result<Follow, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.caller.of(peer).await.ok_or(Refused::NoConversation)?;
        let follow = events::follow(&self.signals, conversation).await;
        follow.ok_or(Refused::Unavailable)
    }

    /// Hands `act` to the caller's conversation's actor, which posts it:
    /// like the agent inside `max`, the caller doesn't wait for the row.
    async fn post<Sock>(&self, peer: &mut PeerInfo<'_, Sock>, act: Act) -> Result<(), Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.caller.of(peer).await.ok_or(Refused::NoConversation)?;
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

impl Chat {
    /// Has the caller's conversation's actor do the act `name` with `args`,
    /// as a call of the unit `unit`'s, and answers with what it came to.
    async fn act<Sock, T: DeserializeOwned>(
        &self,
        peer: &mut PeerInfo<'_, Sock>,
        name: &str,
        args: Value,
        unit: Option<String>,
    ) -> Result<T, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        let conversation = self.caller.of(peer).await.ok_or(Refused::NoConversation)?;
        let (reply, answer) = oneshot::channel();
        let signal = Signal::Call {
            conversation,
            tool: name.to_owned(),
            args,
            unit: unit.as_deref().and_then(named),
            reply,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        let done = answer.await.map_err(|_| Refused::Unavailable)?;
        let value = done.map_err(|failure| Refused::Failed {
            code: failure.code.to_owned(),
            message: failure.message,
        })?;
        serde_json::from_value(value).map_err(|error| {
            warn!(%conversation, name, %error, "an act's answer isn't what its call gives");
            Refused::Unavailable
        })
    }
}

/// The most characters kept of a unit's name.
const UNIT_CHARS: usize = 60;

/// A unit's name as a row records it: on one line, [`UNIT_CHARS`] of it at
/// most; none if nothing is left. It says who a row is shown as from, and
/// gives nobody anything.
fn named(unit: &str) -> Option<String> {
    let name = unit.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut kept: String = name.chars().take(UNIT_CHARS).collect();
    if kept.len() < name.len() {
        kept.push('…');
    }
    (!kept.is_empty()).then_some(kept)
}

/// Says that what a program asked about the chat's people couldn't be
/// read.
fn unread(follow: &Follow, error: &sqlx::Error) -> Refused {
    let conversation = follow.place.conversation;
    warn!(%conversation, %error, "couldn't read the chat's people");
    Refused::Unavailable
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
        let conversation = self
            .caller
            .of(&mut peer)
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
            principal: about.place.me.principal.get(),
            name: about.place.my_name.clone(),
            offset_secs: about.offset.local_minus_utc(),
            enterable: about.enterable,
            enterers: about.enterers,
            stopped: about.stopped,
            read: about.read.map_or(0, MessageId::get),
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

    /// Wakes Max with `text`, as a program's wake does.
    async fn wake(
        &self,
        text: String,
        source: String,
        rows: Vec<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let conversation = self
            .caller
            .of(&mut peer)
            .await
            .ok_or(Refused::NoConversation)?;
        // The host's own sources say what only the host knows.
        let hosts = [message::DIRECT, message::VM].contains(&source.as_str());
        if source.is_empty() || source.chars().count() > 64 || hosts {
            return Err(Refused::Unavailable);
        }
        let (reply, answer) = oneshot::channel();
        let request = Request::Wake {
            text,
            source,
            rows: rows.into_iter().map(MessageId::new).collect(),
            reply,
        };
        let signal = Signal::Request {
            conversation,
            request,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        match answer.await {
            Ok(Ok(_)) => Ok(()),
            _ => Err(Refused::Unavailable),
        }
    }

    /// Sends `message` to the caller's chat as Max's account.
    async fn send(
        &self,
        message: Sending,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Sent, Refused> {
        let unit = message.unit.clone();
        let args = serde_json::to_value(message).map_err(|_| Refused::Unavailable)?;
        self.act(&mut peer, acts::SEND, args, unit).await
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
        self.act(&mut peer, acts::EDIT, args, unit).await
    }

    /// Recalls the message `target` of the caller's chat.
    async fn recall(
        &self,
        target: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let args = json!({ "target": target });
        self.act(&mut peer, acts::RECALL, args, None).await
    }

    /// Whose the identities `identities` are.
    async fn principals(
        &self,
        identities: Vec<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<People, Refused> {
        let follow = self.follow(&mut peer).await?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let identities: Vec<IdentityId> = identities.into_iter().map(IdentityId::new).collect();
            platform::principals(&mut conn, &identities).await
        };
        let people = read.await.map_err(|error| unread(&follow, &error))?;
        let person = |(identity, principal): (IdentityId, PrincipalId)| Person {
            identity: identity.get(),
            principal: principal.get(),
        };
        Ok(People {
            people: people.into_iter().map(person).collect(),
        })
    }

    /// The people `principals` as the caller's chat knows them.
    async fn roster(
        &self,
        principals: Vec<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Roster, Refused> {
        let follow = self.follow(&mut peer).await?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let people: Vec<PrincipalId> = principals.into_iter().map(PrincipalId::new).collect();
            platform::roster(&mut conn, follow.place.endpoint, &people).await
        };
        let read_known = read.await.map_err(|error| unread(&follow, &error))?;
        let known = |known: platform::Known| Known {
            principal: known.principal.get(),
            name: known.name,
            role: known.role.map(|role| role.as_str().to_owned()),
        };
        Ok(Roster {
            known: read_known.into_iter().map(known).collect(),
        })
    }
}
