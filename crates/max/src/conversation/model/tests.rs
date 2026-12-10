use std::sync::Arc;

use max_core::message::DraftNode;
use tokio::sync::mpsc;

use super::*;
use crate::llm::testing::{Answer, Script, models};

fn request(chosen: &Chosen) -> Request {
    Request {
        model: chosen.tag.clone(),
        items: Vec::new(),
        tools: &[],
        max_output: None,
        roster: Default::default(),
    }
}

/// Runs a model call to completion and returns emitted `Said` texts along with
/// the final `ModelDone` outcome.
async fn run(script: &Arc<Script>) -> (Vec<String>, Result<(), String>) {
    let chosen = models(script).turn(None, None).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    call(
        chosen.clone(),
        None,
        Arc::default(),
        request(&chosen),
        TaskId::new(1),
        tx,
    )
    .await;
    let mut said = Vec::new();
    while let Ok(event) = rx.try_recv() {
        match event {
            Did::Said { task, segment } => {
                assert_eq!(task, TaskId::new(1));
                let [DraftNode::Text { text }] = &segment.draft.nodes[..] else {
                    panic!("{segment:?}");
                };
                said.push(text.clone());
            }
            Did::ModelDone { task, out, .. } => {
                assert_eq!(task, TaskId::new(1));
                assert!(rx.try_recv().is_err(), "an event after ModelDone");
                let out = out.map(|_| ()).map_err(|error| error.to_string());
                return (said, out);
            }
            other @ Did::ToolDone { .. } => panic!("{other:?}"),
        }
    }
    panic!("no ModelDone");
}

fn unavailable() -> max_llm::Error {
    max_llm::Error::Status {
        status: 503,
        body: "busy".into(),
    }
}

#[tokio::test(start_paused = true)]
async fn retried_while_nothing_is_said() {
    let script = Arc::new(Script::default());
    script.push(Answer::Fails(unavailable()));
    script.push(Answer::Breaks(Vec::new()));
    script.push(Answer::says("好了"));
    let (said, out) = run(&script).await;
    assert_eq!((said, out), (vec!["好了".to_owned()], Ok(())));
    assert_eq!(script.calls(), 3);

    let script = Arc::new(Script::default());
    for _ in 0..3 {
        script.push(Answer::Fails(unavailable()));
    }
    let (said, out) = run(&script).await;
    assert!(said.is_empty());
    assert!(out.unwrap_err().contains("503"));
    assert_eq!(script.calls(), 3, "the first try and two retries");
}

/// An empty reply (no text, no tool call) is not a silence: it is retried
/// like a failed call, and fails the call once the retries are spent.
#[tokio::test(start_paused = true)]
async fn an_empty_reply_is_retried_then_fails() {
    let script = Arc::new(Script::default());
    script.push(Answer::Says(Vec::new()));
    script.push(Answer::says("  \n"));
    script.push(Answer::says("好了"));
    let (said, out) = run(&script).await;
    assert_eq!((said, out), (vec!["好了".to_owned()], Ok(())));

    let script = Arc::new(Script::default());
    for _ in 0..3 {
        script.push(Answer::Says(Vec::new()));
    }
    let (said, out) = run(&script).await;
    assert!(said.is_empty());
    assert_eq!(out, Err("the model's reply was empty".to_owned()));
    assert_eq!(script.calls(), 3, "the first try and two retries");
}

#[tokio::test(start_paused = true)]
async fn not_retried_once_something_is_said() {
    let script = Arc::new(Script::default());
    script.push(Answer::Breaks(vec!["第一段\n\n".into(), "第二".into()]));
    script.push(Answer::says("不该有这次"));
    let (said, out) = run(&script).await;
    assert_eq!(said, ["第一段"]);
    assert!(out.is_err());
    assert_eq!(script.calls(), 1);

    let script = Arc::new(Script::default());
    script.push(Answer::Fails(max_llm::Error::Status {
        status: 400,
        body: "bad request".into(),
    }));
    let (_, out) = run(&script).await;
    assert!(out.is_err());
    assert_eq!(script.calls(), 1, "a 400 isn't retried");
}
