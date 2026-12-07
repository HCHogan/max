use super::*;
use crate::item::{Protocol, ToolCall, Usage};
use std::sync::Arc;

fn spec(window: u32, max_output: Option<u32>) -> RunSpec {
    RunSpec {
        model: ModelTag {
            protocol: Protocol::Responses,
            model: "m".into(),
        },
        window,
        max_output,
    }
}

fn base(tokens: u32) -> Context {
    Context {
        items: [Item::new(
            ItemKind::System {
                text: "人设".into(),
            },
            tokens,
        )]
        .map(Arc::new)
        .into(),
        roster: [PrincipalId::new(12)].into(),
    }
}

fn wake(id: i64) -> Wake {
    Wake {
        ids: vec![MessageId::new(id)],
        reason: Reason::Direct,
        item: None,
    }
}

fn messages(id: i64, tokens: u32) -> Input {
    let text = format!("[10:00 小明 #{id}]: 消息{id}");
    Input::Messages {
        ids: vec![MessageId::new(id)],
        item: Item::new(ItemKind::user(text), tokens),
        people: Vec::new(),
    }
}

fn from_model(kind: ItemKind) -> Item {
    Item {
        kind,
        source: Some(spec(0, None).model),
        opaque: None,
        tokens: 10,
    }
}

fn usage(input: u32) -> Usage {
    Usage {
        input,
        output: 10,
        ..Usage::default()
    }
}

fn says(text: &str) -> ModelOutput {
    ModelOutput {
        items: vec![from_model(ItemKind::Assistant { text: text.into() })],
        usage: usage(1000),
    }
}

fn calls(calls: &[(&str, &str)]) -> ModelOutput {
    let items = calls
        .iter()
        .map(|(id, name)| {
            let arguments = r#"{"command": "ls", "code": "return 1"}"#.into();
            let call = ToolCall {
                id: CallId::new(*id),
                name: (*name).into(),
                arguments,
            };
            from_model(ItemKind::ToolCall(call))
        })
        .collect();
    ModelOutput {
        items,
        usage: usage(1000),
    }
}

fn result(tokens: u32) -> ToolOutput {
    ToolOutput::text("ok", false, tokens)
}

fn call_model(run: &mut Run) -> Request {
    match run.next_step() {
        Step::CallModel(request) => request,
        other => panic!("expected a model call, got {other:?}"),
    }
}

fn run_tools(run: &mut Run) -> Vec<CallId> {
    match run.next_step() {
        Step::RunTools(calls) => calls.into_iter().map(|call| call.id).collect(),
        other => panic!("expected tools, got {other:?}"),
    }
}

fn assert_idle(run: &mut Run) {
    assert!(matches!(run.next_step(), Step::Idle));
}

fn texts(request: &Request) -> Vec<String> {
    request
        .items
        .iter()
        .map(|item| match &item.kind {
            ItemKind::System { text }
            | ItemKind::User { text, .. }
            | ItemKind::Assistant { text } => text.clone(),
            ItemKind::ToolCall(call) => format!("call {}", call.id),
            ItemKind::ToolResult { call, output } => {
                format!("result {call} error={}", output.error)
            }
            ItemKind::Reasoning { .. } => "reasoning".into(),
        })
        .collect()
}

#[test]
fn the_limit() {
    // 400k window - 128k output - 20k (5% margin) = 252k available;
    // minus 100k base leaves 152k (below the 200k half-window cap).
    assert_eq!(spec(400_000, Some(128_000)).limit(100_000), 152_000);
    assert_eq!(spec(400_000, Some(128_000)).limit(10_000), 200_000);
    assert_eq!(spec(10_000, None).limit(1_000), 5_000);
    assert_eq!(spec(10_000, None).limit(9_000), 0);
}

#[test]
fn answers_and_goes_idle() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![Input::Wake(wake(1))]);
    assert_eq!(texts(&call_model(&mut run)), ["人设"]);
    assert!(run.is_busy());
    assert_idle(&mut run);
    run.model_output(says("好")).unwrap();
    assert_idle(&mut run);
    assert!(run.is_idle());
    assert!(run.unhandled().is_empty());
    assert_eq!(run.outcome(), Outcome::Answered);
}

#[test]
fn chatter_waits_for_a_trigger() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![]);
    call_model(&mut run);
    run.model_output(says("[silence]")).unwrap();
    assert_eq!(run.outcome(), Outcome::Silent);
    run.input(messages(2, 5)).unwrap();
    assert_idle(&mut run);
    run.input(messages(3, 5)).unwrap();
    assert_idle(&mut run);
    run.input(Input::Wake(wake(3))).unwrap();
    let request = call_model(&mut run);
    assert_eq!(
        texts(&request).last().unwrap(),
        "[新消息]\n[10:00 小明 #2]: 消息2\n[10:00 小明 #3]: 消息3"
    );
}

#[test]
fn inputs_wait_for_the_tool_batch() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![]);
    call_model(&mut run);
    run.model_output(calls(&[("a", "shell"), ("b", "run_code")]))
        .unwrap();
    assert_eq!(run_tools(&mut run), [CallId::new("a"), CallId::new("b")]);
    run.input(messages(2, 5)).unwrap();
    run.input(Input::Wake(wake(2))).unwrap();
    run.tool_result(CallId::new("b"), result(5)).unwrap();
    assert!(run.is_busy());
    assert_idle(&mut run);
    run.tool_result(CallId::new("a"), result(5)).unwrap();
    let request = call_model(&mut run);
    assert_eq!(
        texts(&request)[1..],
        [
            "call a",
            "call b",
            "result b error=false",
            "result a error=false",
            "[新消息]\n[10:00 小明 #2]: 消息2",
        ]
    );
}

#[test]
fn malformed_calls_get_an_error_and_never_run() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![]);
    call_model(&mut run);
    run.model_output(calls(&[("a", "send_message"), ("b", "shell")]))
        .unwrap();
    assert_eq!(run_tools(&mut run), [CallId::new("b")]);
    run.tool_result(CallId::new("b"), result(5)).unwrap();
    let request = call_model(&mut run);
    assert_eq!(
        texts(&request)[1..],
        [
            "call a",
            "call b",
            "result a error=true",
            "result b error=false"
        ]
    );
    // Only malformed calls: immediately schedule another model call.
    run.model_output(calls(&[("c", "nope")])).unwrap();
    call_model(&mut run);
}

#[test]
fn the_record_is_what_the_model_saw_and_said() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![Input::Wake(wake(1))]);
    call_model(&mut run);
    run.model_output(calls(&[("a", "shell")])).unwrap();
    run_tools(&mut run);
    run.tool_result(CallId::new("a"), result(5)).unwrap();
    run.input(messages(2, 5)).unwrap();
    let request = call_model(&mut run);
    let record = run.record();
    let shown: Vec<&Arc<Item>> = record.base.items.iter().chain(record.transcript).collect();
    assert_eq!(shown, request.items.iter().collect::<Vec<_>>());
    // The model output appears once in the transcript.
    run.model_output(says("好")).unwrap();
    let json = serde_json::to_value(run.record()).unwrap();
    assert_eq!(json["transcript"].as_array().unwrap().len(), 4);
    assert_eq!(json["spec"]["window"], 400_000);
}

#[test]
fn a_trigger_is_handled_at_the_next_output_without_tools() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![Input::Wake(wake(1))]);
    call_model(&mut run);
    run.input(Input::Wake(wake(2))).unwrap();
    run.model_output(calls(&[("a", "shell")])).unwrap();
    run_tools(&mut run);
    run.tool_result(CallId::new("a"), result(5)).unwrap();
    call_model(&mut run);
    // The model has seen both wakes but has not yet produced a tool-free reply.
    assert_eq!(run.unhandled().len(), 2);
    run.model_output(says("好")).unwrap();
    assert!(run.unhandled().is_empty());
    run.input(Input::Wake(wake(3))).unwrap();
    assert_eq!(run.unhandled(), [wake(3)]);
}

/// Verifies that answering a direct mention marks it handled even if a
/// programmatic wake arrives mid-call; if the follow-up call fails, only the
/// new wake remains unhandled.
#[test]
fn a_wake_during_an_answer_leaves_what_was_answered_handled() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![Input::Wake(wake(1))]);
    call_model(&mut run);
    // Programmatic wake arrives while the model is answering the direct trigger.
    let program = Wake {
        ids: vec![MessageId::new(2)],
        reason: Reason::Program,
        item: None,
    };
    run.input(Input::Wake(program.clone())).unwrap();
    run.model_output(says("好")).unwrap();
    // Direct trigger is handled; only the unseen programmatic wake remains.
    assert_eq!(run.unhandled(), std::slice::from_ref(&program));
    call_model(&mut run);
    let error = "the provider answered 500".to_owned();
    run.fail(FailReason::Model { error }).unwrap();
    assert_eq!(run.unhandled(), [program]);
}

#[test]
fn interrupt_closes_open_calls() {
    let mut run = Run::new(spec(400_000, None), base(100), vec![]);
    call_model(&mut run);
    run.model_output(calls(&[("a", "shell"), ("b", "shell")]))
        .unwrap();
    run_tools(&mut run);
    run.tool_result(CallId::new("a"), result(5)).unwrap();
    run.interrupt().unwrap();
    assert!(!run.is_busy());
    assert_idle(&mut run);
    assert_eq!(run.outcome(), Outcome::Interrupted);
    assert_eq!(run.input(messages(2, 5)), Err(Rejected::Ended));
    let transcript = run.transcript.iter().filter_map(|item| match &item.kind {
        ItemKind::ToolResult { call, output } => Some((call.as_str(), output.error)),
        _ => None,
    });
    assert_eq!(transcript.collect::<Vec<_>>(), [("a", false), ("b", true)]);
}
