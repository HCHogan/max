//! `io.maxx.Members` on the bus: who the people of the caller's chat are,
//! and the mute Max's account gives one of them.

use max_core::ids::{IdentityId, PrincipalId};
use max_db::platform;
use max_proto::members::{Got, Known, Muted, Person, Refused};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::interface;

use super::{Caller, Reads, Undone, act};
use crate::conversation::Signal;
use crate::service::acts::{Call, Done};

/// `io.maxx.Members`, for whichever conversation calls.
pub(super) struct Members {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
    pub(super) reads: Reads,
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

#[interface("io.maxx.Members")]
impl<Sock> Members
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// Whose the identities `identities` are, and the people `principals`
    /// as the caller's chat knows them.
    async fn get(
        &self,
        identities: Vec<i64>,
        principals: Vec<i64>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Got, Refused> {
        let conversation = self.caller.of(&mut peer).await;
        let conversation = conversation.ok_or(Refused::NoConversation)?;
        let read = async {
            let mut conn = self.reads.db.read().await?;
            let identities: Vec<IdentityId> = identities.into_iter().map(IdentityId::new).collect();
            let people = platform::principals_in(&mut conn, conversation, &identities).await?;
            let principals: Vec<PrincipalId> =
                principals.into_iter().map(PrincipalId::new).collect();
            let known = platform::roster(&mut conn, conversation, &principals).await?;
            Ok::<_, sqlx::Error>((people, known))
        };
        let (people, roster) = read.await.map_err(|error| {
            warn!(%conversation, %error, "couldn't read the chat's people");
            Refused::Failed {
                code: "internal".to_owned(),
                message: "the database failed; try again later".to_owned(),
            }
        })?;
        let person = |(identity, principal): (IdentityId, PrincipalId)| Person {
            identity: identity.get(),
            principal: principal.get(),
            owner: self.reads.owners.contains(&principal),
        };
        let known = |known: platform::Known| Known {
            principal: known.principal.get(),
            name: known.name,
            role: known.role.map(|role| role.as_str().to_owned()),
        };
        Ok(Got {
            people: people.into_iter().map(person).collect(),
            known: roster.into_iter().map(known).collect(),
        })
    }

    /// Mutes the person `member` in the caller's group, or lifts their
    /// mute.
    async fn mute(
        &self,
        member: i64,
        seconds: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Muted, Refused> {
        let call = Call::Mute { member, seconds };
        let acted = act(&self.signals, &self.caller, &mut peer, call, None);
        match acted.await? {
            Done::Muted(until) => Ok(Muted {
                until_secs: until.map(|until| until.timestamp()),
            }),
            Done::Sent(_) | Done::Changed => Err(Refused::Unavailable),
        }
    }
}
