//! `io.maxx.Turn` on the bus: Max's turns, for an agent in the
//! conversation's VM.
//!
//! Each call is what the agent asks the conversation's actor (`Turning`),
//! put on the wire. The stream of `Start` is the agent's hold
//! on its turn: when the stream is dropped, which zlink does when a reply
//! can't be written, the actor is told that the agent left, and marks the
//! turn as lost if it is still open. An idle stream writes nothing, so a
//! reply that says nothing is sent every [`BEAT`] to find out.

use std::future::pending;
use std::time::Duration;

use max_core::ids::{ConversationId, MessageId, TurnId};
use max_core::message::Draft;
use max_core::run::{Outcome, Record, Wake};
use max_db::{recall, tool_calls, turns};
use max_proto::Opaque;
use max_proto::ledger::TERMS;
use max_proto::turn::{
    CALLS, Called, Calls, Closed, End, Ends, Frame, Refused, Said, Sent, Started,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::time::sleep;
use tracing::warn;
use zlink::connection::PeerInfo;
use zlink::connection::socket::FetchPeerCredentials;
use zlink::{Reply, interface};

use super::Caller;
use crate::conversation::turn::{Closing, NotOpened};
use crate::conversation::{Refusal, Signal, Turning};
use crate::vm::events;

/// How often an open turn's stream says that max is there, which is when a
/// stream whose agent is gone is found out. Tests don't wait that long.
pub(super) const BEAT: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 10_000 });

/// `io.maxx.Turn`, for whichever conversation calls.
pub(super) struct Turn {
    pub(super) signals: UnboundedSender<Signal>,
    pub(super) caller: Caller,
}

/// An agent's hold on the turn it opened. When it is dropped the actor is
/// told that the agent left, which loses the turn if it is still open.
struct Held {
    signals: UnboundedSender<Signal>,
    conversation: ConversationId,
    turn: TurnId,
    /// Resolves when the actor closes the turn under the agent; `None` once
    /// that has been said, or the turn was finished.
    closed: Option<oneshot::Receiver<Closing>>,
    /// The turn's first reply, until it is sent.
    started: Option<Started>,
    /// Whether the caller asked for more than one reply.
    more: bool,
    /// Whether the last reply has been sent.
    ended: bool,
}

impl Drop for Held {
    fn drop(&mut self) {
        let turning = Turning::Left { turn: self.turn };
        let _ = self.signals.send(Signal::Turn {
            conversation: self.conversation,
            turning,
        });
    }
}

impl Held {
    /// The next reply of the turn's stream: the turn, then that max closed
    /// it if it does, and between and after those that max is there. The
    /// stream doesn't end by itself: the agent ends it, having finished the
    /// turn. A caller that didn't ask for more is answered the turn alone,
    /// and has left it by that.
    async fn next(mut self) -> Option<(Result<Reply<Frame>, Refused>, Self)> {
        if self.ended {
            return None;
        }
        let mut frame = Frame {
            started: self.started.take(),
            closed: None,
        };
        if frame.started.is_none() {
            let closed = async {
                match &mut self.closed {
                    Some(closed) => closed.await,
                    None => pending().await,
                }
            };
            let closed = tokio::select! {
                closed = closed => Some(closed),
                () = sleep(BEAT) => None,
            };
            if let Some(closed) = closed {
                self.closed = None;
                frame.closed = match closed {
                    Ok(Closing::Kill(by)) => Some(Closed {
                        killed_by: Some(by),
                    }),
                    Ok(Closing::Stopped) => Some(Closed { killed_by: None }),
                    // The turn was finished.
                    Err(_) => None,
                };
            }
        }
        self.ended = !self.more;
        let reply = Reply::new(Some(frame)).set_continues(Some(self.more));
        Some((Ok(reply), self))
    }
}

/// What a call that is refused before its stream starts is answered.
type Refusing = futures_util::stream::Iter<std::vec::IntoIter<Result<Reply<Frame>, Refused>>>;

impl Turn {
    /// The conversation whose VM the caller at `peer` is in.
    async fn calling<Sock>(&self, peer: &mut PeerInfo<'_, Sock>) -> Result<ConversationId, Refused>
    where
        Sock: zlink::connection::Socket,
        Sock::ReadHalf: FetchPeerCredentials,
    {
        self.caller.of(peer).await.ok_or(Refused::NoConversation)
    }

    /// Asks `conversation`'s actor `turning`, which answers by `reply`'s
    /// other end.
    async fn ask<T>(
        &self,
        conversation: ConversationId,
        turning: Turning,
        answer: oneshot::Receiver<T>,
    ) -> Result<T, Refused> {
        let signal = Signal::Turn {
            conversation,
            turning,
        };
        self.signals
            .send(signal)
            .map_err(|_| Refused::Unavailable)?;
        answer.await.map_err(|_| Refused::Unavailable)
    }
}

#[interface("io.maxx.Turn")]
impl<Sock> Turn
where
    Sock::ReadHalf: FetchPeerCredentials,
{
    /// Opens a turn of the caller's conversation on `wakes`.
    #[zlink(more)]
    async fn start(
        &self,
        more: bool,
        wakes: Opaque<Vec<Wake>>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> impl futures_util::Stream<Item = Result<Reply<Frame>, Refused>> + Unpin + use<Sock> {
        let started = async {
            let conversation = self.calling(&mut peer).await?;
            let (reply, answer) = oneshot::channel();
            let turning = Turning::Start {
                wakes: wakes.0,
                reply,
            };
            let started = self.ask(conversation, turning, answer).await?;
            let started = started.map_err(|refused| match refused {
                NotOpened::Rule(Refusal::Stopped) => Refused::Stopped,
                NotOpened::Rule(Refusal::Stopping) => Refused::Stopping,
                NotOpened::Open => Refused::Open,
                NotOpened::Killed => Refused::Killed,
                NotOpened::Empty => Refused::Empty,
            })?;
            Ok(Held {
                signals: self.signals.clone(),
                conversation,
                turn: started.turn,
                closed: Some(started.closed),
                started: Some(Started {
                    turn: started.turn.get(),
                    ordinal: started.ordinal,
                    from: started.from.get(),
                }),
                more,
                ended: false,
            })
        };
        let refused: fn(Refused) -> Refusing =
            |refused| futures_util::stream::iter(vec![Err(refused)]);
        match started.await {
            Ok(held) => futures_util::future::Either::Left(Box::pin(futures_util::stream::unfold(
                held,
                Held::next,
            ))),
            Err(why) => futures_util::future::Either::Right(refused(why)),
        }
    }

    /// Says `draft` in the caller's conversation's open turn `turn`.
    async fn say(
        &self,
        turn: i64,
        draft: Opaque<Draft>,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Said, Refused> {
        let conversation = self.calling(&mut peer).await?;
        let (reply, answer) = oneshot::channel();
        let turning = Turning::Say {
            turn: TurnId::new(turn),
            draft: draft.0,
            reply,
        };
        let said = self.ask(conversation, turning, answer).await?;
        let sent = said.map_err(|_| Refused::Closed)?;
        let sent = sent.map(|(id, at)| Sent {
            id: id.get(),
            at: at.timestamp_micros(),
        });
        Ok(Said { sent })
    }

    /// Where the bases of the caller's conversation's turns before `turn`
    /// ended, for those that ended after the row `after`.
    async fn ends(
        &self,
        turn: i64,
        after: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Ends, Refused> {
        let conversation = self.calling(&mut peer).await?;
        let follow = events::follow(&self.signals, conversation).await;
        let follow = follow.ok_or(Refused::Unavailable)?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            let after = (after > 0).then(|| MessageId::new(after));
            turns::tail_ends(&mut conn, conversation, after, TurnId::new(turn)).await
        };
        let ends = read.await.map_err(|error| {
            warn!(%conversation, %error, "couldn't read where the turns' bases ended");
            Refused::Unavailable
        })?;
        let end = |end: &max_db::turns::TailEnd| End {
            from: end.from.get(),
            woken: end.woken.map(MessageId::get),
        };
        Ok(Ends {
            ends: ends.iter().map(end).collect(),
        })
    }

    /// Finishes the caller's conversation's open turn `turn`.
    async fn finish(
        &self,
        turn: i64,
        record: Opaque<Record>,
        outcome: Opaque<Outcome>,
        read: i64,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<(), Refused> {
        let conversation = self.calling(&mut peer).await?;
        let (reply, answer) = oneshot::channel();
        let turning = Turning::Finish {
            turn: TurnId::new(turn),
            record: Box::new(record.0),
            outcome: outcome.0,
            read: MessageId::new(read),
            reply,
        };
        self.ask(conversation, turning, answer).await
    }

    /// The tool calls of the caller's conversation's past turns that have
    /// any of `terms`, or the latest without terms.
    async fn calls(
        &self,
        terms: Vec<String>,
        from: Option<i64>,
        until: Option<i64>,
        count: u32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Calls, Refused> {
        let conversation = self.calling(&mut peer).await?;
        let follow = events::follow(&self.signals, conversation).await;
        let follow = follow.ok_or(Refused::Unavailable)?;
        let terms: Vec<String> = terms
            .iter()
            .take(TERMS)
            .map(|term| recall::fold(term).into_iter().collect())
            .collect();
        let (from, until) = (from.map(MessageId::new), until.map(MessageId::new));
        let limit = count.min(CALLS);
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            if terms.is_empty() {
                let latest =
                    tool_calls::latest(&mut conn, conversation, from, until, limit.into()).await?;
                return Ok(latest.into_iter().map(|call| (call, Vec::new())).collect());
            }
            let query = recall::Query {
                conversation,
                terms: &terms,
                from,
                until,
                sender: None,
                limit: usize::try_from(limit).unwrap_or(usize::MAX),
            };
            tool_calls::matching(&mut conn, &query).await
        };
        let found: Vec<recall::Found<tool_calls::Call>> = read.await.map_err(unread)?;
        Ok(Calls {
            calls: found.into_iter().map(called).collect(),
        })
    }

    /// The call `n` of the caller's conversation's turn numbered `turn`.
    async fn call(
        &self,
        turn: i32,
        n: i32,
        #[zlink(peer_info)] mut peer: PeerInfo<'_, Sock>,
    ) -> Result<Calls, Refused> {
        let conversation = self.calling(&mut peer).await?;
        let follow = events::follow(&self.signals, conversation).await;
        let follow = follow.ok_or(Refused::Unavailable)?;
        let read = async {
            let mut conn = follow.shared.services.db.read().await?;
            tool_calls::call(&mut conn, conversation, turn, n).await
        };
        let call = read.await.map_err(unread)?;
        Ok(Calls {
            calls: call
                .into_iter()
                .map(|call| called((call, Vec::new())))
                .collect(),
        })
    }
}

/// A tool call as the bus sends it.
fn called((call, has): recall::Found<tool_calls::Call>) -> Called {
    Called {
        turn: call.turn,
        n: call.n,
        name: call.name,
        arguments: call.arguments,
        output: call.output,
        started_secs: call.started.timestamp(),
        has: has
            .into_iter()
            .filter_map(|n| u32::try_from(n).ok())
            .collect(),
    }
}

/// Says that the turns' tool calls couldn't be read.
fn unread(error: sqlx::Error) -> Refused {
    warn!(%error, "couldn't read the tool calls a program asked for");
    Refused::Unavailable
}
