use max_core::item::{Item, ItemKind, ModelTag, Protocol};
use max_core::run::{Context, Run, RunSpec};
use sqlx::{SqliteConnection, SqlitePool};
use std::sync::Arc;

use super::*;
use crate::platform::Endpoint;
use crate::testing::{self, at};

/// Creates a group with one seed message to serve as a turn's `from_id`.
async fn group(
    conn: &mut SqliteConnection,
    native_id: &str,
) -> sqlx::Result<(Endpoint, MessageId)> {
    let group = testing::group(conn, native_id).await?;
    let max = testing::sender(group.max, "Max", None);
    let message = testing::commit(conn, &group, &max, &testing::said("早"), 0).await?;
    Ok((group.endpoint, message))
}

/// Constructs a minimal [`Run`] that has dispatched one model call.
fn run() -> Run {
    let spec = RunSpec {
        model: ModelTag {
            protocol: Protocol::Chat,
            model: "qwen".into(),
        },
        window: 128_000,
        max_output: None,
    };
    let base = Context {
        items: [Item::new(
            ItemKind::System {
                text: "人设".into(),
            },
            10,
        )]
        .map(Arc::new)
        .into(),
        roster: Default::default(),
    };
    let mut run = Run::new(spec, base, Vec::new());
    run.next_step();
    run
}

#[sqlx::test]
async fn a_turn_without_an_outcome_is_unfinished(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let (group, from) = group(&mut conn, "group:30001").await?;
    let conversation = group.conversation;
    let running = start(&mut conn, conversation, &[], from, at(1)).await?.turn;
    let finished = start(&mut conn, conversation, &[], from, at(2)).await?.turn;
    finish(
        &mut conn,
        finished,
        &run().record(),
        &Outcome::Silent,
        at(3),
    )
    .await?;
    assert_eq!(unfinished(&mut conn, None).await?, [running]);
    assert_eq!(outcome(&mut conn, finished).await?, Some(Outcome::Silent));
    assert_eq!(outcome(&mut conn, running).await?, None);
    Ok(())
}

#[sqlx::test]
async fn outcomes_read_back_as_written(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let (group, from) = group(&mut conn, "group:30001").await?;
    let failed = |reason| Outcome::Failed { reason };
    let outcomes = [
        Outcome::Answered,
        Outcome::Silent,
        Outcome::Interrupted,
        failed(FailReason::Model {
            error: "429".into(),
        }),
        failed(FailReason::ContextExhausted),
        Outcome::Lost,
    ];
    for (minute, written) in (1..).zip(&outcomes) {
        let turn = start(&mut conn, group.conversation, &[], from, at(minute))
            .await?
            .turn;
        close(&mut conn, turn, written, at(minute)).await?;
        assert_eq!(outcome(&mut conn, turn).await?.as_ref(), Some(written));
    }
    Ok(())
}

#[sqlx::test]
async fn a_turn_ends_once(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let (group, from) = group(&mut conn, "group:30001").await?;
    let turn = start(&mut conn, group.conversation, &[], from, at(1))
        .await?
        .turn;
    close(&mut conn, turn, &Outcome::Lost, at(2)).await?;
    let again = finish(&mut conn, turn, &run().record(), &Outcome::Silent, at(3)).await;
    assert!(again.is_err());
    let runs = sqlx::query_scalar!(
        r#"select count(run) as "n!" from turn_outcomes where turn_id = $1"#,
        turn.get()
    )
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(runs, 0, "the lost turn keeps no run");
    Ok(())
}
