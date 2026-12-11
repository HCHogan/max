//! What the bus's calls do in a chat as Max's account: `io.maxx.Chat`'s
//! `Send`, `Say`, `Tell`, `Edit`, `Recall` and `React`, and
//! `io.maxx.Members`' `Mute`.
//!
//! A call comes to the conversation's actor as a tool's does and is run
//! with the same context, under the same refusals and the same limit of
//! time. An act takes what it is given as it is: a draft that is already
//! cut into one message, a file by the hash of bytes the host has. What
//! the platform and the records don't allow is refused here; how a text
//! becomes drafts is the caller's own business.

use std::collections::HashSet;

use max_core::ids::MessageId;
use max_core::limits::{PICTURE_BYTES, SENT_VOICE_BYTES};
use max_core::message::{Draft, DraftNode, Platform, Sha256};
use max_core::render::Via;
use max_db::media::{self, Blob};
use max_proto::chat::{Sending, Sent};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::send_components::{self, MAX_FILES};
use super::{
    Context, Failure, arguments, edit_message, internal, mute_member, recall_message, send_file,
};
use crate::conversation::{Poster, Refused, SayOptions};

/// `io.maxx.Chat.Send`.
pub(crate) const SEND: &str = "chat.send";
/// `io.maxx.Chat.Say`.
pub(crate) const SAY: &str = "chat.say";
/// `io.maxx.Chat.Tell`.
pub(crate) const TELL: &str = "chat.tell";
/// `io.maxx.Chat.Edit`.
pub(crate) const EDIT: &str = "chat.edit";
/// `io.maxx.Chat.Recall`.
pub(crate) const RECALL: &str = "chat.recall";
/// `io.maxx.Chat.React`.
pub(crate) const REACT: &str = "chat.react";

/// What `Say` takes.
#[derive(Deserialize)]
struct Say {
    draft: Draft,
    seen: Option<i64>,
}

/// What `Tell` takes.
#[derive(Deserialize)]
struct Tell {
    draft: Draft,
}

/// What `Edit` takes, besides the caller's unit.
#[derive(Deserialize)]
struct Edit {
    target: i64,
    draft: Option<Draft>,
    components: Option<Vec<Value>>,
}

/// `io.maxx.Members.Mute`.
pub(crate) const MUTE: &str = "members.mute";

/// What `Mute` takes.
#[derive(Deserialize)]
struct Mute {
    member: i64,
    seconds: i64,
}

/// What `Recall` takes.
#[derive(Deserialize)]
struct Recall {
    target: i64,
}

/// What `React` takes, besides the caller's unit.
#[derive(Deserialize)]
struct React {
    target: i64,
    emoji: String,
    via: Option<String>,
    seen: Option<i64>,
}

/// Does the act `name` with `args`; `None` if no act is named so.
pub(super) async fn run(
    name: &str,
    context: &Context,
    args: Value,
) -> Option<Result<Value, Failure>> {
    fn given<T: DeserializeOwned>(name: &str, args: Value) -> Result<T, Failure> {
        arguments(name, args)
    }
    let done = match name {
        SEND => match given(name, args) {
            Ok(sending) => send(context, sending)
                .await
                .and_then(|sent| serde_json::to_value(sent).map_err(|_| internal())),
            Err(wrong) => Err(wrong),
        },
        SAY => match given(name, args) {
            Ok(said) => say(context, said)
                .await
                .and_then(|sent| serde_json::to_value(sent).map_err(|_| internal())),
            Err(wrong) => Err(wrong),
        },
        TELL => match given(name, args) {
            Ok(told) => tell(context, told)
                .await
                .and_then(|sent| serde_json::to_value(sent).map_err(|_| internal())),
            Err(wrong) => Err(wrong),
        },
        EDIT => match given(name, args) {
            Ok(Edit {
                target,
                draft,
                components,
            }) => edit_message::change(context, target, draft, components)
                .await
                .map(|()| Value::Null),
            Err(wrong) => Err(wrong),
        },
        RECALL => match given(name, args) {
            Ok(Recall { target }) => recall_message::recall(context, target)
                .await
                .map(|()| Value::Null),
            Err(wrong) => Err(wrong),
        },
        REACT => match given(name, args) {
            Ok(reaction) => react(context, reaction)
                .await
                .and_then(|sent| serde_json::to_value(sent).map_err(|_| internal())),
            Err(wrong) => Err(wrong),
        },
        MUTE => match given(name, args) {
            Ok(Mute { member, seconds }) if seconds >= 0 => {
                let until = mute_member::muted(context, member, seconds).await;
                until.map(|until| {
                    let until_secs = until.map(|until| until.timestamp());
                    serde_json::json!({ "until_secs": until_secs })
                })
            }
            Ok(_) => Err(Failure::new("bad_arguments", "seconds is 0 or more")),
            Err(wrong) => Err(wrong),
        },
        _ => return None,
    };
    Some(done)
}

/// The tool `via` names, of those that send.
fn sender(via: &str) -> Result<Via, Failure> {
    let via = Via::named(via).filter(|via| *via != Via::EditMessage);
    via.ok_or_else(|| Failure::new("bad_arguments", "via names no tool that sends"))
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
async fn react(context: &Context, reaction: React) -> Result<Sent, Failure> {
    let emoji = reaction.emoji.trim();
    if emoji.is_empty() {
        return Err(Failure::new("bad_arguments", "emoji is empty"));
    }
    let seen = reaction.seen.map(MessageId::new);
    let poster = poster(context)?.clone().fenced(seen);
    let via = reaction.via.as_deref().map(sender).transpose()?;
    let target = MessageId::new(reaction.target);
    let reacted = poster.react(target, emoji.to_owned(), via).await;
    let id = reacted.map_err(not_sent)?;
    Ok(Sent { id: id.get() })
}

/// Sends a program's message to the chat, and answers with its row.
async fn send(context: &Context, sending: Sending) -> Result<Sent, Failure> {
    let wrong = |message: &str| Failure::new("bad_arguments", message);
    let poster = poster(context)?;
    let via = sender(&sending.via)?;
    let level = sending.level.as_deref().map(str::parse).transpose();
    let level = level.map_err(|_| wrong("level is info, ok, warn or error"))?;
    let title = sending
        .title
        .map(|title| title.replace(['\n', '\r'], " ").trim().to_owned())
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
    let options = SayOptions {
        quiet: sending.quiet,
        level,
        title,
        components,
    };
    let sending = poster.say(draft, via, options, sending.queued);
    let id = sending.map_err(not_sent)?.sent().await.map_err(not_sent)?;
    Ok(Sent { id: id.get() })
}

/// Sends Max's own words to the chat, a row of his as a model said it,
/// and answers with the row.
async fn say(context: &Context, said: Say) -> Result<Sent, Failure> {
    let poster = poster(context)?.clone();
    let poster = poster.fenced(said.seen.map(MessageId::new));
    let draft = checked(context, said.draft).await?;
    let id = poster.speak(draft).await.map_err(not_sent)?;
    Ok(Sent { id: id.get() })
}

/// Sends the system's line to the chat, and answers with its row. It has
/// no fence: a command is answered whatever came after it.
async fn tell(context: &Context, told: Tell) -> Result<Sent, Failure> {
    let draft = checked(context, told.draft).await?;
    let id = poster(context)?.answer(draft).await.map_err(not_sent)?;
    Ok(Sent { id: id.get() })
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
    let mut conn = context.services.db.read().await?;
    let mut sent = Vec::with_capacity(nodes.len());
    for node in nodes {
        let node = match node {
            DraftNode::Made {
                sha256, spoiler, ..
            } => {
                let blob = blob(&mut conn, &sha256).await?;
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
                size: blob(&mut conn, &sha256).await?.size,
                sha256,
                spoiler,
            },
            DraftNode::Voice { sha256, .. } => {
                let blob = blob(&mut conn, &sha256).await?;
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

/// The bytes the host has by the hash `sha256`.
async fn blob(conn: &mut max_db::Conn, sha256: &Sha256) -> Result<Blob, Failure> {
    let blob = media::blob(conn, sha256).await?;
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
