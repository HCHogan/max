//! `max migrate-v1`: copies a v1 database into a new, empty v2 one.
//!
//! The old file is only read. Ids are kept: a conversation's id is its
//! sandbox's, so its VM's directory and its links carry over, and a
//! message's id is its event's, so the `#id`s people and Max wrote down
//! still name the same messages. What v1 kept for itself goes: commands'
//! orders to the agent (`kill`, `stop`, `start`), and messages of Max's
//! that the platform refused.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use color_eyre::eyre::{Result, WrapErr, bail};
use max_db::events::NewEvent;
use max_db::sandboxes::Source;
use max_db::{Db, events, media, sandboxes};
use max_wire::{Attachment, Kind, MediaKind, Platform, PrincipalId, Role, Sender, Unfetched};
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};
use sqlx::{Row, SqliteConnection};

/// Accounts of the bot's owners, by platform and the platform's user id.
pub(crate) type Owners = HashSet<(Platform, String)>;

/// What was copied.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Copied {
    pub(crate) sandboxes: usize,
    pub(crate) sources: usize,
    pub(crate) events: usize,
    pub(crate) files: usize,
}

pub(crate) async fn migrate(from: &Path, to: &Path, owners: &Owners) -> Result<Copied> {
    let old = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(from)
            .read_only(true)
            .create_if_missing(false),
    )
    .await
    .wrap_err_with(|| format!("opening {}", from.display()))?;
    let new = Db::open(to)
        .await
        .wrap_err_with(|| format!("opening {}", to.display()))?;
    let mut tx = new.begin().await?;
    let present: i64 = sqlx::query_scalar("select count(*) from sandboxes")
        .fetch_one(&mut *tx)
        .await?;
    if present > 0 {
        bail!("{} isn't empty", to.display());
    }
    let mut old = old.acquire().await?;
    let mut copied = Copied::default();
    let people = people(&mut old, &mut tx).await?;
    places(&mut old, &mut tx, &mut copied).await?;
    copied.files = files(&mut old, &mut tx).await?;
    messages(&mut old, &mut tx, &people, owners, &mut copied).await?;
    rest(&mut old, &mut tx).await?;
    tx.commit().await?;
    new.close().await;
    Ok(copied)
}

/// Who each old identity is now: the principal it ended up merged into,
/// and its account.
struct People {
    principal: HashMap<i64, PrincipalId>,
    account: HashMap<i64, (String, String)>,
}

async fn people(old: &mut SqliteConnection, new: &mut SqliteConnection) -> Result<People> {
    let merged: HashMap<i64, Option<i64>> = sqlx::query("select id, merged_into from principals")
        .fetch_all(&mut *old)
        .await?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    let last = |mut id: i64| {
        // Merges form chains, never loops: each points at an older row.
        for _ in 0..merged.len() {
            match merged.get(&id).copied().flatten() {
                Some(next) => id = next,
                None => break,
            }
        }
        id
    };
    for row in
        sqlx::query("select id, display_name, created_at from principals where merged_into is null")
            .fetch_all(&mut *old)
            .await?
    {
        sqlx::query("insert into principals (id, name, created_at) values (?, ?, ?)")
            .bind(row.get::<i64, _>(0))
            .bind(row.get::<String, _>(1))
            .bind(row.get::<i64, _>(2))
            .execute(&mut *new)
            .await?;
    }
    let mut people = People {
        principal: HashMap::new(),
        account: HashMap::new(),
    };
    for row in sqlx::query("select id, principal_id, platform, native_user_id from identities")
        .fetch_all(&mut *old)
        .await?
    {
        let (id, principal): (i64, i64) = (row.get(0), row.get(1));
        let (platform, native): (String, String) = (row.get(2), row.get(3));
        let principal = last(principal);
        people.principal.insert(id, principal);
        if platform == "qq" || platform == "discord" {
            sqlx::query(
                "insert into identities (platform, native_user_id, principal_id) values (?, ?, ?)",
            )
            .bind(&platform)
            .bind(&native)
            .bind(principal)
            .execute(&mut *new)
            .await?;
        }
        people.account.insert(id, (platform, native));
    }
    Ok(people)
}

/// Conversations become sandboxes, and their endpoints sources.
async fn places(
    old: &mut SqliteConnection,
    new: &mut SqliteConnection,
    copied: &mut Copied,
) -> Result<()> {
    for row in sqlx::query(
        "select c.id, c.created_at, coalesce(s.stopped, 0) from conversations c
        left join conversation_settings s on s.conversation_id = c.id order by c.id",
    )
    .fetch_all(&mut *old)
    .await?
    {
        let stopped: bool = row.get(2);
        sqlx::query("insert into sandboxes (id, enabled, created_at) values (?, ?, ?)")
            .bind(row.get::<i64, _>(0))
            .bind(!stopped)
            .bind(row.get::<i64, _>(1))
            .execute(&mut *new)
            .await?;
        copied.sandboxes += 1;
    }
    for row in sqlx::query(
        "select e.id, e.conversation_id, e.platform, e.native_id, c.title from endpoints e
        join conversations c on c.id = e.conversation_id order by e.id",
    )
    .fetch_all(&mut *old)
    .await?
    {
        let platform: String = row.get(2);
        let native: String = row.get(3);
        let Some(source) = source(&platform, &native, row.get(1), row.get(4)) else {
            continue;
        };
        sandboxes::bind(new, &source).await?;
        copied.sources += 1;
    }
    Ok(())
}

/// The source an old endpoint is: `group:` and `c2c:` on QQ,
/// `channel:<guild>/<channel>` and `dm:` on Discord. The old QQ account's
/// chats keep their history as QQ sources whose ids say `legacy:`, which
/// no chat of the bot's has: nothing arrives from them, and a send to one
/// is QQ's to refuse.
fn source(platform: &str, native: &str, sandbox: i64, title: Option<String>) -> Option<Source> {
    let legacy;
    let (platform, direct, native_id, scope, prefix) = match platform {
        "qq_legacy" => {
            let (direct, letter, number) = match native.split_once(':')? {
                ("group", number) => (false, 'g', number),
                ("private", number) => (true, 'd', number),
                _ => return None,
            };
            legacy = format!("legacy:{letter}:{number}");
            (
                Platform::Qq,
                direct,
                legacy.as_str(),
                json!({}),
                "qq-legacy",
            )
        }
        "qq" => {
            if let Some(group) = native.strip_prefix("group:") {
                (
                    Platform::Qq,
                    false,
                    group,
                    json!({ "group_openid": group }),
                    "qq-g",
                )
            } else {
                let user = native.strip_prefix("c2c:")?;
                (Platform::Qq, true, user, json!({ "openid": user }), "qq-d")
            }
        }
        "discord" => {
            if let Some(channel) = native.strip_prefix("dm:") {
                (
                    Platform::Discord,
                    true,
                    channel,
                    json!({ "channel_id": channel }),
                    "dc-d",
                )
            } else {
                let (guild, channel) = native.strip_prefix("channel:")?.split_once('/')?;
                let scope = json!({ "guild_id": guild, "channel_id": channel });
                (Platform::Discord, false, channel, scope, "dc-c")
            }
        }
        _ => return None,
    };
    Some(Source {
        id: format!(
            "{prefix}-{}",
            native_id.trim_start_matches("legacy:").replace(':', "-")
        ),
        sandbox,
        platform,
        direct,
        native_id: native_id.to_owned(),
        scope,
        title,
    })
}

/// The content store's files, and which sandbox may read which: the files
/// of its messages and those it uploaded. The files themselves stay where
/// they are, named by their hash.
async fn files(old: &mut SqliteConnection, new: &mut SqliteConnection) -> Result<usize> {
    let rows = sqlx::query("select sha256, size, mime, first_seen_at from media")
        .fetch_all(&mut *old)
        .await?;
    for row in &rows {
        sqlx::query("insert into media (sha256, size, mime, created_at) values (?, ?, ?, ?)")
            .bind(row.get::<String, _>(0))
            .bind(row.get::<i64, _>(1))
            .bind(row.get::<Option<String>, _>(2))
            .bind(row.get::<i64, _>(3))
            .execute(&mut *new)
            .await?;
    }
    for row in sqlx::query(
        "select distinct m.conversation_id, mm.sha256 from message_media mm
        join messages m on m.id = mm.message_id
        union select conversation_id, sha256 from uploads",
    )
    .fetch_all(&mut *old)
    .await?
    {
        media::grant(new, row.get(0), &row.get::<String, _>(1)).await?;
    }
    Ok(rows.len())
}

async fn messages(
    old: &mut SqliteConnection,
    new: &mut SqliteConnection,
    people: &People,
    owners: &Owners,
    copied: &mut Copied,
) -> Result<()> {
    let sources: HashMap<i64, String> =
        sqlx::query("select id, platform, native_id from endpoints")
            .fetch_all(&mut *old)
            .await?
            .iter()
            .filter_map(|row| {
                let source = source(&row.get::<String, _>(1), &row.get::<String, _>(2), 0, None)?;
                Some((row.get(0), source.id))
            })
            .collect();
    let known: HashSet<String> = sqlx::query("select sha256 from media")
        .fetch_all(&mut *old)
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect();
    let mut stored: HashMap<(i64, i64), String> = HashMap::new();
    for row in sqlx::query("select message_id, ordinal, sha256 from message_media")
        .fetch_all(&mut *old)
        .await?
    {
        stored.insert((row.get(0), row.get(1)), row.get(2));
    }
    let rows = sqlx::query(
        "select m.id, m.conversation_id, m.endpoint_id, m.sender_identity_id, m.sender_name,
            m.sender_role, coalesce(m.native_id, d.native_id), m.sent_at, m.kind, m.event,
            m.reply_to_id, m.target_id, m.nodes, m.raw, m.control, m.addressed,
            coalesce(m.quote_id, d.quote_id), d.status
        from messages m left join deliveries d
            on d.message_id = m.id and d.endpoint_id = m.endpoint_id
        order by m.id",
    )
    .fetch_all(&mut *old)
    .await?;
    let mut copied_ids = HashSet::new();
    for row in rows {
        let id: i64 = row.get(0);
        let event: Option<String> = row.get(9);
        let kind = match event.as_deref() {
            None => Kind::Message,
            Some("edit") => Kind::Edit,
            Some("unsend") => Kind::Delete,
            Some("react") => Kind::React,
            Some("unreact") => Kind::Unreact,
            Some("use") => Kind::Other,
            // The orders `kill`, `stop` and `start` were the agent's.
            Some(_) => continue,
        };
        if row.get::<Option<String>, _>(17).as_deref() == Some("failed") {
            continue;
        }
        let Some(source) = sources.get(&row.get::<i64, _>(2)) else {
            continue;
        };
        let identity: i64 = row.get(3);
        let Some(&principal) = people.principal.get(&identity) else {
            continue;
        };
        let is_owner = people
            .account
            .get(&identity)
            .is_some_and(|(platform, native)| {
                let platform = match platform.as_str() {
                    "qq" => Platform::Qq,
                    "discord" => Platform::Discord,
                    _ => return false,
                };
                owners.contains(&(platform, native.clone()))
            });
        let sender = Sender {
            principal,
            name: row.get(4),
            role: match row.get::<Option<String>, _>(5).as_deref() {
                Some("owner") => Some(Role::Owner),
                Some("admin") => Some(Role::Admin),
                Some("member") => Some(Role::Member),
                _ => None,
            },
            is_owner,
        };
        let nodes: Vec<Value> = serde_json::from_str(&row.get::<String, _>(12)).unwrap_or_default();
        let mut body = Body::default();
        for node in &nodes {
            body.node(node, people, &known, |ordinal| {
                stored.get(&(id, ordinal)).cloned()
            });
        }
        let mut raw: Value = serde_json::from_str(&row.get::<String, _>(13)).unwrap_or(Value::Null);
        // QQ quotes a message by an index of its own: of Max's messages, it
        // was what the send answered, which is where a sent event keeps it.
        let quote_id: Option<String> = row.get(16);
        if let Some(quote) = &quote_id
            && raw.get("message_scene").is_none()
        {
            if !raw.is_object() {
                raw = json!({});
            }
            raw["ext_info"] = json!({ "ref_idx": quote });
        }
        if kind == Kind::Other {
            let values: Vec<&str> = nodes
                .iter()
                .filter_map(|node| node["text"].as_str())
                .collect();
            body.text = row.get::<Option<String>, _>(14).unwrap_or_default();
            raw = json!({ "control": body.text, "values": values, "raw": raw });
        }
        let native_id: Option<String> = row.get(6);
        // A message the copy left out is no target.
        let target = match kind {
            Kind::Message => row
                .get::<Option<i64>, _>(10)
                .filter(|id| copied_ids.contains(id)),
            _ => match row
                .get::<Option<i64>, _>(11)
                .filter(|id| copied_ids.contains(id))
            {
                Some(target) => Some(target),
                None => continue,
            },
        };
        let at = max_db_at(row.get(7));
        let recorded = events::record(
            new,
            &NewEvent {
                sandbox: row.get(1),
                source,
                at,
                kind,
                sender: &sender,
                addressed: row.get(15),
                target,
                text: &body.text,
                mentions: &body.mentions,
                attachments: &body.attachments,
                native_id: native_id.as_deref(),
                quote_id: quote_id.as_deref(),
                raw: &raw,
            },
        )
        .await?;
        if recorded.new {
            // The event takes the message's id; nothing else is in between.
            sqlx::query("update events set id = ? where id = ?")
                .bind(id)
                .bind(recorded.id)
                .execute(&mut *new)
                .await?;
            copied.events += 1;
            copied_ids.insert(id);
        }
    }
    sqlx::query(
        "update sqlite_sequence set seq = (select coalesce(max(id), 0) from events)
        where name = 'events'",
    )
    .execute(&mut *new)
    .await?;
    Ok(())
}

fn max_db_at(micros: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_micros(micros).unwrap_or_default()
}

/// A message's nodes as an event's text, mentions and files.
#[derive(Default)]
struct Body {
    text: String,
    mentions: BTreeMap<PrincipalId, String>,
    attachments: Vec<Attachment>,
}

impl Body {
    /// `stored` is the file of the message's media node at an ordinal;
    /// failing that, the node's own hash is taken if the store has it.
    fn node(
        &mut self,
        node: &Value,
        people: &People,
        known: &HashSet<String>,
        stored: impl Fn(i64) -> Option<String>,
    ) {
        let str = |key: &str| node[key].as_str().map(str::to_owned);
        match node["type"].as_str() {
            Some("text") => self
                .text
                .push_str(node["text"].as_str().unwrap_or_default()),
            Some("mention") => {
                let display = str("display").unwrap_or_default();
                match node["target"]["identity"]
                    .as_i64()
                    .and_then(|identity| people.principal.get(&identity))
                {
                    Some(&principal) => {
                        self.text.push_str(&format!("<@{principal}>"));
                        self.mentions.insert(principal, display);
                    }
                    None if node["target"] == "all" => self.text.push_str("<@all>"),
                    None => self.text.push_str(&format!("@{display}")),
                }
            }
            Some("emote") => match str("name") {
                Some(name) => self.text.push_str(&format!("[{name}]")),
                None => self.text.push_str("[emote]"),
            },
            Some("card") => {
                let parts: Vec<String> = ["tag", "title", "subtitle", "url"]
                    .into_iter()
                    .filter_map(str)
                    .collect();
                self.text
                    .push_str(&format!("[card: {}]", parts.join(" · ")));
            }
            Some("media") => {
                let meta = &node["meta"];
                let ordinal = i64::try_from(self.attachments.len()).unwrap_or(i64::MAX);
                let sha256 = stored(ordinal).or_else(|| {
                    let blob = node["media"]["blob"].as_str()?;
                    known.contains(blob).then(|| blob.to_owned())
                });
                let kind = match meta["kind"].as_str() {
                    Some("image") => MediaKind::Image,
                    Some("sticker") => MediaKind::Sticker,
                    Some("video") => MediaKind::Video,
                    Some("audio") => MediaKind::Audio,
                    _ => MediaKind::File,
                };
                self.attachments.push(Attachment {
                    error: sha256.is_none().then_some(Unfetched::DownloadFailed),
                    sha256,
                    kind,
                    name: meta["name"].as_str().map(str::to_owned),
                    mime: meta["mime"].as_str().map(str::to_owned),
                    size: meta["size"].as_u64(),
                });
            }
            _ => {}
        }
    }
}

/// Links and model usage, as they were.
async fn rest(old: &mut SqliteConnection, new: &mut SqliteConnection) -> Result<()> {
    for row in sqlx::query("select from_id, to_id, made_at from links")
        .fetch_all(&mut *old)
        .await?
    {
        sqlx::query("insert into links (from_id, to_id, made_at) values (?, ?, ?)")
            .bind(row.get::<i64, _>(0))
            .bind(row.get::<i64, _>(1))
            .bind(row.get::<i64, _>(2))
            .execute(&mut *new)
            .await?;
    }
    for row in sqlx::query(
        "select conversation_id, provider, model, effort, input, cached, cache_write, output,
            reasoning, at, first_ms, took_ms from llm_usage order by id",
    )
    .fetch_all(&mut *old)
    .await?
    {
        sqlx::query(
            "insert into llm_usage (sandbox_id, provider, model, effort, input, cached,
                cache_write, output, reasoning, at, first_ms, took_ms)
            values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(row.get::<Option<i64>, _>(0))
        .bind(row.get::<String, _>(1))
        .bind(row.get::<String, _>(2))
        .bind(row.get::<Option<String>, _>(3))
        .bind(row.get::<i64, _>(4))
        .bind(row.get::<i64, _>(5))
        .bind(row.get::<i64, _>(6))
        .bind(row.get::<i64, _>(7))
        .bind(row.get::<i64, _>(8))
        .bind(row.get::<i64, _>(9))
        .bind(row.get::<Option<i64>, _>(10))
        .bind(row.get::<Option<i64>, _>(11))
        .execute(&mut *new)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
