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
    dir: PathBuf,
    db: Db,
    _tasks: JoinSet<()>,
}

/// What the fake `maxx jobs` prints for every call.
const JOBS: &str = r#"#!/bin/sh
printf '%s\n' '{"result":"success","code":"exited","status":"0","out":{"bytes":3,"head":"42\n","tail":"","file":null},"shown":[],"failed":null}'
"#;

fn sandbox() -> Info {
    info(false)
}

fn test_defaults(idle_window_secs: u64) -> Defaults {
    Defaults {
        model: Some("test/model".into()),
        models: [(
            "test/model".into(),
            crate::settings::Tuning {
                retries: Some(0),
                idle_window_secs: Some(idle_window_secs),
                ..crate::settings::Tuning::default()
            },
        )]
        .into(),
        ..Defaults::default()
    }
}

/// The agent at a fake host that has `backlog` already, with the wake
/// cursor `cursor` if it is given, once it follows the events.
async fn start(
    info: Info,
    backlog: Vec<Event>,
    answers: Vec<Answer>,
    cursor: Option<i64>,
) -> Harness {
    start_again(info, backlog, answers, cursor, 0).await
}

/// [`start`], where an earlier agent has kept the first `kept` events of
/// the backlog.
async fn start_again(
    info: Info,
    backlog: Vec<Event>,
    answers: Vec<Answer>,
    cursor: Option<i64>,
    kept: usize,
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
    let earlier = shared.0.lock().unwrap().events[..kept].to_vec();
    for event in &earlier {
        db.add_event(event).await.unwrap();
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
        defaults: test_defaults(1),
        fallback: false,
    };
    tasks.spawn(async move { serve(config).await.unwrap() });
    let harness = Harness {
        shared,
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
    assert!(
        new.contains("[#6 12:06 小明 @你] <@1> 开了以后叫的"),
        "{new}"
    );
    assert!(!new.contains("#4"), "{new}");
    assert_eq!(
        harness.db.get("cursor").await.unwrap().as_deref(),
        Some("7")
    );
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// An agent killed in a turn had kept the mention at 2 and carried out the
/// command at 3, and its cursor is before both: the next agent answers the
/// mention, and leaves the command. While that turn runs the cursor is
/// past the mention, so a third agent wouldn't take it up again.
#[tokio::test]
async fn a_mention_outlives_a_killed_agent() {
    let backlog = vec![
        message(0, at(4, 0), "早"),
        addressed("<@1> 在吗"),
        message(0, at(4, 0), "/clear"),
    ];
    let answers = vec![Answer::Hang];
    let harness = start_again(sandbox(), backlog.clone(), answers, Some(1), 3).await;
    harness.until(|host| host.requests.len() == 1).await;
    let asked = harness.requests()[0]["messages"].to_string();
    let new = &asked[asked.find("[新消息]").unwrap()..];
    assert!(new.contains("<@1> 在吗"), "{new}");
    assert_eq!(
        harness.db.get("cursor").await.unwrap().as_deref(),
        Some("3")
    );
    assert!(harness.sent().is_empty(), "{:?}", harness.sent());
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
        wake.contains("[00:00 wake/max-job-1a2b.service] [max-job-1a2b 完成] 跑完了")
            || wake.contains("wake/max-job-1a2b.service] [max-job-1a2b 完成] 跑完了"),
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
/// messages, and one answer is sent. Once Max has answered, a plain message
/// from the same person doesn't wake the idle turn.
#[tokio::test]
async fn a_follow_up_retakes_the_call() {
    let answers = vec![Answer::Hang, says("两个都看了"), says("不该再说话")];
    let harness = start(sandbox(), Vec::new(), answers, None).await;
    fake::add(&harness.shared, addressed("<@1> 帮我看看这个"));
    harness.until(|host| host.requests.len() == 1).await;
    fake::add(&harness.shared, message(0, at(4, 1), "还有那个"));
    harness.until(|host| host.events.len() == 3).await;
    // Plain chatter after Max answered does not wake the idle turn.
    fake::add(&harness.shared, message(0, at(4, 2), "草"));
    harness.ended(&["answered"]).await;
    let requests = harness.requests();
    assert_eq!(requests.len(), 2);
    let last = requests[1]["messages"].to_string();
    assert!(last.contains("还有那个"), "{last}");
    assert_eq!(harness.sent(), ["#3 Message: 两个都看了"]);
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// `<media:/work/...>` uploads a local file automatically with its filename
/// and inferred kind preserved. QQ shows no text under a file that isn't a
/// picture, so the text goes ahead of it.
#[tokio::test]
async fn media_tag_uploads_local_path_with_filename() {
    let harness = start(
        sandbox(),
        Vec::new(),
        vec![says("报告好了\n<media:report.pdf>")],
        None,
    )
    .await;
    std::fs::write(harness.dir.join("report.pdf"), b"%PDF-1.4").unwrap();
    fake::add(&harness.shared, addressed("<@1> 发一下报告"));
    harness.ended(&["answered"]).await;
    let host = harness.shared.0.lock().unwrap();
    assert_eq!(host.media_uploads, 1);
    assert_eq!(host.posts.len(), 2);
    assert_eq!(host.posts[0].text, "报告好了");
    assert!(host.posts[0].attachments.is_empty());
    assert_eq!(host.posts[1].text, "");
    assert_eq!(host.posts[1].attachments.len(), 1);
    assert_eq!(
        host.posts[1].attachments[0].name.as_deref(),
        Some("report.pdf")
    );
    assert_eq!(
        host.posts[1].attachments[0].kind,
        max_wire::UploadKind::File
    );
    drop(host);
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

/// Graceful shutdown during an active tool call records an interrupted result
/// and leaves an unhandled `agent` wake so the restarted agent knows what was
/// cut off; shutting down while idle closes the turn normally without a wake.
#[tokio::test]
async fn shutdown_wakes_restarted_agent_only_when_active() {
    let dir = std::env::temp_dir().join(format!("max-agent-shutdown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let marker = dir.join("running");
    let jobs = dir.join("jobs");
    std::fs::write(
        &jobs,
        format!("#!/bin/sh\ntouch {}\nsleep 60\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&jobs, std::fs::Permissions::from_mode(0o755)).unwrap();

    let info = sandbox();
    let shared = fake::shared(info);
    shared.0.lock().unwrap().answers.extend([
        calls("我重启一下", "c1", "systemctl restart max-agent"),
        says("重启好了"),
    ]);
    let db_path = dir.join("agent.db").display().to_string();
    let db = Db::open(&db_path).await.unwrap();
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
        defaults: test_defaults(60),
        fallback: false,
    };

    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let cfg = config.clone();
    let mut first = JoinSet::new();
    first.spawn(async move {
        serve_until(cfg, async move {
            let _ = stop_rx.await;
        })
        .await
        .unwrap();
    });
    let harness = Harness {
        shared: Arc::clone(&shared),
        dir: dir.clone(),
        db: db.clone(),
        _tasks: tasks,
    };
    harness.until(|host| host.followers > 0).await;
    fake::add(&harness.shared, addressed("<@1> 重启一下自己"));
    harness.until(|_| marker.exists()).await;
    let _ = stop_tx.send(());
    first.join_next().await.unwrap().unwrap();

    assert_eq!(harness.db.outcomes().await, [Some("interrupted".into())]);
    let transcript = harness.db.transcripts().await[0].clone().unwrap();
    assert!(
        transcript.contains(r#""call":"c1""#) && transcript.contains("interrupted"),
        "{transcript}"
    );
    let wakes = harness.db.waiting_wakes().await.unwrap();
    assert_eq!(wakes.len(), 1, "{wakes:?}");
    assert_eq!(wakes[0].source, "agent");
    assert!(
        wakes[0].text.contains("systemctl restart max-agent"),
        "{:?}",
        wakes[0]
    );

    // The restarted agent wakes up from the unhandled `agent` wake, replies,
    // and then shutting down while idle ends the turn as `answered` with no wake.
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
    let mut second = JoinSet::new();
    second.spawn(async move {
        serve_until(config, async move {
            let _ = stop_rx.await;
        })
        .await
        .unwrap();
    });
    harness.until(|host| host.events.len() == 3).await;
    let second_request = harness.requests()[1]["messages"].to_string();
    assert!(
        second_request.contains("wake/agent] agent 重启了，上一轮在执行「systemctl restart max-agent」时中断，没有拿到工具输出"),
        "{second_request}"
    );
    assert_eq!(
        harness.sent(),
        ["#2 Message: 我重启一下", "#3 Message: 重启好了"]
    );
    let _ = stop_tx.send(());
    second.join_next().await.unwrap().unwrap();

    assert_eq!(
        harness.db.outcomes().await,
        [Some("interrupted".into()), Some("answered".into())]
    );
    assert!(harness.db.waiting_wakes().await.unwrap().is_empty());
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// A send failure without tool calls wakes the model so it sees the refusal
/// and can recover; repeated failures stop after the cap.
#[tokio::test]
async fn send_failure_wakes_model_to_recover() {
    let harness = start(
        sandbox(),
        Vec::new(),
        vec![
            says("发图 <media:/no/such/file.png>"),
            says("抱歉，刚路径写错了"),
        ],
        None,
    )
    .await;
    fake::add(&harness.shared, addressed("<@1> 发张图"));
    harness.ended(&["answered"]).await;
    let requests = harness.requests();
    assert_eq!(requests.len(), 2);
    let second = requests[1]["messages"].to_string();
    assert!(second.contains("（这条没发出去："), "{second}");
    assert_eq!(harness.sent(), ["#2 Message: 抱歉，刚路径写错了"]);
    let _ = std::fs::remove_dir_all(&harness.dir);
}

/// When no model is configured, a direct mention gets a fenced notice instead
/// of silence.
#[tokio::test]
async fn no_model_replies_with_notice() {
    let mut info = sandbox();
    info.models.clear();
    let harness = start(info, Vec::new(), Vec::new(), None).await;
    fake::add(&harness.shared, addressed("<@1> 在吗"));
    harness.until(|host| host.events.len() == 2).await;
    assert_eq!(
        harness.sent(),
        ["#2 Message → #1: ```text\nno model configured: /model lists the available models\n```"]
    );
    let _ = std::fs::remove_dir_all(&harness.dir);
}
