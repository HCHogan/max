//! Integration tests for the conversation actor against a real SQLite
//! database and a recording outbound channel, with the agent and the
//! classifier of the conversation's VM before it on a scripted provider
//! (see [`crate::testing`]).
//!
//! Uses real time (paused tokio clocks would auto-advance while awaiting
//! the database); all timeouts are short and bounded.

use std::time::Duration;

use max_core::message::{Content, Draft, DraftNode, Node, Order};
use max_core::render::Via;
use max_core::run::{FailReason, Outcome};
use sqlx::SqlitePool;
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::command;
use crate::conversation::ingest::By;
use crate::conversation::testing::{from_xiaohong, from_xiaoming, group, shared, text};
use crate::conversation::{Act, Post, Refused};
use crate::inbound::{InEvent, InNode, Quote};
use crate::llm::testing::Answer;
use crate::testing::{Guest as Harness, PATIENCE, Start};

/// Mention node addressing Max (required for group commands).
fn me() -> InNode {
    InNode::MentionMe {
        display: "maxx".into(),
    }
}

fn at_max(n: u32, said: &str) -> Inbound {
    from_xiaoming(n, vec![me(), text(said)])
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn an_at_wakes_a_core_that_answers(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script
        .push(Answer::Says(vec!["在的\n\n".into(), "说吧".into()]));
    h.send(at_max(0, " 在吗"));
    assert_eq!(h.said().await.1, "在的");
    assert_eq!(h.said().await.1, "说吧");
    let tail = h.request_tail(0);
    assert!(
        tail.contains("[新消息]") && tail.contains("@你]:"),
        "{tail}"
    );
    h.stop().await;

    let turns = h.turns().await;
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].1, Some(Outcome::Answered));
    let calls = h
        .count("select count(*) from llm_usage where purpose = 'turn'")
        .await;
    assert_eq!(calls, 1);
}

/// A base's rows are read back from its last, a page at a time, and no
/// further than the tail's budget: a conversation that has kept no start
/// for its tail has it cut, not the whole ledger read, and the next base
/// begins at the cut.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_base_reads_back_no_further_than_its_budget(pool: SqlitePool) {
    const ROWS: u32 = 1100;
    let mut h = Harness::unprompted(pool, 300).await;
    for n in 0..ROWS {
        h.send(from_xiaoming(n, vec![text(&format!("第{n}条"))]));
    }
    h.script.push(Answer::says("好"));
    h.send(at_max(ROWS, " 在吗"));
    assert_eq!(h.said().await.1, "好");
    // The ids of the tail's rows, as the model was shown them.
    let tail = |h: &Harness, request: usize| -> Vec<u32> {
        let texts = h.script.user_texts(request);
        let lines = texts[..texts.len() - 1]
            .iter()
            .flat_map(|text| text.lines());
        lines
            .filter_map(|line| line.strip_prefix('[')?.split_once(" #"))
            .map(|(_, rest)| {
                let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().unwrap()
            })
            .collect()
    };
    let first = tail(&h, 0);
    // The pages were put together in the ledger's order, up to the last row
    // before the one that woke Max, and the oldest rows were cut.
    assert!(
        first.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{first:?}"
    );
    assert_eq!(first.last(), Some(&ROWS));
    assert!(
        first[0] > 1 && first.len() > 400,
        "{} rows from {}",
        first.len(),
        first[0]
    );
    let kept = std::fs::read(h.work.join(".max/context.json")).unwrap();
    let kept: serde_json::Value = serde_json::from_slice(&kept).unwrap();
    assert_eq!(kept, serde_json::json!({ "tail_after": first[0] - 1 }));

    h.send(from_xiaohong(ROWS + 1, vec![me(), text("/kill")]));
    let deadline = Instant::now() + PATIENCE;
    while h.turns().await[0].1.is_none() {
        assert!(Instant::now() < deadline, "the core didn't end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The next base begins where that one was cut, and has what came since.
    h.script.push(Answer::says("还在"));
    h.send(at_max(ROWS + 2, " 还在吗"));
    assert_eq!(h.said().await.1, "还在");
    let second = tail(&h, 1);
    assert_eq!(second[0], first[0]);
    assert!(
        second.windows(2).all(|pair| pair[1] > pair[0]),
        "{second:?}"
    );
    assert!(second.len() > first.len());
}

/// What a turn's model reads is the agent's to make of the ledger's rows:
/// the chat's tail, then the people, and the rows that woke Max. A
/// `/clear` cuts the tail at its row until an `/unclear`, and a row quoted
/// from before the cut is shown as quoted.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_core_sees_the_tail_and_its_trigger(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    let killed = async |h: &Harness, n: u32| {
        h.send(from_xiaohong(90 + n, vec![me(), text("/kill")]));
        let deadline = Instant::now() + PATIENCE;
        while h.turns().await[n as usize].1.is_none() {
            assert!(Instant::now() < deadline, "the core didn't end");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let quoting = |n: u32, said: &str| {
        let mut ask = from_xiaohong(n, vec![me(), text(said)]);
        ask.quote = Some(Quote {
            quote_id: Some("IDX0".into()),
            text: None,
            files: Vec::new(),
        });
        ask
    };
    h.send(from_xiaoming(0, vec![text("早")]));
    h.script.push(Answer::says("好"));
    h.send(quoting(1, "帮我看看这个"));
    assert_eq!(h.said().await.1, "好");
    let texts = h.script.user_texts(0);
    let [tail, volatile] = &texts[..] else {
        panic!("{texts:?}");
    };
    assert_eq!(tail, "--- 2026-10-29 周四 ---\n[12:00 小明 #1]: 早\n");
    let (before, new) = volatile.split_once("\n[新消息]\n").unwrap();
    assert!(before.starts_with("[现在] "), "{volatile}");
    let people = before.split_once("\n[上下文里的人]\n").unwrap().1;
    let people: Vec<&str> = people
        .lines()
        .filter_map(|line| line.split_once("] "))
        .map(|(_, name)| name)
        .collect();
    assert_eq!(people, ["maxx（你）", "小明", "小红（管理员）"]);
    let asked = new.split_once("]帮我看看这个").unwrap().0;
    assert!(
        asked.starts_with("[12:01 小红 #2 @你]: [reply#1] [mention#"),
        "{volatile}"
    );
    killed(&h, 0).await;

    // After a `/clear` the tail begins after its row, and what a row quotes
    // from before it is shown as quoted.
    h.send(from_xiaohong(2, vec![me(), text("/clear")]));
    let cleared = h.said().await.1;
    assert!(
        cleared.contains("context cleared (applies to next turn)") && cleared.contains("/unclear"),
        "{cleared}"
    );
    h.script.push(Answer::says("看了"));
    h.send(quoting(3, "再看看"));
    assert_eq!(h.said().await.1, "看了");
    let texts = h.script.user_texts(1);
    let (tail, volatile) = (&texts[..texts.len() - 1].concat(), texts.last().unwrap());
    assert!(
        !tail.contains("早") && !tail.contains("帮我看看这个"),
        "{tail}"
    );
    assert!(tail.contains("context cleared"), "{tail}");
    let quoted = "[引用的消息]\n--- 2026-10-29 周四 ---\n[12:00 小明 #1]: 早\n";
    assert!(volatile.contains(quoted), "{volatile}");
    killed(&h, 1).await;

    h.send(from_xiaohong(4, vec![me(), text("/unclear")]));
    assert!(h.said().await.1.contains("context restored"));
    h.script.push(Answer::says("都在"));
    h.send(at_max(5, " 还记得吗"));
    assert_eq!(h.said().await.1, "都在");
    let shown = h.request_text(2);
    assert!(shown.contains("[12:00 小明 #1]: 早\n"), "{shown}");
    assert!(shown.contains("]帮我看看这个"), "{shown}");
    h.send(from_xiaohong(6, vec![me(), text("/unclear")]));
    assert!(h.said().await.1.contains("nothing to restore"));
    h.stop().await;
}

/// Verifies that a conversation whose saved `/model` was removed from config
/// falls back to the default model and reports the fallback in `/status`.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_model_that_is_gone_gives_way_to_the_default(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    // The agent reads its settings when a turn starts.
    let gone = r#"{ "model": "test/gone" }"#;
    std::fs::write(h.work.join(".max/agent.json"), gone).unwrap();
    h.script.push(Answer::says("在"));
    h.send(at_max(0, " 在吗"));
    assert_eq!(h.said().await.1, "在");
    assert_eq!(h.script.bodies.lock().unwrap()[0]["model"], "big");
    // The host answers `/status` with its part, and the agent with its own.
    h.send(from_xiaoming(1, vec![me(), text("/status")]));
    h.said().await;
    let agent = h.said().await.1;
    let line = "**model**: `big · high` · default (fallback from `gone`)\n**turn**: t#1 round 1";
    assert!(agent.starts_with(line), "{agent}");
    h.stop().await;
    assert_eq!(h.outcome(0).await, Outcome::Answered);
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_tool_result_comes_back_to_the_model(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Calls(
        "shell".into(),
        r#"{"command": "uname -a"}"#.into(),
    ));
    h.script.push(Answer::says("跑完了"));
    h.send(at_max(0, " 跑一下 uname"));
    assert_eq!(h.said().await.1, "跑完了");
    h.stop().await;
    let second = h.script.bodies.lock().unwrap()[1]["messages"].clone();
    let result = second
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool")
        .expect("the tool's result");
    let output = result["content"].to_string();
    assert!(output.contains("hi"), "{result}");
    let turns = h.turns().await;
    assert_eq!(turns[0].1, Some(Outcome::Answered));
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn chatter_alone_wakes_nobody(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    let verdict = r#"{"trigger": false, "reason": "闲聊"}"#;
    h.script.push(Answer::says(verdict));
    h.script.push(Answer::says(verdict));
    h.send(from_xiaoming(0, vec![text("今天好热")]));
    h.send(from_xiaoming(0, vec![text("今天好热")]));
    h.send(from_xiaohong(1, vec![text("是啊")]));
    // Classifier rejects the first message, then rejects the message that arrived in flight.
    let deadline = Instant::now() + PATIENCE;
    while h.script.calls() < 2 {
        assert!(Instant::now() < deadline, "too few classifier calls");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
    assert!(h.turns().await.is_empty());
    assert_eq!(h.count("select count(*) from messages").await, 2);
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn later_rows_reach_the_running_core(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::says("嗯"));
    h.script.push(Answer::says("看到了"));
    h.send(at_max(0, " 第一句"));
    assert_eq!(h.said().await.1, "嗯");
    h.send(from_xiaohong(1, vec![text("插一句")]));
    h.send(at_max(2, " 第二句"));
    assert_eq!(h.said().await.1, "看到了");
    let tail = h.request_tail(1);
    assert!(tail.starts_with("[新消息]\n[上下文里的人] "), "{tail}");
    assert!(tail.contains("小红（管理员）"), "{tail}");
    assert!(tail.contains("小红 #"), "{tail}");
    assert!(tail.contains("插一句\n[12:02 小明 #"), "{tail}");
    assert!(tail.ends_with(" 第二句"), "{tail}");
    h.stop().await;
    assert_eq!(h.turns().await.len(), 1, "one core took both");
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_command_and_its_answer_reach_the_running_core(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::says("嗯"));
    h.script.push(Answer::says("看到了"));
    h.send(at_max(0, " 第一句"));
    assert_eq!(h.said().await.1, "嗯");
    h.send(from_xiaoming(1, vec![me(), text("/status")]));
    let (answer, _) = h.said().await;
    // The agent's part of the answer, which it reads as any row.
    let (own, _) = h.said().await;
    h.send(at_max(2, " 第二句"));
    assert_eq!(h.said().await.1, "看到了");
    let tail = h.request_tail(1);
    let command = tail.find("/status").unwrap_or_else(|| panic!("{tail}"));
    let answered = tail.find(&format!(" #{} sent by the system]: ", answer.id));
    assert!(
        answered.is_some_and(|answered| command < answered),
        "{tail}"
    );
    let owned = format!(" #{} sent by the system]: **model**: ", own.id);
    assert!(tail.contains(&owned), "{tail}");
    assert!(tail.ends_with(" 第二句"), "{tail}");
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
    assert_eq!(h.turns().await.len(), 1, "one core took both");
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn what_a_tool_takes_back_reaches_the_running_core(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::says("嗯"));
    h.script.push(Answer::says("看到了"));
    h.send(at_max(0, " 第一句"));
    let (said, _) = h.said().await;
    let (unsend, _) = post(Act::Unsend(said.id));
    h.mailbox.send(Event::Post(unsend)).unwrap();
    tokio::time::timeout(PATIENCE, h.outbound.recv())
        .await
        .unwrap()
        .unwrap();
    h.send(at_max(2, " 第二句"));
    assert_eq!(h.said().await.1, "看到了");
    let tail = h.request_tail(1);
    assert!(tail.contains(&format!("[unsend#{}]", said.id)), "{tail}");
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
}

/// Verifies that a VM program edit of Max's message emits an edit row visible
/// to the running core, while editing another user's message is refused.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn what_a_program_edits_reaches_the_running_core(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::says("嗯"));
    h.script.push(Answer::says("看到了"));
    h.send(at_max(0, " 第一句"));
    let (said, _) = h.said().await;
    let edit = |target| Act::Edit {
        target,
        draft: Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: "改了".into(),
            }],
        },
        components: None,
        unit: Some("app.service".into()),
    };
    let (edited, _) = post(edit(said.id));
    h.mailbox.send(Event::Post(edited)).unwrap();
    let sent = tokio::time::timeout(PATIENCE, h.outbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        sent.message.content,
        Content::Edit {
            target: said.id,
            nodes: vec![Node::Text {
                text: "改了".into()
            }],
        }
    );
    let (refused, told) = post(edit(MessageId::new(1)));
    h.mailbox.send(Event::Post(refused)).unwrap();
    assert!(matches!(
        tokio::time::timeout(PATIENCE, told).await.unwrap().unwrap(),
        Err(Refused::NoSuchMessage)
    ));
    h.send(at_max(2, " 第二句"));
    assert_eq!(h.said().await.1, "看到了");
    let tail = h.request_tail(1);
    let line = format!(
        " #{} sent by maxx edit-message (app.service)]: [edit#{}] 改了\n",
        sent.message.id, said.id
    );
    assert!(tail.contains(&line), "{tail}");
    let edits = "select count(*) from messages where event = 'edit'";
    assert_eq!(h.count(edits).await, 1);
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn what_a_program_says_reaches_the_running_core(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::says("嗯"));
    h.script.push(Answer::says("看到了"));
    h.send(at_max(0, " 第一句"));
    assert_eq!(h.said().await.1, "嗯");
    let draft = Draft {
        reply_to: None,
        nodes: vec![DraftNode::Text {
            text: "CI 全绿".into(),
        }],
    };
    let _sent = h
        .poster()
        .say(draft, Via::Say, crate::conversation::SayOptions::default())
        .unwrap();
    let (said, _) = h.said().await;
    h.send(at_max(2, " 第二句"));
    assert_eq!(h.said().await.1, "看到了");
    // Delivered to the core on the next trigger; posting alone does not start a model call.
    let tail = h.request_tail(1);
    let line = format!(" #{} sent by maxx say]: CI 全绿\n", said.id);
    assert!(tail.contains(&line), "{tail}");
    assert!(tail.ends_with(" 第二句"), "{tail}");
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
    assert_eq!(h.turns().await.len(), 1, "one core took both");
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_failed_call_says_so(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Fails(max_llm::Error::Status {
        status: 400,
        body: "nope".into(),
    }));
    h.send(at_max(0, " 在吗"));
    let (message, text) = h.said().await;
    assert_eq!(
        text,
        "```text\nerror: model request failed: the provider answered 400: nope\n```"
    );
    let Content::Message { reply_to, .. } = message.content else {
        unreachable!()
    };
    assert!(reply_to.is_some());
    assert_eq!(message.turn, None);
    assert_eq!(ingest::by(&message), ingest::By::Host);
    h.stop().await;
    let turns = h.turns().await;
    assert!(matches!(
        &turns[0].1,
        Some(Outcome::Failed {
            reason: FailReason::Model { .. }
        })
    ));
}

/// A call that fails before anything was said is made again, and the chat
/// sees only the answer.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_call_that_fails_with_nothing_said_is_made_again(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Fails(max_llm::Error::Status {
        status: 503,
        body: "busy".into(),
    }));
    h.script.push(Answer::says("好了"));
    h.send(at_max(0, " 在吗"));
    assert_eq!(h.said().await.1, "好了");
    h.stop().await;
    assert_eq!(h.script.calls(), 2);
    assert_eq!(h.outcome(0).await, Outcome::Answered);
}

/// A reply that breaks off after part of it was said isn't asked for again:
/// the turn fails, and whoever asked is told.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_reply_that_breaks_off_is_not_asked_for_again(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script
        .push(Answer::Breaks(vec!["第一段\n\n".into(), "第二".into()]));
    h.script.push(Answer::says("不该有这次"));
    h.send(at_max(0, " 在吗"));
    assert_eq!(h.said().await.1, "第一段");
    let (_, told) = h.said().await;
    assert!(told.contains("error: model request failed"), "{told}");
    h.stop().await;
    assert_eq!(h.script.calls(), 1);
    let outcome = h.outcome(0).await;
    assert!(
        matches!(
            outcome,
            Outcome::Failed {
                reason: FailReason::Model { .. }
            }
        ),
        "{outcome:?}"
    );
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn stopping_interrupts_a_call_that_outlasts_the_grace(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Hangs);
    h.send(at_max(0, " 在吗"));
    let deadline = Instant::now() + PATIENCE;
    while h.script.calls() == 0 {
        assert!(Instant::now() < deadline, "no model call");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.stop().await;
    assert_eq!(h.outcome(0).await, Outcome::Interrupted);
    assert_eq!(h.kept("select count(run) from turns").await, 1);
    let (_, said) = h.said().await;
    assert_eq!(
        said,
        "```text\nerror: interrupted: server is restarting\n```"
    );
}

/// The classifier follows the ledger as a program does and wakes Max by
/// asking his agent, saying which rows the wake is for: the turn starts
/// with them and the wake after them.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_judged_wake_starts_a_core(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    let verdict = r#"{"trigger": true, "reason": "在叫 Max"}"#;
    h.script.push(Answer::says(verdict));
    h.script.push(Answer::says("来了"));
    h.send(from_xiaoming(0, vec![text("max 你怎么看")]));
    assert_eq!(h.said().await.1, "来了");
    let volatile = h.request_tail(1);
    let (asked, woke) = volatile.rsplit_once("\n--- ").unwrap();
    assert!(asked.ends_with(" 小明 #1]: max 你怎么看"), "{volatile}");
    assert!(
        woke.ends_with(" max-wake (intent)]: [判定：在叫 Max]\n"),
        "{volatile}"
    );
    h.stop().await;
    let intent = h
        .count("select count(*) from llm_usage where purpose = 'intent'")
        .await;
    assert_eq!(intent, 1);
    // The wake is the agent's to keep, and no row of the ledger.
    let rows = "select count(*) from messages where internal";
    assert_eq!(h.count(rows).await, 0);
}

/// A verdict about rows a model has seen by the time it comes wakes nobody:
/// someone addressed Max meanwhile.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_wake_for_rows_a_model_has_seen_wakes_nobody(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.send(from_xiaohong(0, vec![text("max 怎么看")]));
    h.script.push(Answer::says("我看行"));
    h.send(at_max(1, " 你说呢"));
    assert_eq!(h.said().await.1, "我看行");
    let woke = h.wake("[判定：在叫 Max]", max_core::intent::SOURCE, &[1]);
    assert_eq!(woke.await, Ok(()));
    h.stop().await;
    assert_eq!(h.script.calls(), 1);
    assert_eq!(h.turns().await.len(), 1);
}

/// `/proactive` is the classifier's command: it reads the row in the ledger,
/// keeps the setting and answers, and the conversation's actor does neither.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn proactive_is_the_classifier_s_to_answer(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    // `小明` is nobody in the group, `小红` an admin of it; neither owns the bot.
    h.send(from_xiaoming(0, vec![me(), text("/proactive")]));
    assert_eq!(h.said().await.1, command::answer("proactive: on"));
    h.send(from_xiaoming(1, vec![me(), text("/proactive off")]));
    let denied = command::answer("permission denied: bot owner only");
    assert_eq!(h.said().await.1, denied);
    h.stop().await;
    assert_eq!(h.script.calls(), 0);

    let owned = Start {
        idle_window_secs: 300,
        xiaoming_owns: true,
        proactive: true,
    };
    let mut h = Harness::start(h.pool.clone(), owned).await;
    h.send(from_xiaoming(2, vec![me(), text("/proactive off")]));
    let (answer, said) = h.said().await;
    assert_eq!(said, command::answer("proactive: off"));
    assert_eq!(ingest::by(&answer), By::Host);
    // Nothing is asked about the chat from here on.
    h.send(from_xiaohong(3, vec![text("max 怎么看")]));
    h.script.push(Answer::says("在"));
    h.send(at_max(4, " 在吗"));
    assert_eq!(h.said().await.1, "在");
    // The setting is the classifier's own, a file of the conversation's
    // directory.
    let kept = std::fs::read_to_string(h.work.join(".max/intent.json")).unwrap();
    let kept: serde_json::Value = serde_json::from_str(&kept).unwrap();
    assert_eq!(kept, serde_json::json!({ "proactive": false }));
    h.stop().await;
    assert_eq!(h.script.calls(), 1);
}

/// A turn whose agent went while it was at work has no end of its own: the
/// agent that comes next ends it as lost and tells whoever it left without
/// an answer, and what woke it isn't read again.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_turn_whose_agent_went_is_lost_and_said_so(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Hangs);
    h.send(at_max(0, " 在吗"));
    h.calls_reach(1).await;
    h.crash().await;
    let (_, said) = h.said().await;
    assert_eq!(said, "```text\nerror: interrupted: Max restarted\n```");
    assert_eq!(h.outcome(0).await, Outcome::Lost);
    h.stop().await;
    assert_eq!(h.turns().await.len(), 1);
}

/// What a turn says names the last row its agent had read: after a `/kill`
/// the agent hasn't read yet, nothing of the turn is sent.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_kill_fences_what_was_said_before_it_was_read(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.send(from_xiaohong(0, vec![text("水")]));
    h.send(from_xiaohong(1, vec![me(), text("/kill")]));
    let draft = |said: &str| Draft {
        reply_to: None,
        nodes: vec![DraftNode::Text { text: said.into() }],
    };
    let before = h.poster().fenced(Some(MessageId::new(1)));
    assert_eq!(before.speak(draft("晚了")).await, Err(Refused::Killed));
    // The order's row comes after the command's.
    let after = h.poster().fenced(Some(MessageId::new(3)));
    let said = after.speak(draft("之后的")).await.unwrap();
    assert_eq!(h.said().await.0.id, said);
    h.stop().await;
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn kill_stops_the_core_quietly(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    h.script.push(Answer::Hangs);
    h.send(at_max(0, " 写篇长文"));
    let deadline = Instant::now() + PATIENCE;
    while h.script.calls() == 0 {
        assert!(Instant::now() < deadline, "no model call");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.send(from_xiaohong(1, vec![me(), text("/kill")]));
    let deadline = Instant::now() + PATIENCE;
    while h.turns().await[0].1.is_none() {
        assert!(Instant::now() < deadline, "the core didn't end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let (_, outcome) = h.turns().await.remove(0);
    assert_eq!(outcome, Some(Outcome::Interrupted));
    h.stop().await;
    assert!(h.outbound.try_recv().is_err(), "/kill isn't answered");
    // The order is a row of the ledger, right after its command.
    let ordered = "select count(*) from messages e join messages c on c.id = e.target_id \
                   where e.event = 'kill' and c.kind = 'command' and e.id = c.id + 1";
    assert_eq!(h.count(ordered).await, 1);
}

/// Verifies that a program's wake, which the agent keeps and the chat never
/// sees, is shown to both the woken core and subsequent turns (ordered
/// before Max's reply).
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_wake_is_kept_for_later_cores_to_read(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    // A turn's base ends at a row of the chat.
    h.send(from_xiaohong(100, vec![text("水")]));
    h.script.push(Answer::says("CI 挂了，我去看看"));
    assert_eq!(h.wake("CI 挂了", "program", &[]).await, Ok(()));
    // First outbound message is Max's reply; the wake itself is never sent.
    let (answer, said) = h.said().await;
    assert_eq!(said, "CI 挂了，我去看看");
    let line = " max-wake]: CI 挂了\n";
    let shown = h.request_tail(0);
    assert!(shown.contains(line), "{shown}");

    h.send(from_xiaohong(1, vec![me(), text("/kill")]));
    let deadline = Instant::now() + PATIENCE;
    while h.turns().await[0].1.is_none() {
        assert!(Instant::now() < deadline, "the core didn't end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    h.script.push(Answer::says("还没好"));
    h.send(at_max(2, " 修好了吗"));
    assert_eq!(h.said().await.1, "还没好");
    let shown = h.request_text(1);
    let woken = shown.find(line).unwrap_or_else(|| panic!("{shown}"));
    let answered = shown.find(&format!(" #{}]: CI 挂了，我去看看", answer.id));
    assert!(answered.is_some_and(|answered| woken < answered), "{shown}");
    // What wakes is on the row where it is the chat's: the message that
    // addressed Max as `direct`, and the command, which addressed Max too,
    // as nothing. The program's wake is no row.
    let direct = "select count(*) from messages where wake = 'direct' and not internal";
    assert_eq!(h.count(direct).await, 1);
    assert_eq!(
        h.count("select count(*) from messages where wake is not null or internal")
            .await,
        1
    );
    h.stop().await;
}

/// Verifies that a failed program-woken turn (with no direct user trigger)
/// sends nothing to the chat and records an internal failure row for future turns.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_failed_wake_is_told_to_later_turns(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.script.push(Answer::Fails(max_llm::Error::Status {
        status: 400,
        body: "nope".into(),
    }));
    h.send(from_xiaohong(100, vec![text("水")]));
    assert_eq!(h.wake("agent 做完了", "program", &[]).await, Ok(()));
    let deadline = Instant::now() + PATIENCE;
    // Wait for both the turn outcome and the subsequent failure row to commit.
    let told = "select count(*) from messages where raw->>'said_by' = 'failed'";
    while h.turns().await.first().is_none_or(|turn| turn.1.is_none()) || h.count(told).await == 0 {
        assert!(Instant::now() < deadline, "the core didn't end");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let failed: i64 = h
        .count("select id from messages where raw->>'said_by' = 'failed'")
        .await;

    h.script.push(Answer::says("刚才没接上，我看看"));
    h.send(at_max(1, " 好了吗"));
    // First outbound message is the next turn's reply.
    assert_eq!(h.said().await.1, "刚才没接上，我看看");
    let line = format!(
        " 出错 #{failed}]: error: model request failed: the provider answered 400: nope（这一轮停在这里，叫醒它的事没处理完）\n"
    );
    let shown = h.request_text(1);
    assert!(shown.contains(&line), "{shown}");
    h.stop().await;
}

/// Builds a [`Post`] paired with its delivery receipt receiver.
fn post(act: Act) -> (Post, oneshot::Receiver<Result<MessageId, Refused>>) {
    let (receipt, sent) = oneshot::channel();
    let post = Post {
        act,
        receipt: Some(receipt),
        seen: None,
    };
    (post, sent)
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_program_says_things_marked_as_its_own(pool: SqlitePool) {
    let mut h = Harness::new(pool, 300).await;
    // As the bus brings a program's `say`: a message that is cut already.
    let sending = max_proto::chat::Sending {
        draft: max_proto::Opaque(Draft {
            reply_to: None,
            nodes: vec![DraftNode::Text {
                text: "CI 全绿".into(),
            }],
        }),
        quiet: false,
        level: None,
        title: None,
        components: None,
        queued: false,
        via: Some("say".into()),
        seen: None,
        unit: Some("nightly.service".into()),
    };
    let (reply, result) = oneshot::channel();
    let call = Event::Call {
        act: service::acts::SEND.into(),
        args: serde_json::to_value(sending).unwrap(),
        unit: Some("nightly.service".into()),
        reply,
    };
    h.mailbox.send(call).unwrap();
    let outgoing = tokio::time::timeout(PATIENCE, h.outbound.recv())
        .await
        .unwrap()
        .unwrap();
    let row = outgoing.message;
    assert_eq!(
        row.content,
        Content::Message {
            reply_to: None,
            nodes: vec![Node::Text {
                text: "CI 全绿".into()
            }],
        }
    );
    assert_eq!(row.turn, None);
    outgoing.receipt.unwrap().send(Ok(row.id)).unwrap();
    let id = row.id.get();
    let result = tokio::time::timeout(PATIENCE, result).await.unwrap();
    assert_eq!(result.unwrap(), Ok(serde_json::json!({ "id": id })));
    let marked = "select count(*) from messages
        where raw->>'said_by' = 'program' and raw->>'unit' = 'nightly.service'";
    assert_eq!(h.count(marked).await, 1);

    // Model sees the rows attributed to `maxx say` and the calling guest unit.
    h.script.push(Answer::says("嗯"));
    h.send(from_xiaoming(0, vec![me(), text(" 刚才谁说的")]));
    h.said().await;
    let shown = h.request_text(0);
    let line = format!(" #{id} sent by maxx say (nightly.service)]: CI 全绿");
    assert!(shown.contains(&line), "{shown}");
    h.stop().await;
}

/// Verifies reaction ingestion and emission: reactions commit without waking,
/// removals with an empty sender name fall back to the sender's last known name,
/// unknown targets are dropped, and model inline reactions emit before text.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn reactions_are_rows_that_start_nothing(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.send(from_xiaoming(0, vec![text("周五去爬山？")]));
    let react = |target: &str, removed: bool, name: &str| {
        let mut inbound = from_xiaohong(9, vec![text("👍")]);
        inbound.sender.name = name.into();
        inbound.event = Some(InEvent::React {
            target: target.into(),
            removed,
        });
        inbound
    };
    h.send(react("MSG0", false, "小红"));
    h.send(react("MSG0", true, ""));
    h.send(react("MSG404", false, "小红"));
    // Inline model reaction emits as its own row before the reply text.
    h.script.push(Answer::says("[react#1: 🙌] 去"));
    h.send(at_max(1, " 去吗"));
    let reacted = tokio::time::timeout(PATIENCE, h.outbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reacted.message.content,
        Content::React {
            target: MessageId::new(1),
            nodes: vec![Node::Text {
                text: "🙌".into()
            }],
            removed: false,
        }
    );
    assert_eq!(h.said().await.1, "去");
    let shown = h.request_text(0);
    assert!(shown.contains(" 小红 #2]: [react#1: 👍]"), "{shown}");
    assert!(shown.contains(" 小红 #3]: [unreact#1: 👍]"), "{shown}");
    let reactions = "select count(*) from messages where event in ('react', 'unreact')";
    assert_eq!(h.count(reactions).await, 3);
    assert_eq!(h.turns().await.len(), 1);
    h.stop().await;
}

/// Verifies that component interaction (`Use`) events commit without waking,
/// round-trip cleanly through the ledger, and drop unknown targets.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn uses_are_rows_that_start_nothing(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.send(from_xiaoming(0, vec![text("今晚吃什么")]));
    let used = |target: &str, control: &str, values: &[&str]| {
        let mut inbound = from_xiaohong(9, Vec::new());
        inbound.native_id = String::new();
        inbound.event = Some(InEvent::Use {
            target: target.into(),
            control: control.into(),
            values: values.iter().map(|&value| value.to_owned()).collect(),
        });
        inbound
    };
    h.send(used("MSG0", "vote:yes", &[]));
    h.send(used("MSG0", "toppings", &["cheese", "ham, more"]));
    h.send(used("MSG404", "vote:yes", &[]));
    h.script.push(Answer::says("好"));
    h.send(at_max(1, " 选好了吗"));
    assert_eq!(h.said().await.1, "好");
    let shown = h.request_text(0);
    assert!(shown.contains(" 小红 #2]: [use#1: vote:yes]"), "{shown}");
    assert!(
        shown.contains(" 小红 #3]: [use#1: toppings = cheese, ham, more]"),
        "{shown}"
    );
    assert_eq!(h.turns().await.len(), 1);
    let (conversation, id): (i64, i64) = sqlx::query_as(
        "select conversation_id, id from messages where event = 'use' order by id desc limit 1",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let mut conn = h.pool.acquire().await.unwrap();
    let row = max_db::ledger::row(
        &mut conn,
        ConversationId::new(conversation),
        MessageId::new(id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        row.message.content,
        Content::Use {
            target: MessageId::new(1),
            control: "toppings".into(),
            values: vec!["cheese".into(), "ham, more".into()],
        }
    );
    h.stop().await;
}

/// Verifies that edit and delete events commit without waking, deduplicate
/// replayed deliveries, and attribute deletes (including of Max's messages) to
/// the original author.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn edits_and_deletions_are_rows_that_start_nothing(pool: SqlitePool) {
    let mut h = Harness::unprompted(pool, 300).await;
    h.send(from_xiaoming(0, vec![text("周五去爬山？")]));
    let edit = || {
        let mut inbound = from_xiaoming(9, vec![text("周六去爬山？")]);
        inbound.native_id = "MSG0@1".into();
        inbound.event = Some(InEvent::Edit {
            target: "MSG0".into(),
        });
        inbound
    };
    let delete = || {
        let mut inbound = from_xiaohong(9, Vec::new());
        inbound.native_id = String::new();
        inbound.sender.name = String::new();
        inbound.event = Some(InEvent::Unsend {
            target: "MSG0".into(),
        });
        inbound
    };
    h.send(edit());
    h.send(edit());
    h.send(delete());
    h.send(delete());
    h.script.push(Answer::says("好"));
    h.send(at_max(1, " 去吗"));
    let (answer, text) = h.said().await;
    assert_eq!(text, "好");
    let shown = h.request_text(0);
    assert!(
        shown.contains(" 小明 #2]: [edit#1] 周六去爬山？"),
        "{shown}"
    );
    assert!(shown.contains(" 小明 #3]: [unsend#1]"), "{shown}");
    let events = "select count(*) from messages where event in ('edit', 'unsend')";
    assert_eq!(h.count(events).await, 2);
    assert_eq!(h.turns().await.len(), 1);
    // Admin deletes Max's message; platform identifies it via the recorded delivery ID.
    let delivered = "insert into deliveries (message_id, endpoint_id, status, native_id, at) \
                     select id, endpoint_id, 'sent', 'BOT1', 0 from messages where id = $1";
    sqlx::query(delivered)
        .bind(answer.id.get())
        .execute(&h.pool)
        .await
        .unwrap();
    let delete = || {
        let mut inbound = delete();
        inbound.event = Some(InEvent::Unsend {
            target: "BOT1".into(),
        });
        inbound
    };
    h.send(delete());
    h.send(delete());
    h.stop().await;
    let own = "select count(*) from messages u join deliveries d on d.message_id = u.target_id \
               where u.event = 'unsend' and d.native_id = 'BOT1'";
    assert_eq!(h.count(own).await, 1);
    assert_eq!(h.count(events).await, 3);
}

#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn stop_ends_the_turn_and_nothing_starts_until_start(pool: SqlitePool) {
    // `小明` is a bot owner here; disable proactive mode to avoid classifier races.
    let owned = Start {
        idle_window_secs: 300,
        xiaoming_owns: true,
        proactive: false,
    };
    let mut h = Harness::start(pool, owned).await;
    h.script.push(Answer::Hangs);
    h.send(at_max(0, " 写篇长文"));
    h.calls_reach(1).await;
    // `小红` is a group admin.
    h.send(from_xiaohong(1, vec![me(), text("/stop")]));
    assert_eq!(
        h.said().await.1,
        command::answer("stopped; run @maxx /start to resume")
    );
    assert_eq!(h.outcome(0).await, Outcome::Interrupted);

    // Direct mentions are recorded without waking; commands still execute.
    h.send(at_max(2, " 在吗"));
    h.send(from_xiaohong(3, vec![me(), text("/stop")]));
    assert_eq!(h.said().await.1, command::answer("already stopped"));
    h.send(from_xiaohong(4, vec![me(), text("/status")]));
    let status = h.said().await.1;
    assert!(status.contains("**state**: stopped"), "{status}");
    // The agent answers under `/stop` too.
    assert_eq!(h.said().await.1, "**model**: `big · high`\n**idle**: 5m");
    // VM programs cannot post, wake, or mute while stopped; read operations remain allowed.
    let draft = Draft {
        reply_to: None,
        nodes: vec![DraftNode::Text {
            text: "CI 挂了".into(),
        }],
    };
    let stopped = Refused::from(Refusal::Stopped);
    assert_eq!(
        stopped.to_string(),
        "Max is stopped here (/stop), so this wasn't done"
    );
    let (say, sent) = post(Act::Say {
        draft,
        via: Via::Say,
        options: crate::conversation::SayOptions::default(),
        unit: None,
    });
    h.mailbox.send(Event::Post(say)).unwrap();
    assert_eq!(sent.await.unwrap(), Err(stopped.clone()));
    let unavailable = max_proto::agent::Refused::Unavailable;
    assert_eq!(h.wake("CI 挂了", "program", &[]).await, Err(unavailable));
    let (reply, muted) = oneshot::channel();
    let call = Event::Call {
        act: service::acts::MUTE.into(),
        args: serde_json::json!({ "member": 1, "seconds": 60 }),
        unit: None,
        reply,
    };
    h.mailbox.send(call).unwrap();
    let refused = service::Failure::new("refused", stopped.to_string());
    assert_eq!(muted.await.unwrap().unwrap_err(), refused);
    assert_eq!(h.turns().await.len(), 1);

    // `小明` is a bot owner and can run `/start`.
    h.send(from_xiaoming(5, vec![me(), text("/start")]));
    assert_eq!(h.said().await.1, command::answer("resumed"));
    h.send(from_xiaoming(6, vec![me(), text("/start")]));
    assert_eq!(h.said().await.1, command::answer("already running"));
    h.script.push(Answer::says("在"));
    h.send(from_xiaohong(7, vec![me(), text(" 在吗")]));
    assert_eq!(h.said().await.1, "在");
    // The turn after `/start` reads the commands and their answers, and
    // none of the rows of what they ordered.
    let shown = h.request_text(1);
    assert!(
        shown.contains("/stop") && !shown.contains("[stop#"),
        "{shown}"
    );
    h.stop().await;
    assert_eq!(h.turns().await.len(), 2);
    let stopped = "select count(*) from conversation_settings where stopped";
    assert_eq!(h.count(stopped).await, 0);
    // One row for each command that changed something, in their order.
    assert_eq!(
        h.count("select count(*) from messages where kind = 'event'")
            .await,
        2
    );
    let orders = "select count(*) from messages s join messages t on s.id < t.id \
                  where s.event = 'stop' and t.event = 'start'";
    assert_eq!(h.count(orders).await, 1);
}

/// Verifies that stop/shutdown refusals depend solely on [`Does`] side-effect flags.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn one_rule_says_what_is_refused(pool: SqlitePool) {
    let mut conn = pool.acquire().await.unwrap();
    let place = Arc::new(group(&mut conn).await);
    drop(conn);
    let (shared, _outbound) = shared(&pool, BTreeSet::new()).await;
    let (mailbox, _events) = mpsc::unbounded_channel();
    let mut actor = Conversation::new(Arc::new(shared), place, mailbox)
        .await
        .unwrap();
    let kinds = [Does::ACTS, Does::RUNS, Does::STARTS];
    let refused = |actor: &Conversation| kinds.map(|does| actor.refuses(does));
    let (stopped, stopping) = (Some(Refusal::Stopped), Some(Refusal::Stopping));

    // Normal operation: all event classes are allowed.
    assert_eq!(refused(&actor), [None; 3]);
    // Under `/stop`: actions are refused; non-acting runs are allowed.
    actor.settings.stopped = true;
    assert_eq!(refused(&actor), [stopped, None, stopped]);
    // During shutdown: starting new work is refused; in-flight actions finish.
    actor.settings.stopped = false;
    actor.stopping = Some(Instant::now());
    assert_eq!(refused(&actor), [None, stopping, stopping]);
    actor.settings.stopped = true;
    assert_eq!(refused(&actor), [stopped, stopping, stopped]);
}

/// Verifies that one who follows the ledger reads every row in the order it
/// was committed, however far behind: the chat's messages and what a
/// command ordered.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn one_who_follows_the_ledger_reads_every_row_in_order(pool: SqlitePool) {
    let owned = Start {
        idle_window_secs: 300,
        xiaoming_owns: true,
        proactive: false,
    };
    let mut h = Harness::start(pool, owned).await;
    let follow = async |h: &Harness| {
        let (reply, followed) = oneshot::channel();
        h.mailbox.send(Event::Follow(reply)).unwrap();
        followed.await.unwrap()
    };
    // One follows from the start and reads nothing until 1,200 rows are in.
    let mut behind = follow(&h).await;
    behind.after(0);
    for n in 0..1200 {
        h.send(from_xiaohong(n, vec![text("水")]));
    }
    // Another follows from the head as it is then, and reads what comes after.
    let mut live = follow(&h).await;
    h.script.push(Answer::says("我去看看"));
    assert_eq!(h.wake("CI 挂了", "program", &[]).await, Ok(()));
    assert_eq!(h.said().await.1, "我去看看");
    h.send(from_xiaoming(1200, vec![me(), text("/stop")]));
    h.said().await;

    let mut ids = Vec::new();
    while ids.len() < 1204 {
        let rows = tokio::time::timeout(PATIENCE, behind.next()).await;
        let rows = rows.expect("no more rows").unwrap().unwrap();
        ids.extend(rows.iter().map(|row| row.message.id.get()));
    }
    assert_eq!(ids, (ids[0]..ids[0] + 1204).collect::<Vec<_>>());
    assert_eq!(behind.cursor(), behind.head());

    let mut read = Vec::new();
    while read.len() < 4 {
        let rows = tokio::time::timeout(PATIENCE, live.next()).await;
        read.extend(rows.expect("no more rows").unwrap().unwrap());
    }
    let shown: Vec<_> = read
        .iter()
        .map(|row| {
            let message = &row.message;
            let order = match message.content {
                Content::Order { order, .. } => Some(order),
                _ => None,
            };
            (
                message.wake.as_deref(),
                message.internal,
                row.command,
                order,
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            // Max's answer to a wake, /stop, what it orders, its answer.
            (None, false, false, None),
            (None, false, true, None),
            (None, false, false, Some(Order::Stop)),
            (None, false, false, None),
        ]
    );
    assert_eq!(read[0].message.id.get(), ids[1200]);

    // With the actor gone there is nothing more to follow.
    h.stop().await;
    drop(h);
    let ended = tokio::time::timeout(PATIENCE, live.next()).await;
    assert!(matches!(ended, Ok(Ok(None))), "{ended:?}");
}
