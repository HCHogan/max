//! Tests for request lowering: prompt-cache breakpoint placement and inline
//! media interleaving (wire protocol codecs are tested in `avouch`).

use std::collections::BTreeSet;
use std::sync::Arc;

use max_core::ids::{CallId, MessageId};
use max_core::item::{ModelTag, Protocol, ToolCall};
use max_core::message::{MediaKind, Sha256};
use max_core::tools::TOOLS;
use serde_json::{Value, json};

use super::*;

/// Serializes `request` to the JSON body sent to the provider.
fn sent(request: &Request, options: &Options, pictures: &Pictures) -> Value {
    let lowered = Lowered::new(request, options, pictures);
    let codec = codec(request.model.protocol);
    let body = codec.body(&lowered.request(request, options)).unwrap().body;
    serde_json::from_slice(&body).unwrap()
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
        // Three tail segments followed by the volatile block.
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
        // Cross-model items: foreign opaque reasoning is dropped, tool calls
        // are reconstructed, and invalid JSON arguments fall back to `{}`.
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
    assert_eq!(body["max_tokens"], avouch::messages::MAX_TOKENS);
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

/// Verifies that the first call of a turn places the short-TTL breakpoint on
/// the volatile block at the end of the request.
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
    let png = |bytes: &[u8]| Media {
        mime: "image/png".into(),
        data: bytes.into(),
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
