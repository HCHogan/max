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

fn from(model: &ModelTag, kind: ItemKind) -> Item {
    Item {
        kind,
        source: Some(model.clone()),
        opaque: None,
        tokens: 0,
    }
}

fn call(id: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: CallId::new(id),
        name: "shell".into(),
        arguments: arguments.into(),
    }
}

fn result(id: &str) -> Item {
    Item::new(
        ItemKind::ToolResult {
            call: CallId::new(id),
            output: ToolOutput::text("1", false, 1),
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

/// Verifies the stable breakpoints (system prompt, last two tail segments)
/// take the configured TTL and the end of the request a short one.
#[test]
fn a_request() {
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
            ItemKind::ToolCall(call("c1", r#"{"command": "echo $((2**62))"}"#)),
        ),
        result("c1"),
    ]);
    let options = Options {
        cache_ttl: Ttl::Hour,
        ..Options::default()
    };
    let body = sent(&request, &options, &Pictures::default());
    let hour = json!({ "type": "ephemeral", "ttl": "1h" });
    assert_eq!(body["system"][0]["cache_control"], hour);
    let marks: Vec<&Value> = body["messages"][0]["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|piece| &piece["cache_control"])
        .collect();
    assert_eq!(marks, [&Value::Null, &hour, &hour, &Value::Null]);
    assert_eq!(
        body["messages"][2]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
}

/// A model called by another name, as through `/llm`, is sent back what it
/// alone reads of its own items: a Gemini tool call's signature, without
/// which the provider refuses the call's result.
#[test]
fn a_named_model_gets_its_own_items_back() {
    let gemini = ModelTag {
        protocol: Protocol::Chat,
        model: "gemini-flash".into(),
    };
    let signed = json!({ "extra_content": { "google": { "thought_signature": "sig" } } });
    let mut called = from(&gemini, ItemKind::ToolCall(call("c1", "{}")));
    called.opaque = Some(signed);
    let mut request = request(vec![
        Item::new(ItemKind::user("[1] 小明：@你 算一下"), 5),
        called,
        result("c1"),
    ]);
    request.model = gemini;
    let sent = |options: &Options| {
        let body = sent(&request, options, &Pictures::default());
        body["messages"][1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"].clone()
    };
    assert_eq!(sent(&Options::default()), "sig");
    let named = Options {
        named: Some("agy/gemini-flash".into()),
        ..Options::default()
    };
    assert_eq!(sent(&named), "sig");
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
            ItemKind::ToolCall(call("c1", r#"{"command":"maxx show shot.png"}"#)),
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
