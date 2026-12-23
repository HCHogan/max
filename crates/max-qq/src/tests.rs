use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::routing::{get, post};
use max::source::{Quoted, Speaker};
use serde_json::json;

use super::*;

fn me() -> Bot {
    Bot {
        id: "BOT".into(),
        name: "maxx".into(),
    }
}

fn group(native_id: &str) -> Source {
    Source {
        id: format!("qq-g-{native_id}"),
        sandbox: 1,
        platform: Platform::Qq,
        direct: false,
        native_id: native_id.into(),
        scope: json!({ "group_openid": native_id }),
        title: None,
    }
}

#[test]
fn a_group_message_is_what_the_ledger_records() {
    let data = json!({
        "id": "ROBOT1.0_MSG1",
        "group_openid": "GROUP1",
        "author": { "member_openid": "XIAOMING", "username": "小明", "member_role": "admin" },
        "content": "<@BOT> 看<@XIAOHONG>这个<faceType=1,faceId=\"306\",ext=\"eyJ0ZXh0IjogIueJm+awlOWGsuWkqSJ9\"> a<b <@all>",
        "timestamp": "2026-10-29T10:00:00+08:00",
        "mentions": [
            { "id": "BOT", "username": "maxx", "bot": true, "is_you": true },
            { "member_openid": "XIAOHONG", "username": "小红" }
        ],
        "attachments": [{
            "content_type": "image/png", "url": "https://example.com/a.png",
            "filename": "a.png", "size": 1024, "width": 10, "height": 10
        }],
        "message_scene": { "source": "default", "ext": ["msg_idx=IDX9", "ref_msg_idx=IDX8"] },
        "msg_elements": [{ "msg_idx": "IDX8", "message_type": 103, "content": "早" }]
    });
    let kind = "GROUP_MESSAGE_CREATE";
    let mut dispatch = qqbot::Dispatch {
        kind: kind.into(),
        id: None,
        seq: Some(7),
        event: qqbot::Event::parse(kind, &data),
        data: data.clone(),
    };
    let got = inbound::inbound(&mut dispatch, &me(), Utc::now()).unwrap();
    assert_eq!(got.chat.native_id, "GROUP1");
    assert_eq!(got.chat.scope, json!({ "group_openid": "GROUP1" }));
    assert_eq!(
        got.sender,
        Speaker {
            native_id: "XIAOMING".into(),
            name: "小明".into(),
            role: Some(max_wire::Role::Admin),
        }
    );
    assert!(got.addressed, "it mentions the bot");
    let mention = |id: &str, name: &str| Said::Mention {
        native_id: id.into(),
        name: name.into(),
    };
    assert_eq!(
        got.said,
        [
            mention("BOT", "maxx"),
            Said::Text(" 看".into()),
            mention("XIAOHONG", "小红"),
            Said::Text("这个".into()),
            Said::Text("[牛气冲天]".into()),
            Said::Text(" a<b ".into()),
            Said::All,
        ]
    );
    assert_eq!(got.native_id.as_deref(), Some("ROBOT1.0_MSG1"));
    assert_eq!(got.quote_id.as_deref(), Some("IDX9"));
    assert_eq!(got.target.as_deref(), Some("IDX8"));
    let quoted = |text: &str, files: &[&str]| Quoted {
        text: text.into(),
        files: files.iter().map(|&name| name.to_owned()).collect(),
    };
    assert_eq!(got.quoted, Some(quoted("早", &[])));
    assert_eq!(got.files.len(), 1);
    assert_eq!(got.files[0].url, "https://example.com/a.png");
    assert_eq!(got.at.to_rfc3339(), "2026-10-29T02:00:00+00:00");
    assert_eq!(got.raw, data);

    // A quoted message that quotes another comes as a dump, under an id
    // made for it: its own text and files are what it shows.
    let mut nested = data;
    nested["message_scene"]["ext"] = json!(["msg_idx=IDX10", "ref_msg_idx=TMP_1"]);
    nested["msg_elements"] = json!([{ "content": "=== 消息 1 ===\n[消息内容] <@BOT> 这张呢\n[消息类型] 引用消息\n[附件1] 类型:图片 文件名:b.png 尺寸:10x10\n[关联消息]\n--- 第1条 ---\n    [消息内容] 早\n    [附件1] 类型:图片 文件名:c.png 尺寸:10x10" }]);
    let mut dispatch = qqbot::Dispatch {
        event: qqbot::Event::parse(kind, &nested),
        data: nested,
        ..dispatch
    };
    let got = inbound::inbound(&mut dispatch, &me(), Utc::now()).unwrap();
    assert_eq!(got.quoted, Some(quoted("这张呢", &["b.png"])));
}

fn said(data: &serde_json::Value) -> Vec<Said> {
    let kind = "GROUP_MESSAGE_CREATE";
    let mut dispatch = qqbot::Dispatch {
        kind: kind.into(),
        id: None,
        seq: Some(7),
        event: qqbot::Event::parse(kind, data),
        data: data.clone(),
    };
    inbound::inbound(&mut dispatch, &me(), Utc::now())
        .unwrap()
        .said
}

/// QQ writes a forward's and a card's own text in `content`: each is said
/// once, as its line.
#[test]
fn a_forward_and_a_card_are_said_once() {
    let forward = json!({
        "id": "ROBOT1.0_FWD1",
        "group_openid": "GROUP1",
        "author": { "member_openid": "XIAOMING", "username": "小明" },
        "content": "[群聊的聊天记录]\n=== 消息 1 ===\n[消息内容] 早\n[发送者] 小红\n\n=== 消息 2 ===\n[消息内容] 午饭吃啥\n[发送者] 小刚\n",
        "message_type": 102
    });
    assert_eq!(
        said(&forward),
        [Said::Text(
            "[群聊的聊天记录]\n小红: 早\n小刚: 午饭吃啥".into()
        )]
    );
    let card = json!({
        "id": "ROBOT1.0_CARD1",
        "group_openid": "GROUP1",
        "author": { "member_openid": "XIAOMING", "username": "小明" },
        "content": "[卡片] 小程序\n摘要: [QQ小程序]教你看懂 Rust 异步\ntitle: 教你看懂 Rust 异步",
        "message_type": 3,
        "ark_data": {
            "ark_name": "miniapp", "ark_type": "小程序",
            "prompt": "[QQ小程序]教你看懂 Rust 异步",
            "fields": { "title": "教你看懂 Rust 异步", "source": "哔哩哔哩" }
        }
    });
    assert_eq!(
        said(&card),
        [Said::Text("[卡片] 教你看懂 Rust 异步".into())]
    );
}

#[test]
fn a_full_window_refuses_with_how_long_to_wait() {
    let mut window = Window::default();
    let start = Instant::now();
    for n in 0..CHAT_RATE {
        let at = start + Duration::from_secs(u64::try_from(n).unwrap());
        assert_eq!(window.take("G1", at), Ok(()));
    }
    let now = start + Duration::from_secs(30);
    assert_eq!(window.take("G1", now), Err(Duration::from_secs(30)));
    assert_eq!(window.take("G2", now), Ok(()), "another chat has its own");
    assert_eq!(window.take("G1", start + MINUTE), Ok(()));
}

#[test]
fn native_calls_stay_in_their_chat() {
    let source = group("G1");
    assert!(allowed(&source, "/v2/groups/G1/messages"));
    assert!(allowed(&source, "/v2/groups/G1/files"));
    assert!(allowed(&source, "/v2/groups/G1/messages/ROBOT1.0_a-B.c!!"));
    for path in [
        "/v2/groups/G2/messages",
        "/v2/groups/G1",
        "/v2/groups/G1/",
        "/v2/groups/G1/../G2/messages",
        "/v2/groups/G1/%2e%2e/G2/messages",
        "/v2/groups/G1/..\\G2\\messages",
        "/v2/groups/G1/x#/../../G2",
        "/v2/users/G1/messages",
        "/users/@me",
    ] {
        assert!(!allowed(&source, path), "{path}");
    }
}

#[tokio::test]
async fn a_native_call_passes_through_within_its_chat() {
    let qq = Router::new()
        .route(
            "/token",
            post(|| async { axum::Json(json!({ "access_token": "T", "expires_in": "7200" })) }),
        )
        .route(
            "/users/@me",
            get(|| async { axum::Json(json!({ "id": "BOT", "username": "maxx" })) }),
        )
        .route(
            "/v2/groups/G1/messages",
            post(|headers: HeaderMap| async move {
                assert_eq!(headers[header::AUTHORIZATION], "QQBot T");
                axum::Json(json!({ "id": "SENT1", "ext_info": { "ref_idx": "REF1" } }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut scope = max::scope::Scope::new();
    scope.spawn(move |_| async move { axum::serve(listener, qq).await.unwrap() });
    let credentials = qqbot::Credentials {
        app_id: "APP".into(),
        secret: "SECRET".into(),
    };
    let client = qqbot::Client::with_urls(credentials, &base, format!("{base}/token")).unwrap();
    let qq = Qq::at(client, &base).await.unwrap();

    let call = |path: &str| NativeCall {
        method: Method::POST,
        path: path.into(),
        headers: HeaderMap::from_iter([(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )]),
        body: Bytes::from(r#"{"msg_type":2,"markdown":{"content":"**hi**"},"keyboard":{}}"#),
    };
    let source = group("G1");
    let answer = qq
        .native(&source, call("/v2/groups/G1/messages"))
        .await
        .unwrap();
    assert_eq!(answer.status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&answer.body).unwrap();
    assert_eq!(body["id"], "SENT1");

    let refused = qq.native(&source, call("/v2/groups/G2/messages")).await;
    assert_eq!(refused.unwrap_err().code, max_wire::ErrorCode::Forbidden);
}
