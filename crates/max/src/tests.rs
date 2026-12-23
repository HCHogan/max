//! The host's routes and gateway path against a platform that only records:
//! what a sandbox sends is in the chat and in the ledger as one event, a
//! chat's events are written in the order they came whatever their files
//! take, and a gateway resumes from what is written.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode};
use chrono::Utc;
use max_db::Db;
use max_db::sandboxes::{self, Source};
use max_wire::{Event, Kind, Limits, MediaKind, Platform, Posted, Role};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{Notify, watch};
use tokio_util::sync::CancellationToken;

use crate::failure::Failure;
use crate::http::{Waited, serve};
use crate::hub::Hub;
use crate::ingest::{self, Inbox};
use crate::scope::Scope;
use crate::source::{
    Adapter, Answer, Bot, Chat, Inbound, NativeAnswer, NativeCall, Outgoing, Quoted, Remote, Said,
    Sent, Speaker,
};
use crate::store::Store;

/// A QQ that keeps what it is asked to send.
#[derive(Default)]
struct Recording {
    me: Bot,
    sent: Mutex<Vec<Outgoing>>,
    next: AtomicU64,
}

impl Default for Bot {
    fn default() -> Self {
        Self {
            id: "BOT_OPENID".into(),
            name: "Max".into(),
        }
    }
}

impl Adapter for Recording {
    fn platform(&self) -> Platform {
        Platform::Qq
    }

    fn me(&self) -> &Bot {
        &self.me
    }

    fn limits(&self, _: bool) -> Limits {
        Limits {
            recall_minutes: Some(2),
            edit: false,
            reactions: false,
            silent: false,
            typing: false,
        }
    }

    fn listen(&self, _: Inbox, stop: CancellationToken) -> Answer<'static, color_eyre::Result<()>> {
        Box::pin(async move {
            stop.cancelled().await;
            Ok(())
        })
    }

    fn send<'a>(&'a self, _: &'a Source, message: Outgoing) -> Answer<'a, Result<Sent, Failure>> {
        Box::pin(async move {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            self.sent.lock().unwrap().push(message);
            Ok(Sent {
                native_id: format!("SENT_{n}"),
                quote_id: Some(format!("REFIDX_{n}")),
                at: Utc::now(),
                raw: json!({ "id": format!("SENT_{n}"), "ext_info": { "ref_idx": format!("REFIDX_{n}") } }),
            })
        })
    }

    fn edit<'a>(
        &'a self,
        _: &'a Source,
        _: &'a Event,
        _: Vec<Said>,
    ) -> Answer<'a, Result<Option<String>, Failure>> {
        Box::pin(async { Err(Failure::unsupported("QQ has no edits")) })
    }

    fn recall<'a>(&'a self, _: &'a Source, _: &'a Event) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async { Ok(()) })
    }

    fn react<'a>(
        &'a self,
        _: &'a Source,
        _: &'a Event,
        _: &'a str,
    ) -> Answer<'a, Result<(), Failure>> {
        Box::pin(async { Err(Failure::unsupported("QQ has no reactions")) })
    }

    fn typing<'a>(&'a self, _: &'a Source) -> Answer<'a, ()> {
        Box::pin(async {})
    }

    fn native<'a>(
        &'a self,
        source: &'a Source,
        call: NativeCall,
    ) -> Answer<'a, Result<NativeAnswer, Failure>> {
        Box::pin(async move {
            let own = format!("/v2/groups/{}/", source.native_id);
            if !call.path.starts_with(&own) {
                return Err(Failure::forbidden("another chat's"));
            }
            Ok(NativeAnswer {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from_static(br#"{"id":"NATIVE_1"}"#),
            })
        })
    }
}

fn member(native_id: &str, name: &str) -> Speaker {
    Speaker {
        native_id: native_id.into(),
        name: name.into(),
        role: Some(Role::Member),
    }
}

fn chat() -> Chat {
    Chat {
        native_id: "G_TEST".into(),
        direct: false,
        scope: json!({ "group_openid": "G_TEST" }),
        title: Some("测试群".into()),
    }
}

fn said(source: &Source, speaker: &Speaker, text: &str) -> Inbound {
    let _ = source;
    Inbound {
        chat: chat(),
        at: Utc::now(),
        kind: Kind::Message,
        sender: speaker.clone(),
        addressed: true,
        target: None,
        quoted: None,
        said: vec![Said::Text(text.into())],
        files: Vec::new(),
        native_id: None,
        quote_id: None,
        raw: json!({}),
    }
}

struct Harness {
    hub: Arc<Hub>,
    source: Source,
    socket: PathBuf,
    inbox: Inbox,
    platform: Arc<Recording>,
    scope: Scope,
    dir: PathBuf,
}

/// A host with one bound group, `qq-g-G_TEST`, serving at a socket where
/// every caller is that group's sandbox, and fetching `files.test` from
/// `files`.
async fn harness(pool: &SqlitePool, files: Option<std::net::SocketAddr>) -> Harness {
    let db = Db::from_pool(pool).await;
    let dir = std::env::temp_dir().join(format!("max-host-{:016x}", rand::random::<u64>()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut conn = db.write().await.unwrap();
    let sandbox = sandboxes::create(&mut conn).await.unwrap();
    let source = Source {
        id: "qq-g-G_TEST".into(),
        sandbox,
        platform: Platform::Qq,
        direct: false,
        native_id: "G_TEST".into(),
        scope: json!({ "group_openid": "G_TEST" }),
        title: Some("测试群".into()),
    };
    sandboxes::bind(&mut conn, &source).await.unwrap();
    drop(conn);
    let mut fetching = crate::fetch::builder().no_proxy();
    if let Some(files) = files {
        fetching = fetching.resolve("files.test", files);
    }
    let platform = Arc::new(Recording::default());
    let adapter: Arc<dyn Adapter> = Arc::clone(&platform) as Arc<dyn Adapter>;
    let hub = Arc::new(Hub {
        db,
        store: Store::open(&dir.join("media")).await.unwrap(),
        fetch: fetching.build().unwrap(),
        adapters: HashMap::from([(Platform::Qq, adapter)]),
        owners: [(Platform::Qq, "U_OWNER".to_owned())].into(),
        direct: Default::default(),
        offset: chrono::FixedOffset::east_opt(8 * 3600).unwrap(),
        models: Vec::new(),
        job: None,
        apis: Vec::new(),
        prices: HashMap::new(),
        vms: None,
        codes: crate::host::Codes::default(),
        head: watch::Sender::new(0),
        typed: Mutex::default(),
        mine: Mutex::default(),
    });
    let mut scope = Scope::new();
    let inbox = ingest::start(&hub, &[Platform::Qq], &mut scope)
        .remove(&Platform::Qq)
        .unwrap();
    let socket = dir.join("max.sock");
    let app = crate::app(&hub, Default::default(), Default::default(), &mut scope);
    let whose: crate::http::Whose = Arc::new(move |_| Box::pin(async move { Some(sandbox) }));
    let listener = Waited::new(UnixListener::bind(&socket).unwrap(), whose);
    scope.spawn(move |stop| serve(listener, app, stop));
    Harness {
        hub,
        source,
        socket,
        inbox,
        platform,
        scope,
        dir,
    }
}

impl Harness {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, HeaderMap, Value) {
        let body = body.map(|body| body.to_string()).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: max\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let mut stream = UnixStream::connect(&self.socket).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        let (head, body) = reply.split_once("\r\n\r\n").unwrap();
        let mut lines = head.lines();
        let status = lines
            .next()
            .unwrap()
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = HeaderMap::new();
        for line in lines {
            let (name, value) = line.split_once(": ").unwrap();
            let name: axum::http::HeaderName = name.parse().unwrap();
            headers.insert(name, value.parse().unwrap());
        }
        let body = serde_json::from_str(body).unwrap_or(Value::Null);
        (status, headers, body)
    }

    async fn events(&self) -> Vec<Event> {
        let (_, _, page) = self.call("GET", "/events?limit=500", None).await;
        serde_json::from_value(page["events"].clone()).unwrap()
    }

    /// Waits until the ledger's newest event is at least `id`.
    async fn written(&self, id: i64) {
        let mut head = self.hub.head.subscribe();
        head.wait_for(|head| *head >= id).await.unwrap();
    }

    async fn close(self) {
        self.scope.close(Duration::from_secs(5)).await;
        let _ = std::fs::remove_dir_all(self.dir);
    }
}

/// A message a sandbox sends goes to the chat with its mentions written as
/// the platform's, and is in the ledger as the event the call answers
/// with; a reply carries the event it replies to.
#[sqlx::test(migrations = false)]
async fn a_message_sent_is_in_the_chat_and_the_ledger(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    let heard = Inbound {
        said: vec![
            Said::Text("问一下 ".into()),
            Said::Mention {
                native_id: "BOT_OPENID".into(),
                name: "Max".into(),
            },
        ],
        native_id: Some("IN_1".into()),
        ..said(&host.source, &member("U_XM", "小明"), "")
    };
    host.inbox.push(heard, Some(1));
    host.written(1).await;
    let events = host.events().await;
    let [asked] = events.as_slice() else {
        panic!("{events:?}")
    };
    let max = *asked.mentions.keys().next().unwrap();
    assert_eq!(asked.text, format!("问一下 <@{max}>"));
    let xm = asked.sender.principal;

    let body = json!({ "text": format!("<@{xm}> 好的，`<@{xm}>` 不算"), "reply_to": asked.id });
    let (status, _, posted) = host
        .call("POST", "/sources/qq-g-G_TEST/messages", Some(body))
        .await;
    assert_eq!(status, 200, "{posted}");
    let posted: Posted = serde_json::from_value(posted).unwrap();
    assert_eq!(posted.native_id, "SENT_0");
    let sent = host.platform.sent.lock().unwrap().pop().unwrap();
    assert_eq!(
        sent.pieces,
        [
            Said::Mention {
                native_id: "U_XM".into(),
                name: "小明".into(),
            },
            Said::Text(" 好的，`<@".to_owned() + &xm.to_string() + ">` 不算")
        ]
    );
    assert_eq!(sent.reply_to.map(|event| event.id), Some(asked.id));
    let events = host.events().await;
    let reply = events.last().unwrap();
    assert_eq!(reply.id, posted.id);
    assert_eq!(
        (reply.target, reply.sender.principal),
        (Some(asked.id), max)
    );
    assert_eq!(reply.mentions.get(&xm).map(String::as_str), Some("小明"));
    assert_eq!(reply.native_id.as_deref(), Some("SENT_0"));

    let (status, _, refused) = host
        .call(
            "POST",
            "/sources/qq-g-OTHER/messages",
            Some(json!({ "text": "x" })),
        )
        .await;
    assert_eq!(
        (status, refused["error"]["code"].as_str()),
        (404, Some("not_found"))
    );
    host.close().await;
}

/// A quote by an id the ledger doesn't have is of the newest message that
/// shows the same; one of the bot's own addresses it without a mention, and
/// one that isn't found says what it shows.
#[sqlx::test(migrations = false)]
async fn a_quote_by_an_unknown_id_is_found_by_what_it_shows(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    let body = json!({ "text": "**早饭**吃面，<@all> 呢" });
    let (status, _, posted) = host
        .call("POST", "/sources/qq-g-G_TEST/messages", Some(body))
        .await;
    assert_eq!(status, 200, "{posted}");
    let picture = |native: &str| Inbound {
        // Fetched from nowhere: the ledger keeps its name all the same.
        files: vec![Remote {
            kind: MediaKind::Image,
            name: Some("A1.png".into()),
            mime: None,
            size: None,
            url: "http://127.0.0.1:1/A1.png".into(),
        }],
        native_id: Some(native.into()),
        addressed: false,
        ..said(&host.source, &member("U_XM", "小明"), "看图")
    };
    host.inbox.push(picture("IN_2"), None);
    host.inbox.push(picture("IN_3"), None);
    let quote = |native: &str, text: &str, files: &[&str], says: &str| Inbound {
        native_id: Some(native.into()),
        addressed: false,
        target: Some("REFIDX_UNKNOWN".into()),
        quoted: Some(Quoted {
            text: text.into(),
            files: files.iter().map(|&name| name.to_owned()).collect(),
        }),
        ..said(&host.source, &member("U_XH", "小红"), says)
    };
    for inbound in [
        quote("IN_4", "早饭吃面， 呢", &[], "真的吗"),
        quote("IN_5", "", &["A1.png"], "这是什么"),
        quote("IN_6", "上个月说的", &[], "还算数吗"),
        quote("IN_7", "上个月说的", &[], "/status"),
    ] {
        host.inbox.push(inbound, None);
    }
    host.written(7).await;
    let events = host.events().await;
    let got: Vec<_> = (events[3..].iter())
        .map(|event| (event.target, event.addressed, event.text.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            (Some(1), true, "真的吗"),
            (Some(3), false, "这是什么"),
            (None, false, "[引用：上个月说的]\n还算数吗"),
            (None, false, "/status"),
        ]
    );
    host.close().await;
}

/// A native call the adapter allows passes through unchanged; one it
/// doesn't is refused.
#[sqlx::test(migrations = false)]
async fn a_native_call_passes_through_in_its_chat(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    let path = "/sources/qq-g-G_TEST/native/v2/groups/G_TEST/messages";
    let (status, _, body) = host
        .call("POST", path, Some(json!({ "msg_type": 7 })))
        .await;
    assert_eq!((status, body["id"].as_str()), (200, Some("NATIVE_1")));
    let elsewhere = "/sources/qq-g-G_TEST/native/v2/groups/G_OTHER/messages";
    let (status, _, _) = host.call("POST", elsewhere, Some(json!({}))).await;
    assert_eq!(status, 403);
    host.close().await;
}

/// The event stream gives what is recorded after its cursor, and then each
/// new event as it is recorded.
#[sqlx::test(migrations = false)]
async fn the_event_stream_follows_the_ledger(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    for (n, text) in ["一", "二"].into_iter().enumerate() {
        let inbound = Inbound {
            native_id: Some(format!("IN_{n}")),
            ..said(&host.source, &member("U_XM", "小明"), text)
        };
        host.inbox.push(inbound, None);
    }
    host.written(2).await;
    let mut stream = UnixStream::connect(&host.socket).await.unwrap();
    let request = "GET /events?after=1 HTTP/1.1\r\nHost: max\r\n\r\n";
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut lines = BufReader::new(stream).lines();
    let mut next_event = async || loop {
        let line = lines.next_line().await.unwrap().unwrap();
        if let Ok(event) = serde_json::from_str::<Event>(line.trim()) {
            return event;
        }
    };
    assert_eq!(next_event().await.text, "二");
    let inbound = Inbound {
        native_id: Some("IN_2".into()),
        ..said(&host.source, &member("U_XM", "小明"), "三")
    };
    host.inbox.push(inbound, None);
    let third = next_event().await;
    assert_eq!((third.id, third.text.as_str()), (3, "三"));
    host.close().await;
}

/// A message whose file is slow is written before the message after it,
/// and the gateway's resume point stays before it until it is.
#[sqlx::test(migrations = false)]
async fn a_slow_file_keeps_the_order_and_the_resume_point(pool: SqlitePool) {
    let gate = Arc::new(Notify::new());
    let (asked, mut arrived) = tokio::sync::mpsc::unbounded_channel();
    let opened = Arc::clone(&gate);
    let files = axum::Router::new().route(
        "/slow.png",
        axum::routing::get(move || async move {
            let _ = asked.send(());
            opened.notified().await;
            ([("content-type", "image/png")], "PNG")
        }),
    );
    let server = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = server.local_addr().unwrap();
    let host = harness(&pool, Some(address)).await;
    let mut serving = Scope::new();
    serving.spawn(move |_| async move {
        let _ = axum::serve(server, files).await;
    });
    let picture = Inbound {
        files: vec![Remote {
            kind: MediaKind::Image,
            name: Some("slow.png".into()),
            mime: None,
            size: None,
            url: format!("http://files.test:{}/slow.png", address.port()),
        }],
        native_id: Some("IN_PICTURE".into()),
        ..said(&host.source, &member("U_XM", "小明"), "看图")
    };
    host.inbox.push(picture, Some(1));
    let after = Inbound {
        native_id: Some("IN_AFTER".into()),
        ..said(&host.source, &member("U_XH", "小红"), "图呢")
    };
    host.inbox.push(after, Some(2));
    host.inbox.seen(3);
    arrived.recv().await.unwrap();
    let mut head = host.hub.head.subscribe();
    let early = tokio::time::timeout(Duration::from_millis(200), head.changed()).await;
    assert!(
        early.is_err(),
        "an event was written while the one before it fetched"
    );
    host.inbox.save("SESSION", None, 3).await;
    let resumed = host.inbox.resumable().await.map(|session| session.seq);
    assert_eq!(resumed, Some(0));

    gate.notify_one();
    host.written(2).await;
    let events = host.events().await;
    let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
    assert_eq!(texts, ["看图", "图呢"]);
    let picture = &events[0].attachments[0];
    assert_eq!(
        (picture.size, picture.mime.as_deref()),
        (Some(3), Some("image/png"))
    );
    let sha256 = picture.sha256.clone().unwrap();
    // The ticket is marked done after the head moves: wait for it.
    let mut resumed = None;
    for _ in 0..1000 {
        host.inbox.save("SESSION", None, 3).await;
        resumed = host.inbox.resumable().await.map(|session| session.seq);
        if resumed == Some(3) {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(resumed, Some(3));
    let (status, headers, _) = host
        .call("GET", &format!("/media/{}", &sha256[..12]), None)
        .await;
    assert_eq!(
        (status, headers["content-length"].to_str().unwrap()),
        (200, "3")
    );
    serving.close(Duration::ZERO).await;
    host.close().await;
}

/// `/host unbind` takes a chat out of its sandbox, which, with no chat
/// left, stops: what the chat says next isn't recorded, until a bind code
/// binds it again, to the code's sandbox, where a reaction to what it said
/// before names nothing.
#[sqlx::test(migrations = false)]
async fn an_unbound_chat_is_heard_again_only_once_bound(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    let before = host.source.sandbox;
    let owner = Speaker {
        role: Some(Role::Owner),
        ..member("U_XH", "小红")
    };
    let message = |native: &str, text: &str| Inbound {
        native_id: Some(native.into()),
        ..said(&host.source, &owner, text)
    };
    host.inbox.push(message("C1", "/host unbind"), None);
    host.written(2).await;
    let (_, _, info) = host.call("GET", "/info", None).await;
    assert_eq!(info["sources"], json!([]));
    host.inbox.push(message("C2", "还在吗"), None);
    // A code from the owner's direct chat binds to a new sandbox.
    let direct = Inbound {
        chat: Chat {
            native_id: "U_OWNER".into(),
            direct: true,
            scope: json!({ "openid": "U_OWNER" }),
            title: None,
        },
        sender: member("U_OWNER", "主人"),
        ..message("D1", "/host bind")
    };
    host.inbox.push(direct, None);
    host.written(4).await;
    let mut conn = host.hub.db.read().await.unwrap();
    let dm = sandboxes::source_by_native(&mut conn, Platform::Qq, "U_OWNER")
        .await
        .unwrap()
        .unwrap();
    let answer = max_db::events::get(&mut conn, dm.sandbox, 4)
        .await
        .unwrap()
        .unwrap();
    drop(conn);
    let code = &answer.text[answer.text.find("bind code ").unwrap() + 10..][..10];
    host.inbox
        .push(message("C3", &format!("/host bind {code}")), None);
    let react = Inbound {
        kind: Kind::React,
        target: Some("C1".into()),
        said: vec![Said::Text("👍".into())],
        ..message("C4", "")
    };
    host.inbox.push(react, None);
    host.inbox.push(message("C5", "回来了"), None);
    host.written(7).await;

    let events = host.events().await;
    let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[1].starts_with(&format!(
            "```text\nthis chat has left c#{before}, which has no chat left"
        )),
        "{texts:?}"
    );
    let mut conn = host.hub.db.read().await.unwrap();
    let stopped = sandboxes::get(&mut conn, before).await.unwrap().unwrap();
    assert!(!stopped.enabled);
    let now = sandboxes::source_by_native(&mut conn, Platform::Qq, "G_TEST")
        .await
        .unwrap()
        .unwrap();
    assert!(now.sandbox != before && now.sandbox != dm.sandbox);
    let mut texts = Vec::new();
    for id in 5..=7 {
        let event = max_db::events::get(&mut conn, now.sandbox, id)
            .await
            .unwrap();
        texts.push(event.map(|event| event.text));
    }
    assert_eq!(
        texts,
        [
            Some(format!("/host bind {code}")),
            Some(format!("```text\nthis chat is in c#{}\n```", now.sandbox)),
            Some("回来了".to_owned()),
        ]
    );
    drop(conn);
    host.close().await;
}

/// `/host stop` and `/host start` are the group owner's; starting marks
/// where the backlog ends, and the commands and their answers are
/// recorded.
#[sqlx::test(migrations = false)]
async fn host_commands_are_recorded_with_their_answers(pool: SqlitePool) {
    let host = harness(&pool, None).await;
    let command = |native: &str, speaker: Speaker, text: &str| Inbound {
        native_id: Some(native.into()),
        ..said(&host.source, &speaker, text)
    };
    host.inbox
        .push(command("C1", member("U_XM", "小明"), "/host stop"), None);
    host.written(2).await;
    let owner = Speaker {
        role: Some(Role::Owner),
        ..member("U_XH", "小红")
    };
    host.inbox
        .push(command("C2", owner.clone(), "/host stop"), None);
    host.written(4).await;
    host.inbox.push(command("C3", owner, "/host start"), None);
    host.written(6).await;
    let events = host.events().await;
    let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
    assert!(
        texts[1].starts_with("```text\nonly the group's owner"),
        "{texts:?}"
    );
    assert_eq!(texts[2], "/host stop");
    let mut conn = host.hub.db.read().await.unwrap();
    let sandbox = sandboxes::get(&mut conn, host.source.sandbox)
        .await
        .unwrap()
        .unwrap();
    assert!(sandbox.enabled);
    assert_eq!(sandbox.resumed_after, 5);
    drop(conn);
    // The bot's own words, as Discord's gateway echoes them, are recorded
    // and not taken as a command: nothing answers them.
    let me = Speaker {
        role: Some(Role::Owner),
        ..member(&Bot::default().id, "Max")
    };
    host.inbox.push(command("C4", me, "/host stop"), None);
    host.inbox
        .push(command("C5", member("U_XM", "小明"), "好"), None);
    host.written(8).await;
    let events = host.events().await;
    let texts: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
    assert_eq!(texts[6..], ["/host stop", "好"]);
    host.close().await;
}
