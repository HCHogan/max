//! Replays SSE fixtures recorded with `avouch`'s `examples/record.rs` (the
//! model asked for `2^64`, calling `run_code`, then answering) through
//! [`Call::replay`]. The wire protocols are tested in `avouch`; these check
//! what Max adds: the text [`Call::next`] streams, each item's source and
//! share of the output tokens, and that a model's items lowered back from
//! `max-core` are the items `avouch` read, opaque fields included.

use max_core::item::{ItemKind, Protocol};

use super::*;
use crate::lower::lower;

#[tokio::test]
async fn recorded_responses() {
    let cases = [
        (Protocol::Responses, "gpt-5.6-luna", "responses-luna-1"),
        (Protocol::Messages, "claude-haiku-5-5", "messages-haiku-1"),
        (Protocol::Chat, "deepseek-v4-pro", "chat-deepseek-2"),
    ];
    for (protocol, model, name) in cases {
        let model = ModelTag {
            protocol,
            model: model.into(),
        };
        let path = format!("{}/recorded/{name}.sse", env!("CARGO_MANIFEST_DIR"));
        let recorded = std::fs::read(&path).unwrap();

        let mut read = avouch::http::Call::replay(codec(protocol), &model.model, recorded.clone());
        while read.next().await.unwrap().is_some() {}
        let read = read.finish().unwrap().items;

        let mut call = Call::replay(model.clone(), recorded);
        let mut said = String::new();
        while let Some(text) = call.next().await.unwrap() {
            said.push_str(&text);
        }
        let output = call.finish().unwrap();

        let answer: String = output
            .items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, answer, "{name}");
        assert!(
            output
                .items
                .iter()
                .all(|item| item.source.as_ref() == Some(&model)),
            "{name}"
        );
        let reasons = output
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Reasoning { .. }));
        assert!(reasons, "{name}");
        let tokens: u32 = output.items.iter().map(|item| item.tokens).sum();
        assert_eq!(tokens, output.usage.output, "{name}");

        let lowered: Vec<_> = output
            .items
            .iter()
            .map(|item| lower(item, &Pictures::default(), None))
            .collect();
        assert_eq!(lowered, read, "{name}");
        assert!(read.iter().any(|item| item.opaque.is_some()), "{name}");
    }
}
