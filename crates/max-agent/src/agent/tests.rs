//! One pass through the agent for each way a turn starts and ends, against
//! a fake host: the events as NDJSON, the sends, and a scripted `/llm`.
//! In real time; the model's idle window is a second.

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use max_wire::{Event, Info};
use serde_json::Value;

use super::*;
use crate::testing::fake::{self, Answer, Shared, calls, says};
use crate::testing::{ME, at, info, message};

struct Harness {
    shared: Shared,
    host: Host,
    dir: PathBuf,
    db: Db,
    _tasks: JoinSet<()>,
}

/// What the fake `maxx jobs` prints for every call.
const JOBS: &str = r#"#!/bin/sh
printf '%s\n' '{"result":"success","code":"exited","status":"0","out":{"bytes":3,"head":"42\n","tail":"","file":null},"shown":[],"failed":null}'
"#;

fn sandbox() -> Info {
    let mut info = info(false);
    info.models[0].idle_window_secs = 1;
    info
}

/// The agent at a fake host that has `backlog` already, with the wake
/// cursor `cursor` if it is given, once it follows the events.
async fn start(
    info: Info,
    backlog: Vec<Event>,
    answers: Vec<Answer>,
    cursor: Option<i64>,
) -> Harness {
    static RUNS: AtomicUsize = AtomicUsize::new(0);
    let run = RUNS.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("max-agent-{}-{run}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let jobs = dir.join("jobs");
    std::fs::write(&jobs, JOBS).unwrap();
    std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(0o755)).unwrap();
    let shared = fake::shared(info);
    for event in backlog {
        fake::add(&shared, event);
    }
    shared.0.lock().unwrap().answers.extend(answers);
    let db_path = dir.join("agent.db").display().to_string();
    let db = Db::open(&db_path).await.unwrap();
    if let Some(cursor) = cursor {
        db.set("cursor", Some(&cursor.to_string())).await.unwrap();
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    let router = fake::router(Arc::clone(&shared));
    tasks.spawn(async move { axum::serve(listener, router).await.unwrap() });
    let host = Host::new(&format!("http://{address}"));
    let config = Config {
        host: host.clone(),
        db: db_path,
        work: dir.clone(),
        jobs: vec![jobs.display().to_string()],
        socket: dir.join("agent.sock"),
        defaults: Defaults {
            model: Some("test/model".into()),
            ..Defaults::default()
        },
        fallback: false,
    };
    tasks.spawn(async move { serve(config).await.unwrap() });
    let harness = Harness {
        shared,
        host,
        dir,
        db,
        _tasks: tasks,
    };
    harness.until(|host| host.followers > 0).await;
    harness
}

impl Harness {
    /// Waits for `done` to hold of the host, for ten seconds at most.
    async fn until(&self, done: impl Fn(&fake::Host) -> bool) {
        for _ in 0..500 {
            if done(&self.shared.0.lock().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("it didn't happen in time");
    }

    async fn ended(&self, outcomes: &[&str]) {
        for _ in 0..500 {
            let now = self.db.outcomes().await;
            if now
                .iter()
                .map(Option::as_deref)
                .eq(outcomes.iter().map(|&o| Some(o)))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!(
            "the turns didn't end as {outcomes:?}: {:?}",
            self.db.outcomes().await
        );
    }

    /// What Max sent: each event of its, as `#id kind → target: text`.
    fn sent(&self) -> Vec<String> {
        let host = self.shared.0.lock().unwrap();
        let mine = host
            .events
            .iter()
            .filter(|event| event.sender.principal == ME);
        mine.map(|event| {
            let target = event
                .target
                .map(|id| format!(" → #{id}"))
                .unwrap_or_default();
            format!("#{} {:?}{target}: {}", event.id, event.kind, event.text)
        })
        .collect()
    }

    fn requests(&self) -> Vec<Value> {
        self.shared.0.lock().unwrap().requests.clone()
    }
}

fn addressed(text: &str) -> Event {
    let mut event = message(0, at(4, 0), text);
    event.addressed = true;
    event
}

/// A request as the snapshots keep it: without the tool, the system
/// prompt named only, and the clock's line without the time.
fn kept(request: &Value) -> Value {
    let mut request = request.clone();
    let object = request.as_object_mut().unwrap();
    object.remove("tools");
    if let Some(Value::Array(messages)) = object.get_mut("messages") {
        for message in messages {
            if message["role"] == "system" {
                message["content"] = Value::String("<system prompt>".into());
            }
        }
    }
    let text = request.to_string();
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("[现在] ") {
        let end = rest[at..].find("\\n").map_or(rest.len(), |end| at + end);
        out.push_str(&rest[..at]);
        out.push_str("[现在] <now>");
        rest = &rest[end..];
    }
    out.push_str(rest);
    serde_json::from_str(&out).unwrap()
}

/// A mention after boot starts a turn: a tool call and its result, words
/// and a reaction sent as they stream, then the idle window ends it. The
/// backlog's mention, before the cursor, wakes nothing.
#[tokio::test]
async fn a_turn_from_a_mention() {
    let backlog = vec![message(0, at(4, 0), "早"), addressed("<@1> 在吗")];
    let answers = vec![
        calls("我看看", "c1", "echo $((6*7))"),
        says("是 42 <@12>\n\n<react:3:👍>"),
    ];
    let harness = start(sandbox(), backlog, answers, None).await;
    fake::add(&harness.shared, addressed("<@1> 算一下 6*7"));
    harness.ended(&["answered"]).await;
    assert_eq!(
        harness.sent(),
        [
            "#4 Message: 我看看",
            "#5 Message: 是 42 <@12>",
            "#6 React → #3: 👍"
        ]
    );
    let requests = harness.requests();
    assert_eq!(requests.len(), 2);
    let system = requests[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    insta::assert_snapshot!("system prompt", system);
    let kept: Vec<Value> = requests.iter().map(kept).collect();
    insta::assert_json_snapshot!("a turn's requests", kept);
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// Restarted with the cursor at 3 after `/host start` set `resumed_after`
/// to 5: the mention at 4, sent while the sandbox was stopped, is read
/// but wakes nothing; the one at 6 wakes Max, once.
#[tokio::test]
async fn the_backlog_wakes_nothing() {
    let mut info = sandbox();
    info.resumed_after = 5;
    let backlog = vec![
        message(0, at(4, 0), "一"),
        message(0, at(4, 0), "二"),
        message(0, at(4, 0), "三"),
        addressed("<@1> 停着的时候叫的"),
        message(0, at(4, 0), "五"),
        addressed("<@1> 开了以后叫的"),
    ];
    let harness = start(info, backlog, vec![says("来了")], Some(3)).await;
    harness.ended(&["answered"]).await;
    assert_eq!(harness.sent(), ["#7 Message: 来了"]);
    let requests = harness.requests();
    assert_eq!(requests.len(), 1);
    let messages = requests[0]["messages"].as_array().unwrap();
    let last = messages.last().unwrap()["content"].to_string();
    let new = &last[last.find("[新消息]").unwrap()..];
    assert!(new.contains("(#6 叫你): <@1> 开了以后叫的"), "{new}");
    assert!(!new.contains("#4"), "{new}");
    assert_eq!(
        harness.db.get("cursor").await.unwrap().as_deref(),
        Some("7")
    );
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// A program's wake starts a turn; `/kill` cuts its model call and ends it.
#[tokio::test]
async fn a_wake_then_kill() {
    let harness = start(sandbox(), Vec::new(), vec![Answer::Hang], None).await;
    harness
        .db
        .add_wake(
            0,
            "max-job-1a2b.service",
            "[max-job-1a2b 完成] 跑完了",
            false,
        )
        .await
        .unwrap();
    let _ = tokio::net::UnixStream::connect(harness.dir.join("agent.sock")).await;
    harness.until(|host| host.requests.len() == 1).await;
    let wake = harness.requests()[0]["messages"].to_string();
    assert!(
        wake.contains("max-wake (max-job-1a2b.service): [max-job-1a2b 完成] 跑完了"),
        "{wake}"
    );
    // Anyone may stop a turn.
    let mut kill = addressed("<@1> /kill");
    kill.sender.role = Some(max_wire::Role::Member);
    fake::add(&harness.shared, kill);
    harness.ended(&["interrupted"]).await;
    harness.until(|host| host.events.len() == 2).await;
    assert_eq!(
        harness.sent(),
        ["#2 Message → #1: ```text\nkilled: the turn and the VM's jobs\n```"]
    );
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// What the one who addressed Max adds while the model is called, before
/// it says anything, takes the call back: the next request has both
/// messages, and one answer is sent.
#[tokio::test]
async fn a_follow_up_retakes_the_call() {
    let answers = vec![Answer::Hang, says("两个都看了")];
    let harness = start(sandbox(), Vec::new(), answers, None).await;
    fake::add(&harness.shared, addressed("<@1> 帮我看看这个"));
    harness.until(|host| host.requests.len() == 1).await;
    fake::add(&harness.shared, message(0, at(4, 1), "还有那个"));
    harness.ended(&["answered"]).await;
    let requests = harness.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"].to_string();
    assert!(last.contains("还有那个"), "{last}");
    assert_eq!(harness.sent(), ["#3 Message: 两个都看了"]);
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// The classifier beside the agent: a message nobody addressed to Max is
/// judged, and a yes wakes a turn that reads the classifier's reason.
#[tokio::test]
async fn the_classifier_wakes_a_turn() {
    let answers = vec![
        says(r#"{"trigger": true, "reason": "有人在问 Rust"}"#),
        says("Pin 是为了自引用"),
    ];
    let harness = start(sandbox(), Vec::new(), answers, None).await;
    let config = crate::intent::Config {
        host: harness.host.clone(),
        db: harness.dir.join("agent.db").display().to_string(),
        socket: harness.dir.join("agent.sock"),
        model: Some(settings::IntentModel {
            model: "test/model".into(),
            effort: None,
        }),
    };
    let mut classifier = JoinSet::new();
    classifier.spawn(async move { crate::intent::serve(config).await.unwrap() });
    harness.until(|host| host.followers > 1).await;
    fake::add(
        &harness.shared,
        message(0, at(4, 0), "有人懂 Rust 的 Pin 吗"),
    );
    harness.ended(&["answered"]).await;
    let requests = harness.requests();
    assert_eq!(requests.len(), 2);
    let turn = requests[1]["messages"].to_string();
    assert!(
        turn.contains("max-wake (intent): [判定：有人在问 Rust]"),
        "{turn}"
    );
    assert_eq!(harness.sent(), ["#2 Message: Pin 是为了自引用"]);
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// Commands after a mention of Max: `/host …` is the host's and wakes
/// nothing, `/model` is answered, a member's `/persona …` is refused, and
/// none starts a turn.
#[tokio::test]
async fn commands_wake_nothing() {
    let harness = start(sandbox(), Vec::new(), vec![says("不该说话")], None).await;
    fake::add(&harness.shared, addressed("<@1> /host status"));
    fake::add(&harness.shared, addressed("<@1>  /model"));
    let mut member = addressed("<@1> /persona 猫");
    member.sender.role = Some(max_wire::Role::Member);
    fake::add(&harness.shared, member);
    harness.until(|host| host.events.len() == 5).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let sent = harness.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(
        sent[0].starts_with("#4 Message → #2: ```text\nmodel: "),
        "{sent:?}"
    );
    assert!(
        sent[1].starts_with("#5 Message → #3: ```text\nonly the chat's owner"),
        "{sent:?}"
    );
    assert_eq!(harness.db.get("persona").await.unwrap(), None);
    assert!(harness.requests().is_empty());
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// A model call that fails ends the turn, and the mention it left is
/// answered with the error.
#[tokio::test]
async fn a_failed_turn_is_told() {
    let harness = start(sandbox(), Vec::new(), vec![Answer::Fail(500)], None).await;
    fake::add(&harness.shared, addressed("<@1> 在吗"));
    harness
        .ended(&["failed: the provider answered 500: the provider is down"])
        .await;
    harness.until(|host| host.events.len() == 2).await;
    let sent = harness.sent();
    assert!(
        sent[0].starts_with("#2 Message → #1: ```text\nerror: "),
        "{sent:?}"
    );
    let _ = std::fs::remove_dir_all(&harness.dir);
}
