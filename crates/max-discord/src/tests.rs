use axum::Router;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use max::source::Said;
use serde_json::json;

use super::*;

fn me() -> Bot {
    Bot {
        id: "900".into(),
        name: "maxx".into(),
    }
}

fn guilds() -> Guilds {
    let guilds = Guilds::default();
    let guild = json!({
        "id": "10", "name": "测试服", "owner_id": "1",
        "roles": [
            { "id": "20", "name": "管理", "permissions": "8" },
            { "id": "21", "name": "maxx", "permissions": "0", "tags": { "bot_id": "900" } }
        ],
        "channels": [{ "id": "30", "name": "闲聊", "type": 0 }],
        "threads": []
    });
    guilds.apply("GUILD_CREATE", &guild, "900");
    guilds
}

fn channel() -> Source {
    Source {
        id: "dc-c-30".into(),
        sandbox: 1,
        platform: Platform::Discord,
        direct: false,
        native_id: "30".into(),
        scope: json!({ "guild_id": "10", "channel_id": "30" }),
        title: None,
    }
}

#[test]
fn a_message_is_what_the_ledger_records() {
    let d = json!({
        "id": "500", "channel_id": "30", "guild_id": "10", "type": 19,
        "author": { "id": "2", "username": "xiaoming", "global_name": "小明" },
        "member": { "nick": "明", "roles": ["20"] },
        "content": "<@&21> 看 <@3> 和 <#30> <:pepe:77> @everyone",
        "mention_everyone": true,
        "mentions": [{ "id": "3", "username": "xiaohong", "member": { "nick": "小红" } }],
        "attachments": [{
            "id": "1", "filename": "a.png", "content_type": "image/png", "size": 5,
            "url": "https://cdn.discordapp.com/attachments/30/1/a.png"
        }],
        "sticker_items": [{ "id": "88", "name": "wave", "format_type": 1 }],
        "message_reference": { "type": 0, "message_id": "499" },
        "referenced_message": { "author": { "id": "900" } },
        "timestamp": "2026-12-01T10:00:00+00:00"
    });
    let got = gateway::inbound("MESSAGE_CREATE", &d, &me(), &guilds());
    let [got] = got.as_slice() else {
        panic!("one event: {got:?}")
    };
    assert_eq!(got.chat.title.as_deref(), Some("测试服 #闲聊"));
    assert_eq!(
        got.chat.scope,
        json!({ "guild_id": "10", "channel_id": "30" })
    );
    assert_eq!(got.sender.name, "明");
    assert_eq!(got.sender.role, Some(max_wire::Role::Admin));
    assert!(got.addressed);
    let mention = |id: &str, name: &str| Said::Mention {
        native_id: id.into(),
        name: name.into(),
    };
    assert_eq!(
        got.said,
        [
            mention("900", "maxx"),
            Said::Text(" 看 ".into()),
            mention("3", "小红"),
            Said::Text(" 和 #闲聊 :pepe: ".into()),
            Said::All,
        ]
    );
    assert_eq!(got.target.as_deref(), Some("499"));
    assert_eq!(got.native_id.as_deref(), Some("500"));
    let kinds: Vec<_> = got.files.iter().map(|file| file.kind).collect();
    assert_eq!(
        kinds,
        [max_wire::MediaKind::Image, max_wire::MediaKind::Sticker]
    );
    assert_eq!(got.raw, d);
}

/// A message laid out with components has its text in their text
/// displays, a container's included.
#[test]
fn a_components_message_keeps_its_text() {
    let d = json!({
        "id": "502", "channel_id": "30", "guild_id": "10", "type": 0, "flags": 32768,
        "author": { "id": "2", "username": "xiaoming" }, "content": "",
        "components": [
            { "type": 10, "content": "## 投票" },
            { "type": 17, "components": [
                { "type": 10, "content": "选一个" },
                { "type": 1, "components": [{ "type": 2, "label": "A", "custom_id": "a" }] }
            ] }
        ]
    });
    let [got] = &gateway::inbound("MESSAGE_CREATE", &d, &me(), &guilds())[..] else {
        panic!("one event")
    };
    assert_eq!(got.said, [Said::Text("## 投票\n选一个".into())]);
}

#[test]
fn the_bots_own_messages_echo_without_self_addressing_or_its_own_sends() {
    let (me, guilds) = (me(), guilds());
    let mine = json!({
        "id": "501", "channel_id": "30", "type": 0,
        "author": { "id": "900", "username": "maxx" }, "content": "hi"
    });
    let [echo] = &gateway::inbound("MESSAGE_CREATE", &mine, &me, &guilds)[..] else {
        panic!("bot's own message echoes for native sends and deduplicates on REST sends")
    };
    assert!(!echo.addressed, "own DM echo never addresses the bot");
    // Every part of a send of max's own, the first too: max records it
    // whole from its answer.
    for nonce in ["62f1a0.0", "62f1a0.1"] {
        let part = json!({
            "id": "502", "channel_id": "30", "guild_id": "10", "type": 0,
            "nonce": nonce,
            "author": { "id": "900", "username": "maxx" }, "content": "part"
        });
        assert!(
            gateway::inbound("MESSAGE_CREATE", &part, &me, &guilds).is_empty(),
            "{nonce}"
        );
    }
    // A native call's own nonce isn't max's.
    let native = json!({
        "id": "503", "channel_id": "30", "guild_id": "10", "type": 0,
        "nonce": "1234567890",
        "author": { "id": "900", "username": "maxx" }, "content": "native"
    });
    assert_eq!(
        gateway::inbound("MESSAGE_CREATE", &native, &me, &guilds).len(),
        1
    );
    let mine = json!({ "user_id": "900", "channel_id": "30", "guild_id": "10",
        "message_id": "500", "emoji": { "name": "👍" } });
    assert!(gateway::inbound("MESSAGE_REACTION_ADD", &mine, &me, &guilds).is_empty());

    let gone = json!({ "id": "500", "channel_id": "30", "guild_id": "10" });
    let [gone] = &gateway::inbound("MESSAGE_DELETE", &gone, &me, &guilds)[..] else {
        panic!("one event")
    };
    assert_eq!(gone.kind, Kind::Delete);
    assert_eq!(
        gone.native_id.as_deref(),
        Some("500#recall"),
        "as a recall through max is"
    );
    assert!(
        gone.sender.native_id.is_empty(),
        "who deleted it isn't told"
    );
}

#[test]
fn native_calls_stay_in_their_channel() {
    let source = channel();
    let post = Method::POST;
    let patch = Method::PATCH;
    assert!(allowed(&source, &post, "/channels/30/messages", b""));
    assert!(allowed(
        &source,
        &Method::DELETE,
        "/channels/30/messages/5",
        b""
    ));
    let timeout = br#"{"communication_disabled_until":"2026-12-02T00:00:00Z"}"#;
    assert!(allowed(&source, &patch, "/guilds/10/members/2", timeout));
    assert!(allowed(&source, &Method::GET, "/guilds/10/emojis", b""));
    assert!(allowed(&source, &Method::GET, "/guilds/10/stickers", b""));
    for (method, path, body) in [
        (&post, "/channels/31/messages", &b""[..]),
        (&post, "/channels/30/../31/messages", b""),
        (&Method::GET, "/channels/30/messages", b""),
        (&patch, "/guilds/10/members/2", br#"{"roles":["20"]}"#),
        (&patch, "/guilds/11/members/2", timeout),
        (&Method::GET, "/guilds/11/emojis", b""),
        (&Method::GET, "/guilds/10/members", b""),
        (&post, "/guilds/10/emojis", b""),
        (&post, "/interactions/1/token/callback", b""),
    ] {
        assert!(!allowed(&source, method, path, body), "{method} {path}");
    }
}

/// A resume brings no `GUILD_CREATE`: the guilds read over REST before
/// it are what a mention of the bot's role and the owner are known by.
#[tokio::test]
async fn a_resume_knows_the_guilds_it_read() {
    let authorized = |headers: &HeaderMap| headers["authorization"] == "Bot TOKEN";
    let answer = move |value: Value| {
        move |headers: HeaderMap| async move {
            assert!(authorized(&headers));
            axum::Json(value)
        }
    };
    let discord = Router::new()
        .route("/users/@me/guilds", get(answer(json!([{ "id": "10" }]))))
        .route(
            "/guilds/10",
            get(answer(json!({
                "id": "10", "name": "测试服", "owner_id": "1",
                "roles": [
                    { "id": "20", "name": "管理", "permissions": "8" },
                    { "id": "21", "name": "maxx", "permissions": "0", "tags": { "bot_id": "900" } }
                ]
            }))),
        )
        .route(
            "/guilds/10/channels",
            get(answer(json!([{ "id": "30", "name": "闲聊", "type": 0 }]))),
        )
        .route(
            "/guilds/10/threads/active",
            get(answer(json!({ "threads": [], "members": [] }))),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let mut scope = Scope::new();
    scope.spawn(move |_| async move { axum::serve(listener, discord).await.unwrap() });
    let reader = Listener {
        me: me(),
        guilds: Arc::default(),
        http: reqwest::Client::new(),
        api,
    };
    reader.read_guilds("TOKEN").await;

    let d = json!({
        "id": "500", "channel_id": "30", "guild_id": "10", "type": 0,
        "author": { "id": "1", "username": "laowang" },
        "member": { "roles": [] },
        "content": "<@&21> 在吗 <@&20>",
        "mentions": [],
        "timestamp": "2026-12-01T10:00:00+00:00"
    });
    let got = gateway::inbound("MESSAGE_CREATE", &d, &me(), &reader.guilds);
    let [got] = got.as_slice() else {
        panic!("one event: {got:?}")
    };
    assert!(got.addressed);
    assert_eq!(got.sender.role, Some(max_wire::Role::Owner));
    assert_eq!(got.chat.title.as_deref(), Some("测试服 #闲聊"));
    assert_eq!(
        got.said,
        [
            Said::Mention {
                native_id: "900".into(),
                name: "maxx".into()
            },
            Said::Text(" 在吗 @管理".into()),
        ]
    );
}

#[tokio::test]
async fn a_click_is_acknowledged_and_recorded() {
    let d = json!({
        "id": "700", "token": "TOKEN", "type": 3, "channel_id": "30", "guild_id": "10",
        "member": { "user": { "id": "2", "username": "xiaoming" }, "roles": [] },
        "message": { "id": "600" },
        "data": { "custom_id": "pick:1", "component_type": 2 }
    });
    let got = gateway::inbound("INTERACTION_CREATE", &d, &me(), &guilds());
    let [click] = got.as_slice() else {
        panic!("one event")
    };
    assert_eq!(click.kind, Kind::Other);
    assert_eq!(click.target.as_deref(), Some("600"));
    assert_eq!(click.said, [Said::Text("pick:1".into())]);

    let (said, mut heard) = tokio::sync::mpsc::unbounded_channel();
    let discord = Router::new().route(
        "/interactions/700/TOKEN/callback",
        post(move |body: axum::Json<Value>| async move {
            let _ = said.send(body.0);
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let mut scope = Scope::new();
    scope.spawn(move |_| async move { axum::serve(listener, discord).await.unwrap() });
    let url = format!("{api}/interactions/700/TOKEN/callback");
    acknowledge(reqwest::Client::new(), url).await;
    assert_eq!(
        heard.recv().await,
        Some(json!({ "type": DEFERRED_UPDATE_MESSAGE }))
    );
}

#[test]
fn long_text_is_split_at_lines_and_keeps_its_code_blocks() {
    let text = format!("intro\n```rust\n{}```\nend", "let x = 1;\n".repeat(30));
    let parts = split(&text, 120);
    assert!(parts.len() > 1);
    for part in &parts {
        assert!(part.chars().count() <= 120, "{part}");
        assert_eq!(part.matches("```").count() % 2, 0, "{part}");
    }
    let joined: String = parts.concat().replace("``````rust\n", "");
    assert_eq!(joined.replace('\n', ""), text.replace('\n', ""));
    assert_eq!(split(&"字".repeat(5), 2), ["字字", "字字", "字"]);
}
