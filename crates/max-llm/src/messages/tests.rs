use std::collections::BTreeSet;
use std::sync::Arc;

use max_core::ids::MessageId;
use max_core::item::{Part, Protocol};
use max_core::message::{MediaKind, MediaRef, Sha256};
use max_core::tools::TOOLS;
use serde_json::json;

use super::*;
use crate::Medium;

/// The body as the provider reads it.
fn sent(request: &Request, options: &Options, pictures: &Pictures) -> Value {
    serde_json::to_value(body(request, options, pictures)).unwrap()
}

fn claude() -> ModelTag {
    ModelTag {
        protocol: Protocol::Messages,
        model: "claude-opus-5-5".into(),
    }
}

fn from(model: &ModelTag, kind: ItemKind, raw: Option<Value>) -> Item {
    Item {
        kind,
        source: Some(model.clone()),
        opaque: raw,
        tokens: 0,
    }
}

fn call(id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: CallId::new(id),
        name: "run_code".into(),
        arguments: arguments.into(),
    }
}

fn result(id: &str, error: bool) -> Item {
    Item::new(
        ItemKind::ToolResult {
            call: CallId::new(id),
            output: ToolOutput::text("1", error, 1),
        },
        1,
    )
}

fn request(items: Vec<Item>) -> Request {
    Request {
        model: claude(),
        items: items.into_iter().map(Arc::new).collect(),
        tools: &*TOOLS,
        max_output: None,
        roster: BTreeSet::new(),
    }
}

#[test]
fn a_request() {
    let other = ModelTag {
        protocol: Protocol::Responses,
        model: "gpt-5.6-luna".into(),
    };
    let thinking = json!({ "type": "thinking", "thinking": "先算", "signature": "sig" });
    let request = request(vec![
        Item::new(
            ItemKind::System {
                text: "你是 Max。".into(),
            },
            5,
        ),
        // The tail in three pieces, then the volatile block.
        Item::new(ItemKind::user("[1] 甲：早"), 5),
        Item::new(ItemKind::user("[2] 乙：hi"), 5),
        Item::new(ItemKind::user("[3] 丙：在吗"), 5),
        Item::new(ItemKind::user("12:00\n[4] 小明：@你 算一下"), 5),
        from(
            &claude(),
            ItemKind::Reasoning {
                text: Some("先算".into()),
            },
            Some(thinking.clone()),
        ),
        from(&claude(), ItemKind::Assistant { text: "好".into() }, None),
        from(
            &claude(),
            ItemKind::ToolCall(call("c1", r#"{"code": "2**64"}"#)),
            None,
        ),
        result("c1", true),
        // Another model's: its reasoning goes, its call is rebuilt, and
        // arguments that aren't an object become one.
        from(
            &other,
            ItemKind::Reasoning { text: None },
            Some(json!({ "type": "reasoning", "encrypted_content": "gAAA" })),
        ),
        from(&other, ItemKind::ToolCall(call("c2", r#"{"co"#)), None),
        result("c2", false),
    ]);
    let options = Options {
        effort: Some("high".into()),
        cache_ttl: CacheTtl::Hour,
        ..Options::default()
    };
    let body = sent(&request, &options, &Pictures::default());
    let hour = json!({ "type": "ephemeral", "ttl": "1h" });
    assert_eq!(
        body["system"],
        json!([{ "type": "text", "text": "你是 Max。", "cache_control": hour }])
    );
    assert_eq!(
        body["messages"],
        json!([
            { "role": "user", "content": [
                { "type": "text", "text": "[1] 甲：早" },
                { "type": "text", "text": "[2] 乙：hi", "cache_control": hour },
                { "type": "text", "text": "[3] 丙：在吗", "cache_control": hour },
                { "type": "text", "text": "12:00\n[4] 小明：@你 算一下" },
            ] },
            { "role": "assistant", "content": [
                thinking,
                { "type": "text", "text": "好" },
                { "type": "tool_use", "id": "c1", "name": "run_code", "input": { "code": "2**64" } },
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "c1", "content": "1", "is_error": true },
            ] },
            { "role": "assistant", "content": [
                { "type": "tool_use", "id": "c2", "name": "run_code", "input": {} },
            ] },
            { "role": "user", "content": [
                { "type": "tool_result", "tool_use_id": "c2", "content": "1",
                  "cache_control": { "type": "ephemeral" } },
            ] },
        ])
    );
    assert_eq!(body["max_tokens"], MAX_TOKENS);
    assert_eq!(body["stream"], true);
    assert_eq!(
        body["thinking"],
        json!({ "type": "adaptive", "display": "summarized" })
    );
    assert_eq!(body["output_config"], json!({ "effort": "high" }));
    assert_eq!(body["tools"][0]["name"], "run_code");
    assert_eq!(
        body["tools"][0]["input_schema"]["required"],
        json!(["code"])
    );
    assert!(body.get("temperature").is_none());
}

/// The first call of a turn marks the volatile block as the request's
/// end; a call's own input is written as it came, even where serde_json
/// would write it otherwise.
#[test]
fn a_first_call_and_one_piece() {
    let request = request(vec![
        Item::new(
            ItemKind::System {
                text: "你是 Max。".into(),
            },
            5,
        ),
        Item::new(ItemKind::user("[1] 甲：早"), 5),
        Item::new(ItemKind::user("[2] 乙：@你 早"), 5),
    ]);
    let body = sent(&request, &Options::default(), &Pictures::default());
    let minutes = json!({ "type": "ephemeral" });
    assert_eq!(body["system"][0]["cache_control"], minutes);
    assert_eq!(
        body["messages"],
        json!([{ "role": "user", "content": [
            { "type": "text", "text": "[1] 甲：早", "cache_control": minutes },
            { "type": "text", "text": "[2] 乙：@你 早", "cache_control": minutes },
        ] }])
    );
    assert!(body.get("thinking").is_none());
    assert!(body.get("output_config").is_none());

    let call = call("c1", r#"{"b":1, "a":"é"}"#);
    let written = serde_json::to_string(&tool_use(&call)).unwrap();
    assert!(written.ends_with(r#""input":{"b":1, "a":"é"}}"#));
}

#[test]
fn pictures() {
    let image = Image {
        kind: MediaKind::Image,
        message: MessageId::new(7),
        ordinal: 0,
    };
    let shot = Sha256::of([1; 32]);
    let mut pictures = Pictures::default();
    let png = |bytes: &[u8]| Medium {
        mime: "image/png",
        bytes: bytes.to_vec(),
    };
    pictures.add_row(image, png(b"row"));
    pictures.add_file(shot.clone(), png(b"shot"));
    let output = ToolOutput {
        parts: vec![
            Part::Text {
                text: "截图：".into(),
            },
            Part::Media {
                media: MediaRef::Blob(shot),
            },
        ],
        error: false,
        tokens: 1,
    };
    let request = request(vec![
        Item::new(
            ItemKind::User {
                text: "[1 小明 #7]: [image#7.0]\n".into(),
                images: vec![image],
            },
            5,
        ),
        from(
            &claude(),
            ItemKind::ToolCall(call("c1", r#"{"code":"shot()"}"#)),
            None,
        ),
        Item::new(
            ItemKind::ToolResult {
                call: CallId::new("c1"),
                output,
            },
            1,
        ),
    ]);
    let body = sent(&request, &Options::default(), &pictures);
    let picture = |data: &str| json!({ "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": data } });
    assert_eq!(
        body["messages"][0]["content"],
        json!([
            { "type": "text", "text": "[1 小明 #7]: [image#7.0]\n" },
            { "type": "text", "text": "[image#7.0]" },
            picture("cm93"),
        ])
    );
    assert_eq!(
        body["messages"][2]["content"],
        json!([{
            "type": "tool_result",
            "tool_use_id": "c1",
            "content": [{ "type": "text", "text": "截图：" }, picture("c2hvdA==")],
            "cache_control": { "type": "ephemeral" },
        }])
    );
}

fn feed(parser: &mut Parser, events: &[Value]) -> Vec<String> {
    events
        .iter()
        .flat_map(|event| parser.event(&event.to_string()).unwrap())
        .collect()
}

#[test]
fn a_response() {
    let mut parser = Parser::new(claude());
    let delta = |index: u64, delta: Value| json!({ "type": "content_block_delta", "index": index, "delta": delta });
    let said = feed(
        &mut parser,
        &[
            json!({ "type": "message_start", "message": { "usage": {
                "input_tokens": 10, "cache_read_input_tokens": 900,
                "cache_creation_input_tokens": 90, "output_tokens": 1,
            } } }),
            json!({ "type": "content_block_start", "index": 0,
                    "content_block": { "type": "thinking", "thinking": "", "signature": "" } }),
            delta(0, json!({ "type": "thinking_delta", "thinking": "要算 2" })),
            delta(0, json!({ "type": "thinking_delta", "thinking": "^64" })),
            delta(0, json!({ "type": "signature_delta", "signature": "EqQB" })),
            json!({ "type": "content_block_stop", "index": 0 }),
            json!({ "type": "ping" }),
            json!({ "type": "content_block_start", "index": 1,
                    "content_block": { "type": "text", "text": "" } }),
            delta(1, json!({ "type": "text_delta", "text": "我算" })),
            delta(1, json!({ "type": "text_delta", "text": "一下" })),
            json!({ "type": "content_block_start", "index": 2,
                    "content_block": { "type": "tool_use", "id": "toolu_1", "name": "run_code", "input": {} } }),
            delta(2, json!({ "type": "input_json_delta", "partial_json": "" })),
            delta(
                2,
                json!({ "type": "input_json_delta", "partial_json": "{\"code\": " }),
            ),
            delta(
                2,
                json!({ "type": "input_json_delta", "partial_json": "\"2n**64n\"}" }),
            ),
            json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" },
                    "usage": { "output_tokens": 60,
                               "output_tokens_details": { "thinking_tokens": 20 } } }),
            json!({ "type": "message_stop" }),
        ],
    );
    assert_eq!(said, ["我算", "一下"]);
    assert!(parser.started() && parser.finished());
    let output = parser.finish().unwrap();
    assert_eq!(
        output.usage,
        Usage {
            input: 1000,
            cached: 900,
            output: 60,
            reasoning: 20,
        }
    );
    let kinds: Vec<&ItemKind> = output.items.iter().map(|item| &item.kind).collect();
    assert_eq!(
        kinds,
        [
            &ItemKind::Reasoning {
                text: Some("要算 2^64".into())
            },
            &ItemKind::Assistant {
                text: "我算一下".into()
            },
            &ItemKind::ToolCall(ToolCall {
                id: CallId::new("toolu_1"),
                name: "run_code".into(),
                arguments: r#"{"code": "2n**64n"}"#.into(),
            }),
        ]
    );
    assert_eq!(
        output.items[0].opaque,
        Some(json!({ "type": "thinking", "thinking": "要算 2^64", "signature": "EqQB" }))
    );
    assert!(
        output
            .items
            .iter()
            .skip(1)
            .all(|item| item.opaque.is_none())
    );
    let tokens: Vec<u32> = output.items.iter().map(|item| item.tokens).collect();
    assert_eq!(tokens[0], 20);
    assert_eq!(tokens.iter().sum::<u32>(), 60);
}

#[test]
fn ends_that_are_not_complete() {
    let start = json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" } });
    let mut parser = Parser::new(claude());
    feed(&mut parser, std::slice::from_ref(&start));
    assert!(matches!(parser.finish(), Err(Error::Truncated)));

    let mut parser = Parser::new(claude());
    feed(
        &mut parser,
        &[
            start,
            json!({ "type": "message_delta", "delta": { "stop_reason": "max_tokens" } }),
            json!({ "type": "message_stop" }),
        ],
    );
    let error = parser.finish().unwrap_err();
    assert_eq!(error.to_string(), "the response stopped early: max_tokens");

    let mut parser = Parser::new(claude());
    let overloaded = json!({ "type": "error",
        "error": { "type": "overloaded_error", "message": "Overloaded" } });
    let error = parser.event(&overloaded.to_string()).unwrap_err();
    assert!(error.is_retryable());
    let invalid = json!({ "type": "error",
        "error": { "type": "invalid_request_error", "message": "bad" } });
    assert!(
        !parser
            .event(&invalid.to_string())
            .unwrap_err()
            .is_retryable()
    );
    let orphan = json!({ "type": "content_block_delta", "index": 3,
        "delta": { "type": "text_delta", "text": "x" } });
    assert!(matches!(
        parser.event(&orphan.to_string()),
        Err(Error::Malformed(_))
    ));
}
