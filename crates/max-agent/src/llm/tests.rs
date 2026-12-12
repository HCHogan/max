//! Streams recorded with avouch's `examples/record.rs` (the model asked for
//! `2^64`, calling a tool, then answering), replayed: the protocols are
//! avouch's to test; these check what the agent adds, the text it streams
//! and each item's share of the output tokens. And where the prompt cache
//! is told to keep the prefix.

use avouch::{Part, ToolCall};

use super::*;

#[tokio::test]
async fn recorded_streams() {
    let cases = [
        (Protocol::Responses, "gpt-5.6-luna", "responses-luna-1"),
        (Protocol::Messages, "claude-haiku-5-5", "messages-haiku-1"),
        (Protocol::Chat, "deepseek-v4-pro", "chat-deepseek-2"),
    ];
    for (protocol, model, name) in cases {
        let path = format!("{}/recorded/{name}.sse", env!("CARGO_MANIFEST_DIR"));
        let recorded = std::fs::read(&path).unwrap();
        let mut call = Call::replay(protocol, model, recorded);
        let mut said = String::new();
        while let Some(text) = call.next().await.unwrap() {
            said.push_str(&text);
        }
        let output = call.finish().unwrap();
        let answer: String = output
            .items
            .iter()
            .filter_map(|item| match &item.item.kind {
                ItemKind::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, answer, "{name}");
        assert!(
            output.items.iter().all(|item| item
                .item
                .source
                .as_ref()
                .map(|source| source.model.as_str())
                == Some(model)),
            "{name}"
        );
        let reasons = output
            .items
            .iter()
            .any(|item| matches!(item.item.kind, ItemKind::Reasoning { .. }));
        assert!(reasons, "{name}");
        let tokens: u32 = output.items.iter().map(|item| item.tokens).sum();
        assert_eq!(tokens, output.usage.output, "{name}");
        assert!(
            output.items.iter().any(|item| item.item.opaque.is_some()),
            "{name}"
        );
    }
}

fn user(text: &str) -> avouch::Item {
    avouch::Item::user(text)
}

#[test]
fn breakpoints_keep_the_prefix() {
    let options = Options {
        cache_ttl: Ttl::Hour,
        ..Options::default()
    };
    let call = avouch::Item::new(ItemKind::ToolCall(ToolCall {
        id: "c1".into(),
        name: "shell".into(),
        arguments: "{}".into(),
    }));
    let result = avouch::Item::new(ItemKind::ToolResult {
        call: "c1".into(),
        parts: vec![Part::text("1")],
        error: false,
    });
    // The system prompt, three blocks of the tail, the volatile block, and
    // a call with its result.
    let items = [
        avouch::Item::system("你是 Max。"),
        user("一"),
        user("二"),
        user("三"),
        user("[现在] …"),
        call,
        result,
    ];
    let at = |marks: Vec<Breakpoint>| -> Vec<(usize, Ttl)> {
        marks.iter().map(|mark| (mark.after, mark.ttl)).collect()
    };
    assert_eq!(
        at(breakpoints(Protocol::Messages, &items, &options)),
        [
            (0, Ttl::Hour),
            (2, Ttl::Hour),
            (3, Ttl::Hour),
            (6, Ttl::Short)
        ]
    );
    assert_eq!(
        at(breakpoints(Protocol::Messages, &items[..5], &options)),
        [
            (0, Ttl::Hour),
            (2, Ttl::Hour),
            (3, Ttl::Hour),
            (4, Ttl::Short)
        ]
    );
    assert_eq!(at(breakpoints(Protocol::Chat, &items, &options)), []);
    let marked = Options {
        cache_breakpoints: true,
        ..options
    };
    assert_eq!(
        at(breakpoints(Protocol::Chat, &items, &marked)),
        [(1, Ttl::Short), (2, Ttl::Short), (3, Ttl::Short)]
    );
    assert_eq!(at(breakpoints(Protocol::Responses, &items, &marked)), []);
}
