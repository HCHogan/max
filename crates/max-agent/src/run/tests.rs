use avouch::{ToolCall, Usage};

use super::*;

fn spec(window: u32) -> Spec {
    Spec {
        model: "provider/model".into(),
        protocol: max_wire::Protocol::Messages,
        window,
        max_output: Some(1000),
    }
}

fn direct(id: EventId) -> Wake {
    Wake {
        ids: vec![id],
        direct: true,
    }
}

fn base() -> Vec<Arc<Item>> {
    vec![
        Arc::new(Item::system("你是 Max。")),
        Arc::new(Item::user("[新消息]\n…")),
    ]
}

fn said(text: &str) -> ModelOutput {
    output(vec![avouch::Item::new(ItemKind::Assistant {
        text: text.into(),
    })])
}

fn calling(id: &str, name: &str, arguments: &str) -> ModelOutput {
    output(vec![avouch::Item::new(ItemKind::ToolCall(ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }))])
}

fn output(items: Vec<avouch::Item>) -> ModelOutput {
    ModelOutput {
        items: items.into_iter().map(Item::new).collect(),
        usage: Usage::default(),
    }
}

fn call_model(run: &mut Run) -> Vec<Arc<Item>> {
    match run.next_step() {
        Step::CallModel(items) => items,
        step => panic!("expected a model call, got {step:?}"),
    }
}

fn texts(items: &[Arc<Item>]) -> Vec<String> {
    let text = |item: &Arc<Item>| match &item.item.kind {
        ItemKind::System { text } | ItemKind::Assistant { text } => text.clone(),
        ItemKind::User { parts } | ItemKind::ToolResult { parts, .. } => parts
            .iter()
            .map(|part| match part {
                Part::Text { text } => text.clone(),
                _ => "<media>".into(),
            })
            .collect(),
        ItemKind::ToolCall(call) => format!("call {}", call.arguments),
        ItemKind::Reasoning { .. } => "reasoning".into(),
    };
    items.iter().map(text).collect()
}

/// A wake, a tool call and its result, an answer; then the turn waits,
/// and a wake while it waits calls the model again with the chat's lines.
#[test]
fn a_turn() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(7)]);
    assert_eq!(call_model(&mut run).len(), 2);
    assert_eq!(run.next_step(), Step::Idle);
    run.model_output(calling("c1", "shell", r#"{"command": "date"}"#))
        .unwrap();
    let Step::RunTools(calls) = run.next_step() else {
        panic!("expected tools");
    };
    assert_eq!(calls[0].command, "date");
    assert_eq!(calls[0].limit, tools::RUN_TIME);
    assert_eq!(
        run.tool_result("c2", vec![], 0, false),
        Err(Rejected::UnknownCall)
    );
    run.tool_result("c1", vec![Part::text("exit status 0")], 0, false)
        .unwrap();
    let items = call_model(&mut run);
    assert_eq!(
        texts(&items[2..]),
        ["call {\"command\": \"date\"}", "exit status 0"]
    );
    run.model_output(said("现在是中午")).unwrap();
    assert!(run.is_idle());
    assert!(run.unhandled().is_empty());
    assert_eq!(run.outcome(), Outcome::Answered);

    // Lines alone wait for a wake.
    run.lines(vec![Part::text("12:31 小明 (#8): 嗯\n")])
        .unwrap();
    assert_eq!(run.next_step(), Step::Idle);
    run.wake(direct(9)).unwrap();
    run.lines(vec![Part::text("12:32 小明 (#9): <@1> 再说说\n")])
        .unwrap();
    let items = call_model(&mut run);
    assert_eq!(
        texts(&items[items.len() - 1..]),
        ["[新消息]\n12:31 小明 (#8): 嗯\n12:32 小明 (#9): <@1> 再说说\n"]
    );
    assert_eq!(run.unhandled(), [direct(9)]);
    run.model_output(said("<silence>")).unwrap();
    assert!(run.unhandled().is_empty());
    assert_eq!(run.transcript().len(), 5);
}

/// A wake that comes while the model is called is shown at the next call,
/// and isn't answered by the output of the call it missed.
#[test]
fn a_wake_during_a_call() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    call_model(&mut run);
    run.wake(direct(2)).unwrap();
    run.model_output(said("一")).unwrap();
    assert!(!run.is_idle());
    assert_eq!(run.unhandled(), [direct(2)]);
    call_model(&mut run);
    run.model_output(said("二")).unwrap();
    assert!(run.unhandled().is_empty() && run.is_idle());
}

/// A call taken back for a follow-up: the model is called again with the
/// follow-up, both wakes are answered by that call, and the output of the
/// one taken back is refused.
#[test]
fn a_retracted_call() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    call_model(&mut run);
    assert_eq!(run.retract(), Ok(()));
    assert_eq!(run.retract(), Err(Rejected::NoModelCall));
    run.wake(direct(2)).unwrap();
    run.lines(vec![Part::text("12:31 小明 (#2): 还有一件事\n")])
        .unwrap();
    let items = call_model(&mut run);
    assert_eq!(
        texts(&items[items.len() - 1..]),
        ["[新消息]\n12:31 小明 (#2): 还有一件事\n"]
    );
    run.model_output(said("两件都好")).unwrap();
    assert!(run.unhandled().is_empty() && run.is_idle());
    assert_eq!(run.model_output(said("旧的")), Err(Rejected::NoModelCall));
}

/// A call of another tool, or with wrong arguments, gets its error as its
/// result and the model is called again; a turn that said nothing is silent.
#[test]
fn malformed_calls() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    call_model(&mut run);
    run.model_output(calling("c1", "history", "{}")).unwrap();
    let items = call_model(&mut run);
    let last = texts(&items[items.len() - 1..]);
    assert!(last[0].contains("maxx history"), "{last:?}");
    run.model_output(calling("c2", "shell", r#"{"command": " "}"#))
        .unwrap();
    call_model(&mut run);
    run.model_output(calling("c3", "shell", "not json"))
        .unwrap();
    call_model(&mut run);
    assert_eq!(run.unhandled(), [direct(1)]);
    run.model_output(said("")).unwrap();
    assert_eq!(run.outcome(), Outcome::Silent);
}

#[test]
fn background_limits() {
    let mut run = Run::new(spec(100_000), base(), vec![]);
    call_model(&mut run);
    let arguments = r#"{"command": "sleep 1", "background": true, "timeout_ms": 999999999999}"#;
    run.model_output(calling("c1", "shell", arguments)).unwrap();
    let Step::RunTools(calls) = run.next_step() else {
        panic!("expected tools");
    };
    assert!(calls[0].background);
    assert_eq!(calls[0].limit, tools::BACKGROUND_TIME_MAX);
}

/// Near the limit the model is warned once; past it after the warning the
/// turn is at its limit.
#[test]
fn the_limit() {
    // A window of 20,000: 20,000 - 1,000 - 1,000 - base, at most 10,000.
    let mut run = Run::new(spec(20_000), base(), vec![direct(1)]);
    call_model(&mut run);
    let big = "字".repeat(9_500);
    run.model_output(calling("c1", "shell", r#"{"command": "x"}"#))
        .unwrap();
    run.next_step();
    run.tool_result("c1", vec![Part::text(big.clone())], 0, false)
        .unwrap();
    assert!(!run.at_limit());
    let items = call_model(&mut run);
    assert_eq!(texts(&items[items.len() - 1..]), [WARNING]);
    run.model_output(calling("c2", "shell", r#"{"command": "x"}"#))
        .unwrap();
    run.next_step();
    run.tool_result("c2", vec![Part::text(big)], 0, false)
        .unwrap();
    assert!(run.at_limit());
    let items = call_model(&mut run);
    assert_eq!(
        items
            .iter()
            .filter(|item| texts(&[Arc::clone(item)])[0] == WARNING)
            .count(),
        1
    );
}

#[test]
fn ending() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    call_model(&mut run);
    run.interrupt();
    run.fail("too late");
    assert_eq!(run.outcome(), Outcome::Interrupted);
    assert_eq!(run.model_output(said("x")), Err(Rejected::Ended));
    assert_eq!(run.wake(direct(2)), Err(Rejected::Ended));
    assert_eq!(run.next_step(), Step::Idle);
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    run.fail("the model is gone");
    assert_eq!(run.outcome(), Outcome::Failed("the model is gone".into()));
    assert_eq!(run.unhandled(), [direct(1)]);
    assert!(Run::new(spec(1000), base(), vec![]).at_limit());
}

#[test]
fn interrupt_closes_pending_calls() {
    let mut run = Run::new(spec(100_000), base(), vec![direct(1)]);
    call_model(&mut run);
    run.model_output(output(vec![
        avouch::Item::new(ItemKind::ToolCall(ToolCall {
            id: "c1".into(),
            name: "shell".into(),
            arguments: r#"{"command": "echo ok"}"#.into(),
        })),
        avouch::Item::new(ItemKind::ToolCall(ToolCall {
            id: "c2".into(),
            name: "shell".into(),
            arguments: r#"{"command": "systemctl restart max-agent"}"#.into(),
        })),
    ]))
    .unwrap();
    let _ = run.next_step();
    run.tool_result("c1", vec![Part::text("ok")], 0, false)
        .unwrap();
    assert_eq!(run.pending_calls().len(), 1);
    assert_eq!(run.pending_calls()[0].id, "c2");
    run.interrupt();
    assert!(run.pending_calls().is_empty());
    assert_eq!(run.outcome(), Outcome::Interrupted);
    let results: Vec<(&str, bool, &str)> = run
        .transcript()
        .iter()
        .filter_map(|item| match &item.item.kind {
            ItemKind::ToolResult { call, parts, error } => {
                let text = match parts.first() {
                    Some(Part::Text { text }) => text.as_str(),
                    _ => "",
                };
                Some((call.as_str(), *error, text))
            }
            _ => None,
        })
        .collect();
    assert_eq!(results, [("c1", false, "ok"), ("c2", true, "interrupted")]);

    // A call interrupted before next_step() started it also gets a result.
    let mut run = Run::new(spec(100_000), base(), vec![direct(2)]);
    call_model(&mut run);
    run.model_output(calling("c3", "shell", r#"{"command": "date"}"#))
        .unwrap();
    assert_eq!(run.pending_calls().len(), 1);
    run.interrupt();
    assert!(run.pending_calls().is_empty());
    assert!(matches!(
        &run.transcript().last().unwrap().item.kind,
        ItemKind::ToolResult { call, error: true, .. } if call == "c3"
    ));

    // Failing while calls are pending closes them too.
    let mut run = Run::new(spec(100_000), base(), vec![direct(3)]);
    call_model(&mut run);
    run.model_output(calling("c4", "shell", r#"{"command": "date"}"#))
        .unwrap();
    run.fail("out of context");
    assert!(run.pending_calls().is_empty());
    assert!(matches!(
        &run.transcript().last().unwrap().item.kind,
        ItemKind::ToolResult { call, error: true, .. } if call == "c4"
    ));
}
