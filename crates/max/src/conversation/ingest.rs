//! Ledger ingestion for inbound chat messages, timeline events, and outbound
//! messages sent by Max's account.
//!
//! Each write runs in a single database transaction, resolving accounts, quotes,
//! and mentions on write; the actor advances its `head` only after commit.

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, FixedOffset, Utc};
use max_core::ids::{IdentityId, MessageId, PrincipalId, TurnId};
use max_core::message::{
    self, Content, Draft, DraftNode, MediaKind, MediaMeta, MediaRef, MentionTarget, Message, Node,
    Order, Sender,
};
use max_core::render::{self, Mark, Render, Via};
use max_db::Conn;
use max_db::ledger::{self, NewMessage};
use max_db::media::{self, Stored};
use max_db::platform::{self, Account, ConversationKind};
use sqlx::Connection;
use tracing::warn;

use super::Place;
use crate::command::{self, Command};
use crate::inbound::{InEvent, InNode, Inbound, Person, Quote};

/// Reason an inbound message directly addresses Max.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direct {
    /// Explicitly `@`-mentions Max.
    MentionsMe,
    /// Replies to one of Max's messages.
    RepliesToMe,
    /// Any message in a direct (1:1) chat.
    Private,
}

impl Direct {
    /// Returns the prompt render mark for this direct address kind.
    #[must_use]
    pub fn mark(self) -> Mark {
        match self {
            Self::MentionsMe => Mark::MentionsYou,
            Self::RepliesToMe => Mark::RepliesToYou,
            Self::Private => Mark::None,
        }
    }
}

/// Committed inbound message together with routing metadata for the actor.
#[derive(Clone, Debug, PartialEq)]
pub struct Committed {
    pub message: Arc<Message>,
    /// Resolved sender account and principal.
    pub sender: Account,
    pub command: Option<Command>,
    /// How the message directly addresses Max, if at all.
    pub direct: Option<Direct>,
}

/// Maximum number of recent rows scanned when resolving a quote by fallback
/// filename or text match (covers >99% of QQ quote distances).
const QUOTE_SEARCH: i64 = 1000;

/// Commits an inbound message in a single transaction, resolving the sender's
/// account, mention targets, and quoted message reference.
///
/// # Errors
///
/// Returns an error if any database query or transaction commit fails.
pub async fn inbound(
    conn: &mut Conn,
    place: &Place,
    inbound: Inbound,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Committed> {
    // Extract plain text and mention state before consuming `inbound.nodes`.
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
    // A command is the host's to answer, whoever it addresses.
    let wake = (direct.is_some() && command.is_none()).then_some(message::DIRECT);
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
            wake,
            internal: false,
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
            wake: wake.map(str::to_owned),
            internal: false,
            // `raw` attribution metadata is only populated for Max's own rows;
            // the full inbound payload remains persisted in the ledger.
            raw: serde_json::Value::Null,
        }),
        sender,
        command,
        direct,
    })
}

/// Commits a timeline event targeting an existing row (reaction, edit, unsend,
/// or component interaction).
///
/// Returns `Ok(None)` if the target row does not belong to this conversation or
/// if the event was already recorded.
///
/// # Errors
///
/// Returns an error if any database query or transaction commit fails.
pub async fn event(
    conn: &mut Conn,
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
    // Deduplicate edits by native ID (replayed on session resume). Reactions have
    // no unique ID and toggling a reaction off and on produces separate rows.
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
            // Platforms do not identify who deleted a message, so attribute the
            // unsend to the original author. Deduplicate so Max's own recalls
            // are not recorded twice while third-party deletes of Max's rows are.
            let Some(row) = ledger::row(&mut tx, place.conversation, target).await? else {
                return Ok(None);
            };
            let sender = row.message.sender;
            if ledger::unsent(&mut tx, target).await? {
                return Ok(None);
            }
            // Ignore deletion of a single chunk when a multi-part delivery of
            // Max's message still has remaining parts in the chat.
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
            wake: None,
            internal: false,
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
        wake: None,
        internal: false,
        raw: serde_json::Value::Null,
    })))
}

/// Resolves the actor for an inbound timeline event, falling back to the
/// endpoint roster when the platform omits the user's name (e.g., reaction removal).
async fn someone(
    conn: &mut Conn,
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

/// Converts inbound nodes into ledger [`Node`]s, resolving user mentions to
/// [`IdentityId`]s and recording them in `people`.
async fn resolved(
    conn: &mut Conn,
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

/// Resolves a platform [`Quote`] to a ledger [`MessageId`].
///
/// Checks quote ID and native ID first (e.g., Discord), then falls back to
/// matching filenames or normalized text against the latest [`QUOTE_SEARCH`]
/// rows because QQ frequently quotes messages with mismatched IDs.
async fn quoted(conn: &mut Conn, place: &Place, quote: &Quote) -> sqlx::Result<Option<MessageId>> {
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

/// Normalizes message text for fallback quote matching by stripping bracketed
/// tags, whitespace, and rendered line-break markers (`⏎`).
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

/// Attribution tag stored under [`SAID_BY`](ledger::SAID_BY) for rows written
/// under Max's account by non-model sources ([`PROGRAM`], [`HOST`], [`WAKE`],
/// [`VM`], [`FAILED`]). Absent for normal model turn output.
pub use max_core::render::PROGRAM;
/// Host-generated message (slash-command reply or system notice).
pub const HOST: &str = "host";
/// Internal wake row triggered by `maxx wake` from a guest VM.
pub const WAKE: &str = "wake";
/// Internal wake row emitted by the VM service.
pub const VM: &str = "vm";
/// Internal failure row recorded when a non-direct turn fails.
pub const FAILED: &str = "failed";

/// Severity level for structured program notices (`maxx say --level`), rendered
/// as a colored accent bar on Discord and a lightweight icon on QQ.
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

/// Originating source of a row written under Max's account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum By {
    /// Model turn output segment or built-in tool output.
    Max,
    /// Tool invoked from the conversation's VM (either a turn's program or a
    /// resident guest unit), with optional tool name, quiet flag, guest unit
    /// attribution, structured notice `level`/`title`, and Discord components.
    Program {
        via: Option<Via>,
        quiet: bool,
        unit: Option<String>,
        level: Option<Level>,
        title: Option<String>,
        components: Option<Vec<serde_json::Value>>,
    },
    /// Host process output (command replies or unanswered-trigger error notices),
    /// kept distinct from Max's own model prose.
    Host,
    /// Guest `maxx wake` row shown to the woken turn and subsequent turns, never
    /// delivered to the chat. `source` is the name the program gave its wake,
    /// and `rows` the rows it says the wake is for.
    Wake {
        source: String,
        rows: Vec<MessageId>,
    },
    /// VM service status notice, stored and shown like [`By::Wake`].
    Vm,
    /// Internal failure summary for a turn with no direct user trigger to reply
    /// to; shown to later turns without sending to chat or waking.
    Failed,
}

impl By {
    /// Whether rows from this source stay in the ledger, for turns to read,
    /// and are never delivered to the chat platform.
    fn internal(&self) -> bool {
        matches!(self, Self::Wake { .. } | Self::Vm | Self::Failed)
    }

    /// What a row from this source wakes Max as, if it does.
    fn wake(&self) -> Option<&str> {
        match self {
            Self::Wake { source, .. } => Some(source),
            Self::Vm => Some(message::VM),
            _ => None,
        }
    }
}

/// Extracts the [`By`] attribution metadata from a row sent by Max's account.
#[must_use]
pub fn by(message: &Message) -> By {
    let raw = &message.raw;
    let text = |key| raw.get(key).and_then(serde_json::Value::as_str);
    match text(ledger::SAID_BY) {
        Some(PROGRAM) => By::Program {
            via: text(ledger::TOOL).and_then(Via::named),
            quiet: raw.get(ledger::QUIET) == Some(&serde_json::Value::Bool(true)),
            unit: text(ledger::UNIT).map(str::to_owned),
            level: text(ledger::LEVEL).and_then(|level| level.parse().ok()),
            title: text(ledger::TITLE).map(str::to_owned),
            components: raw
                .get(ledger::COMPONENTS)
                .and_then(serde_json::Value::as_array)
                .cloned(),
        },
        Some(HOST) => By::Host,
        Some(WAKE) => By::Wake {
            source: message.wake.clone().unwrap_or_default(),
            rows: raw
                .get(ledger::FOR)
                .and_then(|rows| serde_json::from_value(rows.clone()).ok())
                .unwrap_or_default(),
        },
        Some(VM) => By::Vm,
        Some(FAILED) => By::Failed,
        _ => By::Max,
    }
}

/// Commits an outbound draft under Max's account attributed to `by`.
///
/// Drops invalid quote targets and disallowed pictures; returns `Ok(None)` if
/// no sendable content remains.
///
/// # Errors
///
/// Returns an error if any database query or transaction commit fails.
pub async fn said(
    conn: &mut Conn,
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
        // Internal rows (wakes, VM notices, failures) are not quotable chat messages.
        let row = ledger::row(&mut tx, place.conversation, target).await?;
        let quotable = row.is_some_and(|row| chat_message(&row.message));
        if !quotable {
            warn!(conversation = %place.conversation, %target, "dropped a quote of no message here");
            draft.reply_to = None;
        }
    }
    let mut people = BTreeMap::new();
    let mut nodes = Vec::with_capacity(draft.nodes.len());
    // Ordered SHA-256 digests of attached media blobs to link after insert.
    let mut files = Vec::new();
    // Interactive quick-reply options persisted in the row's `raw` metadata.
    let mut ask = None;
    for node in draft.nodes {
        let (sha256, kind, mime, size, name, spoiler) = match node {
            DraftNode::Text { text } => {
                nodes.push(Node::Text { text });
                continue;
            }
            DraftNode::Mention { principal } => {
                nodes.push(mentioned(&mut tx, place, principal, &mut people).await?);
                continue;
            }
            // Reactions are extracted and committed separately by the actor before `said`.
            DraftNode::React { .. } => continue,
            DraftNode::Ask { options } => {
                ask = Some(options);
                continue;
            }
            DraftNode::Picture { message, ordinal } => {
                let Some(stored) = sendable(&mut tx, place, message, ordinal).await? else {
                    continue;
                };
                let (kind, mime, size) = (stored.kind, stored.mime, stored.size);
                (stored.sha256, kind, mime, size, None, false)
            }
            DraftNode::Made {
                sha256,
                mime,
                size,
                spoiler,
            } => (sha256, MediaKind::Image, Some(mime), size, None, spoiler),
            DraftNode::File {
                sha256,
                name,
                size,
                spoiler,
            } => (sha256, MediaKind::File, None, size, Some(name), spoiler),
            DraftNode::Voice { sha256, size } => {
                (sha256, MediaKind::Audio, None, size, None, false)
            }
        };
        let meta = MediaMeta {
            kind,
            mime,
            size: Some(size),
            name,
            description: None,
            spoiler,
        };
        let media = Some(MediaRef::Blob(sha256.clone()));
        nodes.push(Node::Media { media, meta });
        files.push(sha256);
    }
    // Allow standalone `Ask` option blocks without accompanying text nodes.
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
    let kept = Kept {
        wake: by.wake().map(str::to_owned),
        internal: by.internal(),
    };
    let mut raw = raw(by);
    if let Some(options) = ask {
        raw[ledger::ASK] = options.into();
    }
    let message = mine(&mut tx, place, content, &rendered, raw, turn, kept, now).await?;
    for (ordinal, sha256) in (0..).zip(&files) {
        media::link(&mut tx, message.id, ordinal, sha256).await?;
    }
    tx.commit().await?;
    Ok(Some(message))
}

/// Serializes `by` attribution metadata into the `raw` JSON column value.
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
        By::Wake { rows, .. } => {
            let mut raw = serde_json::json!({ ledger::SAID_BY: WAKE });
            if !rows.is_empty() {
                raw[ledger::FOR] = serde_json::json!(rows);
            }
            raw
        }
        By::Vm => serde_json::json!({ ledger::SAID_BY: VM }),
        By::Failed => serde_json::json!({ ledger::SAID_BY: FAILED }),
    }
}

/// Returns whether `message` is a message of the chat: not a reaction, edit
/// or recall, nor a row only the model reads (a wake, a VM notice, a failure).
#[must_use]
pub fn chat_message(message: &Message) -> bool {
    matches!(message.content, Content::Message { .. }) && !message.internal
}

/// Commits a reaction row from Max's account targeting `target` with `emoji`.
///
/// Returns `Ok(None)` if `target` is not a chat message in this conversation.
///
/// # Errors
///
/// Returns an error if any database query fails.
#[expect(
    clippy::too_many_arguments,
    reason = "the row's parts, each from the caller"
)]
pub async fn react(
    conn: &mut Conn,
    place: &Place,
    target: MessageId,
    emoji: String,
    turn: Option<TurnId>,
    by: By,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Option<Message>> {
    let row = ledger::row(conn, place.conversation, target).await?;
    let reactable = row.is_some_and(|row| chat_message(&row.message));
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
    // Preserve tool/unit attribution on the reaction row, but strip message-only
    // presentation fields (`level`, `title`, `components`).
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
    let message = mine(conn, place, content, &rendered, raw(by), turn, SENT, now).await?;
    Ok(Some(message))
}

/// Commits an edit row modifying `target` (one of Max's messages in this
/// conversation) with `draft`, storing updated Discord components in `raw`.
///
/// Non-editable draft nodes (files, options) are ignored. Returns `Ok(None)` if
/// `target` is not an editable message sent by Max in this conversation.
///
/// # Errors
///
/// Returns an error if any database query or transaction commit fails.
pub async fn edited(
    conn: &mut Conn,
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
        chat_message(&row.message) && row.message.sender.identity == place.me.identity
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
    let message = mine(&mut tx, place, content, &rendered, raw(by), None, SENT, now).await?;
    tx.commit().await?;
    Ok(Some(message))
}

/// Commits an unsend row recalling `target` in this conversation.
///
/// Returns `Ok(None)` if `target` is not a message in this conversation.
///
/// # Errors
///
/// Returns an error if any database query fails.
pub async fn unsend(
    conn: &mut Conn,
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
    let message = mine(conn, place, content, &rendered, raw, turn, SENT, now).await?;
    Ok(Some(message))
}

/// Commits the row of what `command`, a command's row, orders: for those who
/// follow the ledger, under the sender of the command.
///
/// # Errors
///
/// Returns an error if the database insert fails.
pub async fn order(
    conn: &mut Conn,
    place: &Place,
    command: &Message,
    order: Order,
    now: DateTime<Utc>,
    offset: FixedOffset,
) -> sqlx::Result<Message> {
    let content = Content::Order {
        target: command.id,
        order,
    };
    let rendered = Render {
        people: &BTreeMap::new(),
        offset,
    }
    .content(&content);
    let raw = serde_json::Value::Null;
    let id = ledger::insert(
        conn,
        &NewMessage {
            conversation: place.conversation,
            endpoint: place.endpoint,
            sender: &command.sender,
            native_id: None,
            quote_id: None,
            sent_at: now,
            received_at: now,
            command: false,
            content: &content,
            raw: &raw,
            text: &rendered,
            turn: None,
            wake: None,
            internal: false,
        },
    )
    .await?;
    Ok(Message {
        id,
        conversation: place.conversation,
        sender: command.sender.clone(),
        at: now,
        content,
        turn: None,
        wake: None,
        internal: false,
        raw,
    })
}

/// Whether a row of Max's account wakes Max and whether it stays out of the
/// chat.
struct Kept {
    wake: Option<String>,
    internal: bool,
}

/// A row that goes to the chat and wakes nothing.
const SENT: Kept = Kept {
    wake: None,
    internal: false,
};

/// Inserts a ledger row authored by Max's bot account.
#[expect(clippy::too_many_arguments, reason = "the columns of a row")]
async fn mine(
    conn: &mut Conn,
    place: &Place,
    content: Content,
    rendered: &str,
    raw: serde_json::Value,
    turn: Option<TurnId>,
    kept: Kept,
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
            wake: kept.wake.as_deref(),
            internal: kept.internal,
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
        wake: kept.wake,
        internal: kept.internal,
        raw,
    })
}

/// Validates and loads a stored media blob that Max is allowed to re-send:
/// images are restricted to their originating conversation, while stickers may
/// be reused across conversations.
async fn sendable(
    conn: &mut Conn,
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

/// Resolves a principal mention to their most recent speaking account on this
/// endpoint, falling back to plain `@name` text if they have never spoken here.
async fn mentioned(
    conn: &mut Conn,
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
