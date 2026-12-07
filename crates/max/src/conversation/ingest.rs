//! Committing rows to the timeline: what someone sent, and what Max says.
//! One transaction each, resolving accounts, quotes and mentions on the
//! way in; the actor moves its head only once a row is committed.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Utc};
use max_core::ids::{IdentityId, MessageId, PrincipalId, TurnId};
use max_core::message::{
    Content, Draft, DraftNode, MediaKind, MediaMeta, MediaRef, MentionTarget, Message, Node, Sender,
};
use max_core::render::{self, Mark, Render, Via};
use max_db::ledger::{self, NewMessage};
use max_db::media::{self, Stored};
use max_db::platform::{self, Account, ConversationKind};
use sqlx::{Connection, PgConnection};
use tracing::warn;

use super::Place;
use crate::command::{self, Command};
use crate::inbound::{InEvent, InNode, Inbound, Person, Quote};

/// Why a row is addressed to Max.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direct {
    /// It @-mentions Max.
    MentionsMe,
    /// It replies to something Max said.
    RepliesToMe,
    /// Anything in a private chat.
    Private,
}

impl Direct {
    /// How its line is marked for the model.
    #[must_use]
    pub fn mark(self) -> Mark {
        match self {
            Self::MentionsMe => Mark::MentionsYou,
            Self::RepliesToMe => Mark::RepliesToYou,
            Self::Private => Mark::None,
        }
    }
}

/// A row someone sent, as committed, with what the actor routes on.
#[derive(Clone, Debug, PartialEq)]
pub struct Committed {
    pub message: Arc<Message>,
    /// Whose account sent it, and the person behind it.
    pub sender: Account,
    pub command: Option<Command>,
    /// Why it is addressed to Max, if it is.
    pub direct: Option<Direct>,
}

/// How many of the conversation's latest rows a quote is looked for in by
/// what the platform showed of it. On 2026-11-08, 99% of the quotes QQ
/// gave a known id went back fewer than 540 rows.
const QUOTE_SEARCH: i64 = 1000;

/// Commits a message someone sent: its sender's account, its nodes with
/// mentions and its quote resolved, and its row.
///
/// # Errors
///
/// If a query fails.
pub async fn inbound(
    conn: &mut PgConnection,
    place: &Place,
    inbound: Inbound,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Committed> {
    // Before its nodes go into the row.
    let text = inbound.plain_text();
    let mentions_me = inbound.mentions_me();
    let command = command::in_text(inbound.chat.kind, mentions_me, &text);
    let mut tx = conn.begin().await?;
    let person = inbound.sender;
    let sender = platform::account(
        &mut tx,
        place.platform,
        &person.native_user_id,
        &person.name,
    )
    .await?;
    let mut people = BTreeMap::from([
        (sender.identity, sender.principal),
        (place.me.identity, place.me.principal),
    ]);
    let nodes = resolved(&mut tx, place, inbound.nodes, &mut people).await?;
    let reply_to = match &inbound.quote {
        Some(quote) => quoted(&mut tx, place, quote).await?,
        None => None,
    };
    let replies_to_me = match reply_to {
        Some(id) => ledger::row(&mut tx, place.conversation, id)
            .await?
            .is_some_and(|row| row.message.sender.identity == place.me.identity),
        None => false,
    };
    let direct = if place.kind == ConversationKind::Direct {
        Some(Direct::Private)
    } else if mentions_me {
        Some(Direct::MentionsMe)
    } else if replies_to_me {
        Some(Direct::RepliesToMe)
    } else {
        None
    };
    let content = Content::Message { reply_to, nodes };
    let sender_snapshot = Sender {
        identity: sender.identity,
        name: person.name,
        role: person.role,
    };
    let rendered = Render {
        people: &people,
        offset,
    }
    .content(&content);
    let id = ledger::insert(
        &mut tx,
        &NewMessage {
            conversation: place.conversation,
            endpoint: place.endpoint,
            sender: &sender_snapshot,
            native_id: Some(&inbound.native_id),
            quote_id: inbound.quote_id.as_deref(),
            sent_at: inbound.at,
            received_at: now,
            command: command.is_some(),
            content: &content,
            raw: &inbound.raw,
            text: &rendered,
            turn: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Committed {
        message: Arc::new(Message {
            id,
            conversation: place.conversation,
            sender: sender_snapshot,
            at: inbound.at,
            content,
            turn: None,
            // Only rows of Max's account say who said them; the payload
            // stays in the ledger, as a read gives it.
            raw: serde_json::Value::Null,
        }),
        sender,
        command,
        direct,
    })
}

/// Commits what someone did to an earlier row, `event`: a reaction or its
/// taking back, an edit, a retraction, or the use of a control on it. None if the row isn't one of
/// this timeline's, as for a message from before Max was there, or the
/// timeline has the event already.
///
/// # Errors
///
/// If a query fails.
pub async fn event(
    conn: &mut PgConnection,
    place: &Place,
    inbound: Inbound,
    event: InEvent,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Arc<Message>>> {
    let (InEvent::React { target, .. }
    | InEvent::Edit { target }
    | InEvent::Unsend { target }
    | InEvent::Use { target, .. }) = &event;
    let Some(target) = ledger::by_native_id(conn, place.endpoint, target).await? else {
        return Ok(None);
    };
    // An edit has an id of its own, by which the platform may say it twice,
    // as a resumed session replays it. A reaction has none, and one taken
    // back and given again is two rows.
    let native_id = matches!(event, InEvent::Edit { .. }).then_some(inbound.native_id.as_str());
    if let Some(id) = native_id
        && ledger::by_native_id(conn, place.endpoint, id)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let mut tx = conn.begin().await?;
    let mut people = BTreeMap::from([(place.me.identity, place.me.principal)]);
    let (sender, content) = match event {
        InEvent::Unsend { .. } => {
            // The platform doesn't say who deleted it: it is shown as its
            // author's. A row is taken back once: what Max took back
            // itself has its row already, and one of Max's that someone
            // else deleted gets its row here.
            let Some(row) = ledger::row(&mut tx, place.conversation, target).await? else {
                return Ok(None);
            };
            let sender = row.message.sender;
            if ledger::unsent(&mut tx, target).await? {
                return Ok(None);
            }
            // One of the messages a long row of Max's went out as isn't
            // the row: the rest of it is still in the chat.
            if sender.identity == place.me.identity
                && !ledger::delivery_parts(&mut tx, target, place.endpoint)
                    .await?
                    .is_empty()
            {
                return Ok(None);
            }
            (sender, Content::Unsend { target })
        }
        InEvent::React { removed, .. } => {
            let sender = someone(&mut tx, place, inbound.sender, &mut people).await?;
            let nodes = resolved(&mut tx, place, inbound.nodes, &mut people).await?;
            let content = Content::React {
                target,
                nodes,
                removed,
            };
            (sender, content)
        }
        InEvent::Edit { .. } => {
            let sender = someone(&mut tx, place, inbound.sender, &mut people).await?;
            let nodes = resolved(&mut tx, place, inbound.nodes, &mut people).await?;
            (sender, Content::Edit { target, nodes })
        }
        InEvent::Use {
            control, values, ..
        } => {
            let sender = someone(&mut tx, place, inbound.sender, &mut people).await?;
            let content = Content::Use {
                target,
                control,
                values,
            };
            (sender, content)
        }
    };
    let rendered = Render {
        people: &people,
        offset,
    }
    .content(&content);
    let id = ledger::insert(
        &mut tx,
        &NewMessage {
            conversation: place.conversation,
            endpoint: place.endpoint,
            sender: &sender,
            native_id,
            quote_id: None,
            sent_at: inbound.at,
            received_at: now,
            command: false,
            content: &content,
            raw: &inbound.raw,
            text: &rendered,
            turn: None,
        },
    )
    .await?;
    tx.commit().await?;
    Ok(Some(Arc::new(Message {
        id,
        conversation: place.conversation,
        sender,
        at: inbound.at,
        content,
        turn: None,
        raw: serde_json::Value::Null,
    })))
}

/// The account of whoever did something to an earlier row, and their
/// name and role as of then. A platform that doesn't say who took a
/// reaction back gives no name: the one they last spoke here with.
async fn someone(
    conn: &mut PgConnection,
    place: &Place,
    mut person: Person,
    people: &mut BTreeMap<IdentityId, PrincipalId>,
) -> sqlx::Result<Sender> {
    let account =
        platform::account(conn, place.platform, &person.native_user_id, &person.name).await?;
    people.insert(account.identity, account.principal);
    if person.name.is_empty() {
        let known = platform::roster(conn, place.endpoint, &[account.principal]).await?;
        if let Some(known) = known.into_iter().next() {
            person.name = known.name;
            person.role = known.role;
        }
    }
    Ok(Sender {
        identity: account.identity,
        name: person.name,
        role: person.role,
    })
}

/// Inbound nodes with their mentions tied to accounts, which go into
/// `people`.
async fn resolved(
    conn: &mut PgConnection,
    place: &Place,
    nodes: Vec<InNode>,
    people: &mut BTreeMap<IdentityId, PrincipalId>,
) -> sqlx::Result<Vec<Node>> {
    let mut resolved = Vec::with_capacity(nodes.len());
    for node in nodes {
        resolved.push(match node {
            InNode::Node(node) => node,
            InNode::Mention { user, display } => {
                let account = platform::account(conn, place.platform, &user, &display).await?;
                people.insert(account.identity, account.principal);
                mention(account.identity, display)
            }
            InNode::MentionMe { display } => mention(place.me.identity, display),
        });
    }
    Ok(resolved)
}

fn mention(identity: IdentityId, display: String) -> Node {
    Node::Mention {
        target: MentionTarget::Identity(identity),
        display,
    }
}

/// The row a quote points at: by its quote id, or by its platform id
/// where the platform quotes by that, as Discord does; or else by what the
/// platform showed of it among the conversation's latest rows, the newest
/// first: by a file's name, then by its text. QQ quotes about half of
/// everyone's messages by an id other than the one it gave with them
/// (2026-11-08), and Max's by one other than the send gave back.
async fn quoted(
    conn: &mut PgConnection,
    place: &Place,
    quote: &Quote,
) -> sqlx::Result<Option<MessageId>> {
    if let Some(id) = &quote.quote_id {
        if let Some(found) = ledger::by_quote_id(conn, place.endpoint, id).await? {
            return Ok(Some(found));
        }
        if let Some(found) = ledger::by_native_id(conn, place.endpoint, id).await? {
            return Ok(Some(found));
        }
    }
    for name in &quote.files {
        let found = ledger::by_file_name(conn, place.conversation, name, QUOTE_SEARCH).await?;
        if found.is_some() {
            return Ok(found);
        }
    }
    let Some(text) = &quote.text else {
        return Ok(None);
    };
    let probe: String = words(text).chars().take(16).collect();
    if probe.is_empty() {
        return Ok(None);
    }
    let latest = ledger::latest_texts(conn, place.conversation, QUOTE_SEARCH).await?;
    Ok(latest
        .into_iter()
        .find(|(_, text)| words(text).contains(&probe))
        .map(|(id, _)| id))
}

/// Text without what is in brackets, whitespace, or the `⏎` our rendering
/// writes for a line break: what a platform's rendering of a message and
/// ours have in common.
fn words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0u32;
    for c in text.chars() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            c if depth == 0 && !c.is_whitespace() && c != '⏎' => out.push(c),
            _ => {}
        }
    }
    out
}

/// Who said a row of Max's account that Max didn't, under
/// [`SAID_BY`](ledger::SAID_BY): [`PROGRAM`], [`HOST`], [`WAKE`] or
/// [`VM`]. Max's own rows have none.
pub use max_core::render::PROGRAM;
/// The host said it: a command's answer, or a notice.
pub const HOST: &str = "host";
/// Something in the VM woke Max with it.
pub const WAKE: &str = "wake";
/// The VM service told Max of its VM.
pub const VM: &str = "vm";
/// A turn failed with nobody's message to answer with the error.
pub const FAILED: &str = "failed";

/// The status level of a program's structured notice (`maxx say --level`):
/// coloured accent bar on Discord, lightweight icon on QQ.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Info,
    Ok,
    Warn,
    Error,
}

max_core::names!(Level, "level", {
    Info => "info",
    Ok => "ok",
    Warn => "warn",
    Error => "error",
});

/// Who says a row of Max's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum By {
    /// Max: a segment of a turn's output, or a tool's.
    Max,
    /// A tool called from the group's VM: a program Max keeps there, or
    /// a turn's own. Which tool, for a row that recorded it; quiet when
    /// the chat isn't to be notified of it, where the platform can do
    /// that; the unit that called, as the guest names it, which the
    /// chat is shown, none for a turn's own call; optional status `level`
    /// and `title` for structured notices.
    Program {
        via: Option<Via>,
        quiet: bool,
        unit: Option<String>,
        level: Option<Level>,
        title: Option<String>,
        components: Option<Vec<serde_json::Value>>,
    },
    /// maxx itself: a command's answer, or a notice that a trigger went
    /// unanswered. Max didn't write it, and mustn't take it for its own.
    Host,
    /// Something in the group's VM, with `maxx wake`: a row Max is
    /// shown, in the turn it wakes and in later ones, and that is never
    /// sent to the chat.
    Wake,
    /// The VM service, about the group's VM: a row as a wake's is.
    Vm,
    /// maxx, of a turn that failed with no direct trigger to answer: the
    /// error and what the turn didn't get to. Max is shown it in later
    /// turns; it is never sent, and wakes nobody.
    Failed,
}

impl By {
    /// Whether what it says goes to the chat. What woke Max doesn't, nor
    /// a failure only Max is told of.
    #[must_use]
    pub fn sends(&self) -> bool {
        !matches!(self, Self::Wake | Self::Vm | Self::Failed)
    }
}

/// Who said `message`, a row of Max's account.
#[must_use]
pub fn by(message: &Message) -> By {
    match message.raw.get(ledger::SAID_BY).and_then(|by| by.as_str()) {
        Some(PROGRAM) => By::Program {
            via: message
                .raw
                .get(ledger::TOOL)
                .and_then(|tool| tool.as_str())
                .and_then(Via::named),
            quiet: message.raw.get(ledger::QUIET) == Some(&serde_json::Value::Bool(true)),
            unit: message
                .raw
                .get(ledger::UNIT)
                .and_then(|unit| unit.as_str())
                .map(str::to_owned),
            level: message
                .raw
                .get(ledger::LEVEL)
                .and_then(|level| level.as_str()?.parse().ok()),
            title: message
                .raw
                .get(ledger::TITLE)
                .and_then(|title| title.as_str())
                .map(str::to_owned),
            components: message
                .raw
                .get(ledger::COMPONENTS)
                .and_then(|components| components.as_array())
                .cloned(),
        },
        Some(HOST) => By::Host,
        Some(WAKE) => By::Wake,
        Some(VM) => By::Vm,
        Some(FAILED) => By::Failed,
        _ => By::Max,
    }
}

/// What Max's account says, `by` whom. A quote of something that isn't a
/// message on this timeline is dropped, and so is a picture Max may not
/// send; None if nothing is left.
///
/// # Errors
///
/// If a query fails.
pub async fn said(
    conn: &mut PgConnection,
    place: &Place,
    draft: Draft,
    turn: Option<TurnId>,
    by: By,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Message>> {
    let mut tx = conn.begin().await?;
    let mut draft = draft;
    if let Some(target) = draft.reply_to {
        // A row that woke Max is no message of the chat's either.
        let row = ledger::row(&mut tx, place.conversation, target).await?;
        let quotable = row.is_some_and(|row| {
            matches!(row.message.content, Content::Message { .. }) && self::by(&row.message).sends()
        });
        if !quotable {
            warn!(conversation = %place.conversation, %target, "dropped a quote of no message here");
            draft.reply_to = None;
        }
    }
    let mut people = BTreeMap::new();
    let mut nodes = Vec::with_capacity(draft.nodes.len());
    // The pictures' files, in order.
    let mut files = Vec::new();
    // The options its question offers, which its `raw` keeps.
    let mut ask = None;
    for node in draft.nodes {
        match node {
            DraftNode::Text { text } => nodes.push(Node::Text { text }),
            DraftNode::Mention { principal } => {
                nodes.push(mentioned(&mut tx, place, principal, &mut people).await?);
            }
            DraftNode::Picture { message, ordinal } => {
                if let Some(stored) = sendable(&mut tx, place, message, ordinal).await? {
                    let meta = MediaMeta {
                        kind: stored.kind,
                        mime: stored.mime,
                        size: Some(stored.size),
                        name: None,
                        description: None,
                        spoiler: false,
                    };
                    let media = Some(MediaRef::Blob(stored.sha256.clone()));
                    nodes.push(Node::Media { media, meta });
                    files.push(stored.sha256);
                }
            }
            // An act of its own, which the actor takes out first.
            DraftNode::React { .. } => {}
            DraftNode::Ask { options } => ask = Some(options),
            DraftNode::Made {
                sha256,
                mime,
                size,
                spoiler,
            } => {
                let meta = MediaMeta {
                    kind: MediaKind::Image,
                    mime: Some(mime),
                    size: Some(size),
                    name: None,
                    description: None,
                    spoiler,
                };
                let media = Some(MediaRef::Blob(sha256.clone()));
                nodes.push(Node::Media { media, meta });
                files.push(sha256);
            }
            DraftNode::File {
                sha256,
                name,
                size,
                spoiler,
            } => {
                let meta = MediaMeta {
                    kind: MediaKind::File,
                    mime: None,
                    size: Some(size),
                    name: Some(name),
                    description: None,
                    spoiler,
                };
                let media = Some(MediaRef::Blob(sha256.clone()));
                nodes.push(Node::Media { media, meta });
                files.push(sha256);
            }
            DraftNode::Voice { sha256, size } => {
                let meta = MediaMeta {
                    kind: MediaKind::Audio,
                    mime: None,
                    size: Some(size),
                    name: None,
                    description: None,
                    spoiler: false,
                };
                let media = Some(MediaRef::Blob(sha256.clone()));
                nodes.push(Node::Media { media, meta });
                files.push(sha256);
            }
        }
    }
    // Options written after a blank line are a row of their own.
    if nodes.is_empty() && ask.is_none() {
        return Ok(None);
    }
    let content = Content::Message {
        reply_to: draft.reply_to,
        nodes,
    };
    let title = match &by {
        By::Program { title, .. } => title.as_deref(),
        _ => None,
    };
    let rendered = render::asking(
        render::titled(
            title,
            Render {
                people: &people,
                offset,
            }
            .content(&content),
        ),
        ask.as_deref(),
    );
    let mut raw = raw(by);
    if let Some(options) = ask {
        raw[ledger::ASK] = options.into();
    }
    let message = mine(&mut tx, place, content, &rendered, raw, turn, now).await?;
    for (ordinal, sha256) in (0..).zip(&files) {
        media::link(&mut tx, message.id, ordinal, sha256).await?;
    }
    tx.commit().await?;
    Ok(Some(message))
}

/// What a row of Max's account keeps in `raw` of who said it.
fn raw(by: By) -> serde_json::Value {
    match by {
        By::Max => serde_json::Value::Null,
        By::Program {
            via,
            quiet,
            unit,
            level,
            title,
            components,
        } => {
            let mut raw = serde_json::json!({ ledger::SAID_BY: PROGRAM });
            if let Some(via) = via {
                raw[ledger::TOOL] = via.name().into();
            }
            if quiet {
                raw[ledger::QUIET] = true.into();
            }
            if let Some(unit) = unit {
                raw[ledger::UNIT] = unit.into();
            }
            if let Some(level) = level {
                raw[ledger::LEVEL] = level.as_str().into();
            }
            if let Some(title) = title {
                raw[ledger::TITLE] = title.into();
            }
            if let Some(components) = components {
                raw[ledger::COMPONENTS] = serde_json::Value::Array(components);
            }
            raw
        }
        By::Host => serde_json::json!({ ledger::SAID_BY: HOST }),
        By::Wake => serde_json::json!({ ledger::SAID_BY: WAKE }),
        By::Vm => serde_json::json!({ ledger::SAID_BY: VM }),
        By::Failed => serde_json::json!({ ledger::SAID_BY: FAILED }),
    }
}

/// Max reacts to a message of this timeline with `emoji`, `by` whom: a
/// react row. None if `target` is no message here.
///
/// # Errors
///
/// If a query fails.
#[expect(
    clippy::too_many_arguments,
    reason = "the row's parts, each from the caller"
)]
pub async fn react(
    conn: &mut PgConnection,
    place: &Place,
    target: MessageId,
    emoji: String,
    turn: Option<TurnId>,
    by: By,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Message>> {
    let row = ledger::row(conn, place.conversation, target).await?;
    let reactable = row.is_some_and(|row| {
        matches!(row.message.content, Content::Message { .. }) && self::by(&row.message).sends()
    });
    if !reactable {
        warn!(conversation = %place.conversation, %target, "dropped a reaction to no message here");
        return Ok(None);
    }
    let content = Content::React {
        target,
        nodes: vec![Node::Text { text: emoji }],
        removed: false,
    };
    let rendered = Render {
        people: &BTreeMap::new(),
        offset,
    }
    .content(&content);
    // Who made it is the reaction's too; the level, the title and the
    // components are of the message it was written in.
    let by = match by {
        By::Program {
            via, quiet, unit, ..
        } => By::Program {
            via,
            quiet,
            unit,
            level: None,
            title: None,
            components: None,
        },
        by => by,
    };
    let message = mine(conn, place, content, &rendered, raw(by), turn, now).await?;
    Ok(Some(message))
}

/// Max changes a message of its own on this timeline to `draft`, `by`
/// whom: an edit row, whose `raw` keeps, for a message sent as
/// components, its new components. What an edit can't change, the files
/// and the options it offers, `draft` doesn't have. None if `target` is
/// no message of Max's account here.
///
/// # Errors
///
/// If a query fails.
pub async fn edited(
    conn: &mut PgConnection,
    place: &Place,
    target: MessageId,
    draft: Draft,
    by: By,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Message>> {
    let mut tx = conn.begin().await?;
    let row = ledger::row(&mut tx, place.conversation, target).await?;
    let editable = row.is_some_and(|row| {
        matches!(row.message.content, Content::Message { .. })
            && row.message.sender.identity == place.me.identity
            && self::by(&row.message).sends()
    });
    if !editable {
        warn!(conversation = %place.conversation, %target, "dropped an edit of no message of Max's here");
        return Ok(None);
    }
    let mut people = BTreeMap::new();
    let mut nodes = Vec::with_capacity(draft.nodes.len());
    for node in draft.nodes {
        match node {
            DraftNode::Text { text } => nodes.push(Node::Text { text }),
            DraftNode::Mention { principal } => {
                nodes.push(mentioned(&mut tx, place, principal, &mut people).await?);
            }
            _ => {}
        }
    }
    let content = Content::Edit { target, nodes };
    let rendered = Render {
        people: &people,
        offset,
    }
    .content(&content);
    let message = mine(&mut tx, place, content, &rendered, raw(by), None, now).await?;
    tx.commit().await?;
    Ok(Some(message))
}

/// Max takes back a message of this timeline: an unsend row. None if
/// `target` is no message here.
///
/// # Errors
///
/// If a query fails.
pub async fn unsend(
    conn: &mut PgConnection,
    place: &Place,
    target: MessageId,
    turn: Option<TurnId>,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Message>> {
    let row = ledger::row(conn, place.conversation, target).await?;
    if !row.is_some_and(|row| matches!(row.message.content, Content::Message { .. })) {
        warn!(conversation = %place.conversation, %target, "dropped an unsend of no message here");
        return Ok(None);
    }
    let content = Content::Unsend { target };
    let rendered = Render {
        people: &BTreeMap::new(),
        offset,
    }
    .content(&content);
    let raw = serde_json::Value::Null;
    let message = mine(conn, place, content, &rendered, raw, turn, now).await?;
    Ok(Some(message))
}

/// Commits a row in Max's name.
async fn mine(
    conn: &mut PgConnection,
    place: &Place,
    content: Content,
    rendered: &str,
    raw: serde_json::Value,
    turn: Option<TurnId>,
    now: DateTime<Utc>,
) -> sqlx::Result<Message> {
    let sender = Sender {
        identity: place.me.identity,
        name: place.my_name.clone(),
        role: None,
    };
    let id = ledger::insert(
        conn,
        &NewMessage {
            conversation: place.conversation,
            endpoint: place.endpoint,
            sender: &sender,
            native_id: None,
            quote_id: None,
            sent_at: now,
            received_at: now,
            command: false,
            content: &content,
            raw: &raw,
            text: rendered,
            turn,
        },
    )
    .await?;
    Ok(Message {
        id,
        conversation: place.conversation,
        sender,
        at: now,
        content,
        turn,
        raw,
    })
}

/// A row's picture that Max may send again: any of this conversation's,
/// and the stickers of all of them. A picture stays in its conversation.
async fn sendable(
    conn: &mut PgConnection,
    place: &Place,
    message: MessageId,
    ordinal: u16,
) -> sqlx::Result<Option<Stored>> {
    let stored = media::stored(conn, message, ordinal).await?;
    let why = match &stored {
        None => "not a downloaded medium",
        Some(stored) if !matches!(stored.kind, MediaKind::Image | MediaKind::Sticker) => {
            "not a picture"
        }
        Some(stored)
            if stored.kind == MediaKind::Image && stored.conversation != place.conversation =>
        {
            "another conversation's picture"
        }
        Some(_) => return Ok(stored),
    };
    warn!(conversation = %place.conversation, %message, ordinal, why, "dropped a picture Max can't send");
    Ok(None)
}

/// A person Max mentions, by the account they last spoke from here; one
/// who never spoke here is named in text.
async fn mentioned(
    conn: &mut PgConnection,
    place: &Place,
    principal: PrincipalId,
    people: &mut BTreeMap<IdentityId, PrincipalId>,
) -> sqlx::Result<Node> {
    if let Some(speaker) = platform::speaker(conn, place.endpoint, principal).await? {
        people.insert(speaker.identity, principal);
        return Ok(mention(speaker.identity, speaker.name));
    }
    let known = platform::roster(conn, place.endpoint, &[principal]).await?;
    let name = known.first().map_or("某人", |known| known.name.as_str());
    Ok(Node::Text {
        text: format!("@{name}"),
    })
}

#[cfg(test)]
mod tests;
