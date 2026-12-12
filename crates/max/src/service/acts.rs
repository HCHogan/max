//! What the bus's calls do in a chat as Max's account: `io.maxx.Chat`'s
//! `Send`, `Say`, `Tell`, `Edit`, `Recall` and `React`, and
//! `io.maxx.Members`' `Mute`.
//!
//! A call comes to the conversation's actor with what its Varlink call
//! gave, and is run beside it with the conversation's context and limit of
//! time. An act takes what it is given as it is: a draft that is already
//! cut into one message, a file by the hash of bytes the host has. What
//! the platform and the records don't allow is refused here; how a text
//! becomes drafts is the caller's own business.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use max_core::ids::{ConversationId, MessageId};
use max_core::limits::{PICTURE_BYTES, SENT_VOICE_BYTES};
use max_core::message::{Draft, DraftNode, Platform, Sha256};
use max_core::render;
use max_db::media::{self, Blob};
use max_proto::chat::Sending;
use serde_json::Value;

use super::send_components::{self, MAX_FILES};
use super::{Context, Failure, edit_message, mute_member, recall_message, send_file};
use crate::conversation::{Poster, Refused, SendOptions};

/// An act the bus asks a conversation for, with what its call gave.
#[derive(Debug)]
pub enum Call {
    /// `io.maxx.Chat.Send`.
    Send(Sending),
    /// `io.maxx.Chat.Say`.
    Say { draft: Draft, seen: Option<i64> },
    /// `io.maxx.Chat.Tell`.
    Tell { draft: Draft },
    /// `io.maxx.Chat.Edit`.
    Edit {
        target: i64,
        draft: Option<Draft>,
        components: Option<Vec<Value>>,
        via: String,
    },
    /// `io.maxx.Chat.Recall`.
    Recall { target: i64 },
    /// `io.maxx.Chat.React`.
    React {
        target: i64,
        emoji: String,
        seen: Option<i64>,
    },
    /// `io.maxx.Chat.SendReaction`.
    SendReaction {
        target: i64,
        emoji: String,
        via: String,
    },
    /// `io.maxx.Members.Mute`.
    Mute { member: i64, seconds: i64 },
}

impl Call {
    /// The act's name, for the log.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Send(_) => "chat.send",
            Self::Say { .. } => "chat.say",
            Self::Tell { .. } => "chat.tell",
            Self::Edit { .. } => "chat.edit",
            Self::Recall { .. } => "chat.recall",
            Self::React { .. } => "chat.react",
            Self::SendReaction { .. } => "chat.send_reaction",
            Self::Mute { .. } => "members.mute",
        }
    }
}

/// What an act came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// The row it made.
    Sent(MessageId),
    /// It changed what was there, and made nothing to name.
    Changed,
    /// When the mute it set ends; none when it lifted one.
    Muted(Option<DateTime<Utc>>),
}

/// Does the act `call`.
pub(super) async fn run(context: &Context, call: Call) -> Result<Done, Failure> {
    match call {
        Call::Send(sending) => send(context, sending).await.map(Done::Sent),
        Call::Say { draft, seen } => say(context, draft, seen).await.map(Done::Sent),
        Call::Tell { draft } => tell(context, draft).await.map(Done::Sent),
        Call::Edit {
            target,
            draft,
            components,
            via,
        } => {
            let via = sender(&via)?;
            let changed = edit_message::change(context, target, (draft, components), via);
            changed.await.map(|()| Done::Changed)
        }
        Call::Recall { target } => {
            let recalled = recall_message::recall(context, target);
            recalled.await.map(|()| Done::Changed)
        }
        Call::React {
            target,
            emoji,
            seen,
        } => {
            let reacted = react(context, target, &emoji, None, seen);
            reacted.await.map(Done::Sent)
        }
        Call::SendReaction { target, emoji, via } => {
            let reacted = react(context, target, &emoji, Some(&via), None);
            reacted.await.map(Done::Sent)
        }
        Call::Mute { member, seconds } if seconds >= 0 => {
            let muted = mute_member::muted(context, member, seconds);
            muted.await.map(Done::Muted)
        }
        Call::Mute { .. } => Err(Failure::new("bad_arguments", "seconds is 0 or more")),
    }
}

/// The tool's name `via` as a row records it. Which tools there are is the
/// caller's to know: the host keeps the name and reads nothing from it.
fn sender(via: &str) -> Result<String, Failure> {
    if render::tool(via) {
        return Ok(via.to_owned());
    }
    let message = "via is a tool's name: lowercase letters, digits and _, 32 at most";
    Err(Failure::new("bad_arguments", message))
}

/// The conversation's poster, for a call that came from its VM.
fn poster(context: &Context) -> Result<&Poster, Failure> {
    let none = || Failure::new("unavailable", "nothing can be sent from here");
    context.poster.as_ref().ok_or_else(none)
}

/// A draft as it is sent: it has no reaction, which is `React`'s, and a
/// picture, a file or a voice message of it is of bytes the host has.
async fn checked(context: &Context, draft: Draft) -> Result<Draft, Failure> {
    let Draft { reply_to, nodes } = draft;
    if nodes
        .iter()
        .any(|node| matches!(node, DraftNode::React { .. }))
    {
        let message = "a reaction is no part of a message: React sends it";
        return Err(Failure::new("bad_arguments", message));
    }
    let nodes = stored(context, nodes).await?;
    Ok(Draft { reply_to, nodes })
}

/// Why the conversation didn't do what a call asked, for a program.
fn not_sent(error: Refused) -> Failure {
    let code = match error {
        Refused::Killed => "killed",
        Refused::NothingToSay => "nothing_to_say",
        _ => "not_sent",
    };
    Failure::new(code, format!("not sent: {error}"))
}

/// Reacts to a message of the chat, and answers with the reaction's row.
async fn react(
    context: &Context,
    target: i64,
    emoji: &str,
    via: Option<&str>,
    seen: Option<i64>,
) -> Result<MessageId, Failure> {
    let emoji = emoji.trim();
    if emoji.is_empty() {
        return Err(Failure::new("bad_arguments", "emoji is empty"));
    }
    let poster = poster(context)?.clone().fenced(seen.map(MessageId::new));
    let via = via.map(sender).transpose()?;
    if let Some(adapter) = context.services.platforms.get(&context.place.platform) {
        let reactable = adapter.reactable();
        reactable.map_err(|why| Failure::new("unsupported", why))?;
    }
    let reacted = poster.react(MessageId::new(target), emoji.to_owned(), via);
    reacted.await.map_err(not_sent)
}

/// Sends a program's message to the chat, and answers with its row.
async fn send(context: &Context, sending: Sending) -> Result<MessageId, Failure> {
    let wrong = |message: &str| Failure::new("bad_arguments", message);
    let poster = poster(context)?;
    let via = sender(&sending.via)?;
    let level = sending.level.as_deref().map(str::parse).transpose();
    let level = level.map_err(|_| wrong("level is info, ok, warn or error"))?;
    let title = sending
        .title
        .map(|title| title.replace(render::BREAKS, " ").trim().to_owned())
        .filter(|title| !title.is_empty());
    let Draft { reply_to, nodes } = checked(context, sending.draft.0).await?;
    let (draft, components) = match sending.components {
        Some(components) => {
            if context.place.platform != Platform::Discord {
                let message = "components are only sent on Discord";
                return Err(Failure::new("unsupported", message));
            }
            let mut components: Vec<Value> = components.into_iter().map(|one| one.0).collect();
            send_components::validate(&components)?;
            attached(&nodes)?;
            let mut said = send_components::summary(context, &mut components).await?;
            said.extend(nodes);
            (send_components::drafted(reply_to, said), Some(components))
        }
        None => (Draft { reply_to, nodes }, None),
    };
    let options = SendOptions {
        quiet: sending.quiet,
        level,
        title,
        components,
    };
    let sending = poster.send(draft, via, options, sending.queued);
    sending.map_err(not_sent)?.sent().await.map_err(not_sent)
}

/// Sends Max's own words to the chat, a row of his as a model said it,
/// and answers with the row.
async fn say(context: &Context, draft: Draft, seen: Option<i64>) -> Result<MessageId, Failure> {
    let poster = poster(context)?.clone();
    let poster = poster.fenced(seen.map(MessageId::new));
    let draft = checked(context, draft).await?;
    poster.say(draft).await.map_err(not_sent)
}

/// Sends the system's line to the chat, and answers with its row. It has
/// no fence: a command is answered whatever came after it.
async fn tell(context: &Context, draft: Draft) -> Result<MessageId, Failure> {
    let draft = checked(context, draft).await?;
    poster(context)?.tell(draft).await.map_err(not_sent)
}

/// The nodes as they are sent: a picture, a file or a voice message is of
/// bytes the host has, of the kind and size the host knows them to be.
async fn stored(context: &Context, nodes: Vec<DraftNode>) -> Result<Vec<DraftNode>, Failure> {
    let names = |node: &DraftNode| {
        matches!(
            node,
            DraftNode::Made { .. } | DraftNode::File { .. } | DraftNode::Voice { .. }
        )
    };
    if !nodes.iter().any(names) {
        return Ok(nodes);
    }
    let conversation = context.place.conversation;
    let mut conn = context.services.db.read().await?;
    let mut sent = Vec::with_capacity(nodes.len());
    for node in nodes {
        let node = match node {
            DraftNode::Made {
                sha256, spoiler, ..
            } => {
                let blob = blob(&mut conn, conversation, &sha256).await?;
                if blob.size > PICTURE_BYTES {
                    return Err(too_big("a picture", PICTURE_BYTES));
                }
                // A picture was decoded when it was uploaded.
                let (Some(mime), Some(_)) = (blob.mime, blob.width) else {
                    let message = "a picture is a PNG, JPEG, GIF or WebP that decodes";
                    return Err(Failure::new("not_a_picture", message));
                };
                DraftNode::Made {
                    sha256,
                    mime,
                    size: blob.size,
                    spoiler,
                }
            }
            DraftNode::File {
                sha256,
                name,
                spoiler,
                ..
            } => DraftNode::File {
                name: send_file::named(&name)?,
                size: blob(&mut conn, conversation, &sha256).await?.size,
                sha256,
                spoiler,
            },
            DraftNode::Voice { sha256, .. } => {
                let blob = blob(&mut conn, conversation, &sha256).await?;
                if blob.size > SENT_VOICE_BYTES {
                    return Err(too_big("a voice message", SENT_VOICE_BYTES));
                }
                DraftNode::Voice {
                    sha256,
                    size: blob.size,
                }
            }
            other => other,
        };
        sent.push(node);
    }
    Ok(sent)
}

/// The bytes the host has by the hash `sha256`, if they are the
/// conversation's to send: what one of its programs uploaded, or a file of
/// its own rows.
async fn blob(
    conn: &mut max_db::Conn,
    conversation: ConversationId,
    sha256: &Sha256,
) -> Result<Blob, Failure> {
    let ours = media::has(conn, conversation, sha256).await?;
    let blob = match ours {
        true => media::blob(conn, sha256).await?,
        false => None,
    };
    blob.ok_or_else(|| {
        let message = format!("the host has no bytes by the hash {sha256}: POST /media first");
        Failure::new("not_uploaded", message)
    })
}

fn too_big(what: &str, most: u64) -> Failure {
    Failure::new("too_big", format!("{what} is at most {} MiB", most >> 20))
}

/// Checks what a draft brings beside components: files alone, no more than
/// the components may name, each by a name of its own that
/// `attachment://<name>` finds.
fn attached(nodes: &[DraftNode]) -> Result<(), Failure> {
    if nodes.len() > MAX_FILES as usize {
        let message = format!("at most {MAX_FILES} files can be attached");
        return Err(Failure::new("too_many_files", message));
    }
    let mut seen = HashSet::with_capacity(nodes.len());
    for node in nodes {
        let DraftNode::File { name, .. } = node else {
            let message =
                "with components a draft brings only files: the rest is in the components";
            return Err(Failure::new("bad_arguments", message));
        };
        // Discord rewrites a name of other characters, and a component's
        // `attachment://<name>` then finds nothing.
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        if !name.chars().all(plain) {
            let message = format!(
                "the file name {name} must be ASCII letters, digits, '.', '_' and '-' for attachment:// to find it"
            );
            return Err(Failure::new("bad_name", message));
        }
        if !seen.insert(name.as_str()) {
            let message = format!("duplicate file name {name}: attachment:// names must be unique");
            return Err(Failure::new("duplicate_file", message));
        }
    }
    Ok(())
}
