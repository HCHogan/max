//! Unit tests for Discord inbound event parsing using synthetic gateway payloads.

use chrono::TimeZone;
use max_db::platform::ConversationKind;
use serde_json::{Value, json};
use twilight_model::channel::Channel as TwilightChannel;
use twilight_model::guild::Role as TwilightRole;

use super::*;

const GUILD: u64 = 1_000;
const GENERAL: u64 = 1_001;
const THREAD: u64 = 1_002;
const DM: u64 = 1_003;
const OWNER: u64 = 2_000;
const MAX: u64 = 2_001;
const XIAOMING: u64 = 2_002;
const ADMINS: u64 = 3_001;
const MAX_ROLE: u64 = 3_002;

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap()
}

fn offset() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).unwrap()
}

/// Builds a test [`Guilds`] cache with `#general`, a thread, an admin role,
/// and Max's managed bot role.
fn guilds() -> Guilds {
    let role = |id: u64, name: &str, permissions: u64, bot: Option<u64>| -> TwilightRole {
        let mut role = json!({
            "id": id.to_string(), "name": name, "color": 0, "hoist": false,
            "colors": { "primary_color": 0, "secondary_color": null, "tertiary_color": null },
            "managed": bot.is_some(), "mentionable": true,
            "permissions": permissions.to_string(), "position": 1, "flags": 0,
        });
        if let Some(bot) = bot {
            role["tags"] = json!({ "bot_id": bot.to_string() });
        }
        serde_json::from_value(role).unwrap()
    };
    let channel = |id: u64, kind: u8, name: &str| -> TwilightChannel {
        serde_json::from_value(json!({
            "id": id.to_string(), "type": kind, "guild_id": GUILD.to_string(), "name": name,
        }))
        .unwrap()
    };
    let roles = [
        role(ADMINS, "管理", Permissions::ADMINISTRATOR.bits(), None),
        role(MAX_ROLE, "Max", 0, Some(MAX)),
    ];
    let channels = [channel(GENERAL, 0, "general"), channel(THREAD, 11, "闲聊")];
    let guilds = Guilds::default();
    let guild = Guild::new("测试服".into(), Id::new(OWNER), &roles, &channels);
    guilds.insert(Id::new(GUILD), guild);
    guilds
}

fn user(id: u64, name: &str) -> Value {
    json!({ "id": id.to_string(), "username": name, "discriminator": "0", "avatar": null })
}

/// Builds a synthetic `#general` message from 小明, merging overrides from `more`.
fn message(id: u64, content: &str, more: Value) -> Message {
    let mut message = json!({
        "id": id.to_string(),
        "channel_id": GENERAL.to_string(),
        "guild_id": GUILD.to_string(),
        "author": user(XIAOMING, "xiaoming"),
        "member": { "roles": [], "nick": "小明", "deaf": false, "mute": false, "flags": 0 },
        "content": content,
        "timestamp": "2026-12-01T11:58:00.000000+00:00",
        "edited_timestamp": null,
        "tts": false,
        "mention_everyone": false,
        "mentions": [],
        "mention_roles": [],
        "attachments": [],
        "embeds": [],
        "pinned": false,
        "type": 0,
    });
    for (key, value) in more.as_object().unwrap() {
        message[key] = value.clone();
    }
    serde_json::from_value(message).unwrap()
}

fn entered(message: &Message) -> Inbound {
    inbound(message, Id::new(MAX), &guilds(), now(), offset()).unwrap()
}

fn said(text: &str) -> InNode {
    InNode::Node(Node::Text { text: text.into() })
}

#[test]
fn a_message_in_a_channel_is_its_groups() {
    let inbound = entered(&message(5_000, "大家好", json!({})));
    assert_eq!(inbound.chat.native_id, format!("channel:{GUILD}/{GENERAL}"));
    assert_eq!(inbound.chat.kind, ConversationKind::Group);
    assert_eq!(inbound.native_id, "5000");
    assert_eq!(inbound.sender.native_user_id, XIAOMING.to_string());
    // Guild nickname takes precedence over account username.
    assert_eq!(inbound.sender.name, "小明");
    assert_eq!(inbound.sender.role, Some(Role::Member));
    assert_eq!(
        inbound.at,
        Utc.with_ymd_and_hms(2026, 12, 1, 11, 58, 0).unwrap()
    );
    assert_eq!(inbound.nodes, [said("大家好")]);
    assert_eq!(
        DiscordChat::parse(&inbound.chat.native_id),
        Some(DiscordChat::Channel {
            guild: Id::new(GUILD),
            channel: Id::new(GENERAL),
        })
    );
}

#[test]
fn a_private_message_is_a_direct_chat_without_roles() {
    let message = message(
        5_001,
        "在吗",
        json!({ "channel_id": DM.to_string(), "guild_id": null, "member": null }),
    );
    let inbound = entered(&message);
    assert_eq!(inbound.chat.native_id, format!("dm:{DM}"));
    assert_eq!(inbound.chat.kind, ConversationKind::Direct);
    assert_eq!(inbound.sender.role, None);
    assert_eq!(inbound.sender.name, "xiaoming");
}

#[test]
fn the_owner_and_admins_have_their_roles() {
    let owner = message(5_002, "嗯", json!({ "author": user(OWNER, "boss") }));
    assert_eq!(entered(&owner).sender.role, Some(Role::Owner));
    let admin = message(
        5_003,
        "嗯",
        json!({ "member": { "roles": [ADMINS.to_string()], "deaf": false, "mute": false, "flags": 0 } }),
    );
    assert_eq!(entered(&admin).sender.role, Some(Role::Admin));
}

#[test]
fn mentions_are_of_people_of_max_and_of_everyone() {
    let mentions = json!([
        { "id": MAX.to_string(), "username": "max", "discriminator": "0", "avatar": null, "public_flags": 0 },
        { "id": OWNER.to_string(), "username": "boss", "discriminator": "0", "avatar": null, "public_flags": 0,
          "member": { "roles": [], "nick": "老板", "deaf": false, "mute": false, "flags": 0 } },
    ]);
    let content = format!(
        "<@{MAX}> 问 <@!{OWNER}>，<@&{ADMINS}> 看 <#{GENERAL}> <:pepe:42> <a:dance:43> @everyone"
    );
    let message = message(
        5_004,
        &content,
        json!({ "mentions": mentions, "mention_everyone": true }),
    );
    let inbound = entered(&message);
    assert_eq!(
        inbound.nodes,
        [
            InNode::MentionMe {
                display: "max".into()
            },
            said(" 问 "),
            InNode::Mention {
                user: OWNER.to_string(),
                display: "老板".into(),
            },
            said("，"),
            said("@管理"),
            said(" 看 "),
            said("#general"),
            said(" "),
            InNode::Node(Node::Emote(Emote {
                platform: Platform::Discord,
                id: "42".into(),
                name: Some("pepe".into()),
                animated: false,
            })),
            said(" "),
            InNode::Node(Node::Emote(Emote {
                platform: Platform::Discord,
                id: "43".into(),
                name: Some("dance".into()),
                animated: true,
            })),
            said(" "),
            InNode::Node(Node::Mention {
                target: MentionTarget::All,
                display: "everyone".into(),
            }),
        ]
    );
    assert!(inbound.mentions_me());
}

#[test]
fn max_s_role_is_max_and_an_unpinged_everyone_is_text() {
    let content = format!("<@&{MAX_ROLE}> @everyone 看看 <b>");
    let inbound = entered(&message(5_005, &content, json!({})));
    assert_eq!(
        inbound.nodes,
        [
            InNode::MentionMe {
                display: "Max".into()
            },
            said(" @everyone 看看 <b>"),
        ]
    );
}

#[test]
fn a_reply_quotes_its_message_by_id_with_what_it_shows() {
    let quoted = json!({
        "id": "4999", "channel_id": GENERAL.to_string(), "author": user(OWNER, "boss"),
        "content": format!("<@{XIAOMING}> 看这张"), "timestamp": "2026-12-01T11:50:00+00:00",
        "edited_timestamp": null, "tts": false, "mention_everyone": false, "mentions": [],
        "mention_roles": [], "embeds": [], "pinned": false, "type": 0,
        "attachments": [{ "id": "7", "filename": "cat.png", "size": 10, "url": "https://cdn.example/cat.png",
                          "proxy_url": "https://media.example/cat.png", "content_type": "image/png" }],
    });
    let message = message(
        5_006,
        "好看",
        json!({
            "type": 19,
            "message_reference": { "type": 0, "message_id": "4999", "channel_id": GENERAL.to_string() },
            "referenced_message": quoted,
        }),
    );
    assert_eq!(
        entered(&message).quote,
        Some(Quote {
            quote_id: Some("4999".into()),
            text: Some(" 看这张".into()),
            files: vec!["cat.png".into()],
        })
    );
}

#[test]
fn a_forward_is_a_line_and_what_it_forwards() {
    let message = message(
        5_007,
        "",
        json!({
            "message_reference": { "type": 1, "message_id": "4000", "channel_id": "9" },
            "message_snapshots": [{ "message": {
                "content": "别处的消息", "timestamp": "2026-11-30T00:00:00+00:00",
                "edited_timestamp": null, "mentions": [], "mention_roles": [], "embeds": [],
                "type": 0, "flags": 0,
                "attachments": [{ "id": "8", "filename": "a.pdf", "size": 2048,
                                  "url": "https://cdn.example/a.pdf", "proxy_url": "https://media.example/a.pdf" }],
            }}],
        }),
    );
    let inbound = entered(&message);
    assert_eq!(inbound.quote, None);
    assert_eq!(
        inbound.nodes,
        [
            said("[forward] "),
            said("别处的消息"),
            InNode::Node(Node::Media {
                media: Some(MediaRef::Remote("https://cdn.example/a.pdf".into())),
                meta: MediaMeta {
                    kind: MediaKind::File,
                    mime: None,
                    size: Some(2048),
                    name: Some("a.pdf".into()),
                    description: None,
                    spoiler: false,
                },
            }),
        ]
    );
}

#[test]
fn max_s_own_a_thread_s_and_notices_are_not_entered() {
    let guilds = guilds();
    let me = Id::new(MAX);
    let mine = message(5_008, "我说的", json!({ "author": user(MAX, "max") }));
    assert_eq!(
        inbound(&mine, me, &guilds, now(), offset()),
        Err(Skipped::Mine)
    );
    let threads = message(5_009, "子区里", json!({ "channel_id": THREAD.to_string() }));
    assert_eq!(
        inbound(&threads, me, &guilds, now(), offset()),
        Err(Skipped::NotAChannel)
    );
    let unknown = message(5_010, "别处", json!({ "channel_id": "777" }));
    assert_eq!(
        inbound(&unknown, me, &guilds, now(), offset()),
        Err(Skipped::NotAChannel)
    );
    let pinned = message(5_011, "", json!({ "type": 6 }));
    assert_eq!(
        inbound(&pinned, me, &guilds, now(), offset()),
        Err(Skipped::NotSaid)
    );
}

/// Verifies that non-edit `MESSAGE_UPDATE` events (e.g., link embed unfurls)
/// are skipped via `Skipped::NotEdited`, while real edits derive a stable ID
/// from `edited_timestamp`.
#[test]
fn an_edit_is_told_from_a_preview_by_its_edit_time() {
    let guilds = guilds();
    let me = Id::new(MAX);
    let preview = message(5_012, "看 https://example.com", json!({}));
    assert_eq!(
        edit(&preview, me, &guilds, now(), offset()),
        Err(Skipped::NotEdited)
    );
    let edited_at = "2026-12-01T12:05:00.000000+00:00";
    let edited = message(
        5_012,
        "看这个 https://example.com",
        json!({ "edited_timestamp": edited_at }),
    );
    let inbound = edit(&edited, me, &guilds, now(), offset()).unwrap();
    let at = Utc.with_ymd_and_hms(2026, 12, 1, 12, 5, 0).unwrap();
    assert_eq!(inbound.native_id, format!("5012@{}", at.timestamp_micros()));
    assert_eq!(inbound.at, at);
    assert_eq!(
        inbound.event,
        Some(InEvent::Edit {
            target: "5012".into()
        })
    );
    assert_eq!(inbound.nodes, [text("看这个 https://example.com")]);
}

#[test]
fn timestamps_code_blocks_and_forwarded_mentions() {
    // 2026-12-06 08:00:00 UTC = 2026-12-06 周日 16:00 (+08:00).
    let ts = Utc
        .with_ymd_and_hms(2026, 12, 6, 8, 0, 0)
        .unwrap()
        .timestamp();
    let content =
        format!("开会 <t:{ts}:R> (<t:{ts}:t>) `<@{MAX}> @everyone`\n```\n<@{MAX}> <t:{ts}:f>\n```");
    let inbound = entered(&message(
        5_013,
        &content,
        json!({ "mention_everyone": true }),
    ));
    assert!(!inbound.mentions_me());
    assert_eq!(
        inbound.nodes,
        [
            said("开会 "),
            said("2026-12-06 周日 16:00"),
            said(" ("),
            said("16:00"),
            said(") "),
            said(&format!("`<@{MAX}> @everyone`")),
            said("\n"),
            said(&format!("```\n<@{MAX}> <t:{ts}:f>\n```")),
        ]
    );

    let forwarded = entered(&message(
        5_014,
        "",
        json!({
            "message_reference": { "type": 1, "message_id": "4001", "channel_id": "9" },
            "message_snapshots": [{ "message": {
                "content": format!("<@{MAX}> <@&{MAX_ROLE}> 旧消息"),
                "timestamp": "2026-11-30T00:00:00+00:00",
                "edited_timestamp": null,
                "mentions": [{ "id": MAX.to_string(), "username": "max", "discriminator": "0", "avatar": null, "public_flags": 0 }],
                "mention_roles": [],
                "embeds": [],
                "attachments": [],
                "type": 0,
                "flags": 0,
            }}],
        }),
    ));
    assert!(!forwarded.mentions_me());
    assert_eq!(
        forwarded.nodes,
        [
            said("[forward] "),
            said("@max"),
            said(" "),
            said("@Max"),
            said(" 旧消息")
        ]
    );
}

#[test]
fn code_ends_where_discord_ends_it() {
    let mentions = json!([{ "id": MAX.to_string(), "username": "max", "discriminator": "0", "avatar": null, "public_flags": 0 }]);
    // Single-line fenced blocks close on the same line; unclosed fences are literal text.
    for content in [
        format!("```ls```\n<@{MAX}> 看看"),
        format!("```\n<@{MAX}> 看看"),
    ] {
        let inbound = entered(&message(5_015, &content, json!({ "mentions": mentions })));
        assert!(inbound.mentions_me(), "{content}");
    }
    // Backslash escapes suppress markup tags and backticks alike.
    let escaped = entered(&message(5_016, &format!("\\<@{MAX}> 这样写"), json!({})));
    assert!(!escaped.mentions_me());
    assert_eq!(escaped.nodes, [said(&format!("\\<@{MAX}> 这样写"))]);
    let content = format!("\\`<@{MAX}> 看看\\`");
    let pinged = entered(&message(5_017, &content, json!({ "mentions": mentions })));
    assert!(pinged.mentions_me());
}

#[test]
fn rich_embed_fields_and_polls_are_kept() {
    let alert = entered(&message(
        5_015,
        "",
        json!({
            "embeds": [
                {
                    "type": "rich",
                    "author": { "name": "Alertmanager" },
                    "title": "[FIRING] DiskFull",
                    "fields": [
                        { "name": "Host", "value": "tank", "inline": true },
                        { "name": "Usage", "value": "94%", "inline": true }
                    ]
                },
                {
                    "type": "rich",
                    "fields": [
                        { "name": "TPS", "value": "19.8", "inline": true }
                    ]
                }
            ]
        }),
    ));
    assert_eq!(
        alert.nodes,
        [
            InNode::Node(Node::Card(Card {
                tag: Some("Alertmanager".into()),
                title: Some("[FIRING] DiskFull".into()),
                subtitle: None,
                url: None,
            })),
            said("\nHost: tank\nUsage: 94%"),
            said("\nTPS: 19.8"),
        ]
    );

    let poll = entered(&message(
        5_016,
        "",
        json!({
            "poll": {
                "question": { "text": "晚饭吃啥" },
                "answers": [
                    { "answer_id": 1, "poll_media": { "text": "火锅", "emoji": { "name": "🍲" } } },
                    { "answer_id": 2, "poll_media": { "text": "烧烤" } }
                ],
                "allow_multiselect": true,
                "layout_type": 1
            }
        }),
    ));
    assert_eq!(
        poll.nodes,
        [said("[poll] 晚饭吃啥（多选）\n- 🍲 火锅\n- 烧烤")]
    );
}
