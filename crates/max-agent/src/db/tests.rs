use std::sync::Arc;

use max_core::ids::CallId;
use max_core::item::{Item, ItemKind, ModelTag, Part, Protocol, ToolCall, ToolOutput};
use max_core::run::{Context, RunSpec};

use super::*;

fn at(secs: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(secs, 0).unwrap()
}

fn call(id: &str, name: &str, arguments: &str) -> Arc<Item> {
    Arc::new(Item::new(
        ItemKind::ToolCall(ToolCall {
            id: CallId::new(id),
            name: name.into(),
            arguments: arguments.into(),
        }),
        10,
    ))
}

fn result(id: &str, texts: &[&str]) -> Arc<Item> {
    let parts = texts
        .iter()
        .map(|text| Part::Text {
            text: (*text).into(),
        })
        .collect();
    Arc::new(Item::new(
        ItemKind::ToolResult {
            call: CallId::new(id),
            output: ToolOutput {
                parts,
                error: false,
                tokens: 10,
            },
        },
        10,
    ))
}

fn record(transcript: Vec<Arc<Item>>) -> Record {
    Record {
        spec: RunSpec {
            model: ModelTag {
                protocol: Protocol::Chat,
                model: "qwen".into(),
            },
            window: 128_000,
            max_output: None,
        },
        base: Context {
            items: Vec::new(),
            roster: Default::default(),
        },
        transcript,
    }
}

/// A turn's tool calls read back as the text `history` searches, whatever
/// the model wrote for arguments and whether a call has a result; a wake's
/// place is after the row it came after and never before an earlier
/// wake's, and a search finds it by its text; a turn without an end is one
/// that was left; and a tool beside
/// the agent reads what the agent wrote.
#[tokio::test]
async fn a_turn_and_its_wakes_read_back_as_kept() -> Result<()> {
    let work = std::env::temp_dir().join(format!("max-agent-db-{}", std::process::id()));
    let _ = tokio::fs::remove_dir_all(&work).await;
    assert!(Db::read(&work).await?.is_none());
    let db = Db::open(&work).await?;

    let waking = |after, turn| Waking {
        at: at(1),
        source: "ci.service",
        text: "CI 挂了",
        rows: &[],
        after,
        turn,
    };
    let first = db.wake(waking(7, 1)).await?;
    let later = db.wake(waking(5, 0)).await?;
    assert_eq!((first.place(), later.place()), ((7, 1), (7, 2)));
    assert_eq!(db.last_wake().await?, 2);
    // The wakes of a tail that ends before the row 8, after the first.
    assert_eq!(db.wakes(1, None, 8).await?, std::slice::from_ref(&later));
    assert_eq!(db.wakes(0, None, 7).await?, []);
    // A search finds a wake by its text, folded, within the rows asked
    // for, and takes a term's `%` as itself.
    let terms = |terms: &[&str]| {
        terms
            .iter()
            .map(|term| (*term).to_owned())
            .collect::<Vec<_>>()
    };
    let asked = terms(&["ci", "没有"]);
    let found = db.woken(&asked, (Some(7), Some(8)), 1).await?;
    assert_eq!(found, [(later, vec![0])]);
    assert_eq!(db.woken(&terms(&["挂了"]), (Some(8), None), 9).await?, []);
    assert_eq!(db.woken(&terms(&["%"]), (None, None), 9).await?, []);

    let wakes = [Wake {
        ids: Vec::new(),
        reason: max_core::run::Reason::Program,
    }];
    let began = |turn, from: Place, woken| Began {
        turn,
        at: at(10 * turn),
        trigger: &wakes,
        from,
        woken,
    };
    assert_eq!((db.cursor().await?, db.next_turn().await?), (None, 1));
    db.read_to(7).await?;
    db.read_to(9).await?;
    db.began(began(1, (7, 0), Some(first.place()))).await?;
    db.began(began(2, (9, 2), None)).await?;
    assert_eq!((db.cursor().await?, db.next_turn().await?), (Some(9), 3));
    // Neither has an end yet, and something was said in the first.
    db.spoke(1).await?;
    let left = |turn, said| Left {
        turn,
        trigger: wakes.to_vec(),
        said,
    };
    assert_eq!(db.left().await?, [left(1, true), left(2, false)]);
    let ran = record(vec![
        call(
            "a",
            "shell",
            r#"{"command": "expr 1 + 1\n", "timeout_ms": 5000}"#,
        ),
        result("a", &["exit status 0", "2"]),
        call("b", "shell", "{not json"),
    ]);
    db.finished(1, &Outcome::Answered, Some(&ran), at(11))
        .await?;
    assert_eq!(db.left().await?, [left(2, false)]);
    db.finished(2, &Outcome::Lost, None, at(21)).await?;
    assert_eq!(db.left().await?, []);

    // Where the bases of the turns before the third ended.
    let ends = db.ends(3, 0).await?;
    let end = |from, woken| TailEnd { from, woken };
    assert_eq!(ends, [end((7, 0), Some((7, 1))), end((9, 2), None)]);
    assert_eq!(db.ends(3, 8).await?, [end((9, 2), None)]);

    let first = Call {
        turn: 1,
        n: 1,
        name: "shell".into(),
        arguments: "command: expr 1 + 1\n\ntimeout_ms: 5000".into(),
        output: "exit status 0\n2".into(),
        started: at(10),
    };
    let second = Call {
        turn: 1,
        n: 2,
        name: "shell".into(),
        arguments: "{not json".into(),
        output: String::new(),
        started: at(10),
    };
    let reader = Db::read(&work).await?.expect("the agent made it");
    assert_eq!(reader.call(1, 1).await?, Some(first.clone()));
    assert_eq!(reader.call(1, 3).await?, None);
    assert_eq!(reader.call(2, 1).await?, None);
    let terms = ["not json".to_owned(), "exit status".to_owned()];
    let asked = |terms, from, limit| Calls {
        terms,
        from,
        until: None,
        limit,
    };
    let found = reader.calls(asked(&terms, None, 10)).await?;
    assert_eq!(found, [(second.clone(), vec![0]), (first.clone(), vec![1])]);
    let latest = reader.calls(asked(&[], None, 10)).await?;
    assert_eq!(latest, [(second.clone(), vec![]), (first, vec![])]);
    let latest = reader.calls(asked(&[], None, 1)).await?;
    assert_eq!(latest, [(second, vec![])]);
    // Of the turns whose bases ended at the row 8 or after: none has calls.
    assert_eq!(reader.calls(asked(&[], Some(8), 10)).await?, []);

    let _ = tokio::fs::remove_dir_all(&work).await;
    Ok(())
}
