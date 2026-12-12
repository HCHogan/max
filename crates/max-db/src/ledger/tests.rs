use max_core::message::{Emote, Order, Role};
use sqlx::SqlitePool;

use super::*;
use crate::platform::{self, ConversationKind};
use crate::testing::{at, commit, group, said, sender};

fn text(text: &str) -> Vec<Node> {
    vec![Node::Text { text: text.into() }]
}

/// The rows of `conversation` after `from`, up to `upto`, as one who follows
/// the ledger reads them.
async fn rows(
    conn: &mut Conn,
    conversation: ConversationId,
    from: Option<MessageId>,
    upto: MessageId,
) -> sqlx::Result<Vec<Row>> {
    let read = after(conn, conversation, from.map_or(0, MessageId::get), i64::MAX).await?;
    Ok(read
        .into_iter()
        .filter(|row| row.message.id <= upto)
        .collect())
}

#[sqlx::test]
async fn every_kind_of_row_reads_back_as_written(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let xiaoming = sender(group.xiaoming, "小明", Some(Role::Admin));
    let first = commit(&mut conn, &group, &xiaoming, &said("在吗"), 0).await?;
    let contents = [
        Content::Message {
            reply_to: Some(first),
            nodes: text("看这个"),
        },
        Content::Edit {
            target: first,
            nodes: text("在吗？"),
        },
        Content::Message {
            reply_to: None,
            nodes: vec![Node::Emote(Emote {
                id: "76".into(),
                name: Some("赞".into()),
                animated: false,
            })],
        },
        Content::Unsend { target: first },
    ];
    let mut last = first;
    for (minute, content) in (1..).zip(&contents) {
        last = commit(&mut conn, &group, &xiaoming, content, minute).await?;
    }
    let conversation = group.endpoint.conversation;
    let rows = rows(&mut conn, conversation, Some(first), last).await?;
    let read: Vec<&Content> = rows.iter().map(|row| &row.message.content).collect();
    assert_eq!(read, contents.iter().collect::<Vec<_>>());
    // What a command orders reads back by its own id, and is in no stretch
    // of rows: it repeats its command.
    for (minute, order) in (5..).zip([Order::Kill, Order::Stop, Order::Start]) {
        let target = first;
        let ordered = Content::Order { target, order };
        let id = commit(&mut conn, &group, &xiaoming, &ordered, minute).await?;
        let read = row(&mut conn, conversation, id).await?;
        assert_eq!(read.map(|row| row.message.content), Some(ordered));
        let listed = stretch(&mut conn, conversation, (None, None), None, true, 1).await?;
        assert_eq!(listed, [last]);
    }
    let row = &rows[0];
    assert_eq!(row.message.sender, xiaoming);
    // Raw platform payloads are omitted on read for non-Max rows.
    assert_eq!(row.message.raw, serde_json::Value::Null);
    assert_eq!(
        (row.message.at, row.command, row.delivery),
        (at(1), false, None)
    );
    assert!(head(&mut conn, conversation).await? > Some(last));
    let endpoint = group.endpoint.id;
    assert_eq!(
        by_native_id(&mut conn, endpoint, "n1").await?,
        Some(rows[0].message.id)
    );
    assert_eq!(by_native_id(&mut conn, endpoint, "n99").await?, None);
    Ok(())
}

#[sqlx::test]
async fn raw_reads_back_on_rows_of_max_s(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let conversation = group.endpoint.conversation;
    let xiaoming = sender(group.xiaoming, "小明", None);
    let max = sender(group.max, "Max", None);
    let theirs = commit(&mut conn, &group, &xiaoming, &said("怎么办？"), 0).await?;
    let asked = commit(&mut conn, &group, &max, &said("旧备份呢？"), 1).await?;
    let program = commit(&mut conn, &group, &max, &said("盘满了"), 2).await?;
    let options = serde_json::json!(["保留", "归档"]);
    let max_s = serde_json::json!({ ASK: options });
    let program_s =
        serde_json::json!({ SAID_BY: "program", TITLE: "备份", QUIET: true, ASK: options });
    // Third-party rows carry raw platform payloads, which read back as `null`.
    let payload = serde_json::json!({ ASK: options, TITLE: "备份" });
    for (id, raw) in [(theirs, &payload), (asked, &max_s), (program, &program_s)] {
        sqlx::query("update messages set raw = $2 where id = $1")
            .bind(id.get())
            .bind(raw)
            .execute(&mut *conn)
            .await?;
    }
    let rows = rows(&mut conn, conversation, None, program).await?;
    let raws: Vec<_> = rows.iter().map(|row| &row.message.raw).collect();
    assert_eq!(raws, [&serde_json::Value::Null, &max_s, &program_s]);
    Ok(())
}

#[sqlx::test]
async fn a_nul_reads_back_as_a_replacement_character(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let xiaoming = sender(group.xiaoming, "小\0明", None);
    let id = commit(&mut conn, &group, &xiaoming, &said("a\0b"), 1).await?;
    let rows = rows(&mut conn, group.endpoint.conversation, None, id).await?;
    let message = &rows[0].message;
    assert_eq!(message.content, said("a\u{FFFD}b"));
    assert_eq!(message.sender.name, "小\u{FFFD}明");
    Ok(())
}

#[sqlx::test]
async fn a_row_belongs_to_its_conversation(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let other = platform::endpoint(
        &mut conn,
        Platform::Qq,
        "group:30002",
        group.max.identity,
        ConversationKind::Group,
        None,
    )
    .await?;
    let xiaoming = sender(group.xiaoming, "小明", None);
    let id = commit(&mut conn, &group, &xiaoming, &said("hi"), 0).await?;
    assert!(
        row(&mut conn, group.endpoint.conversation, id)
            .await?
            .is_some()
    );
    assert_eq!(row(&mut conn, other.conversation, id).await?, None);
    assert_eq!(head(&mut conn, other.conversation).await?, None);
    Ok(())
}

#[sqlx::test]
async fn deliveries_and_platform_ids(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let max = sender(group.max, "Max", None);
    let sent = commit(&mut conn, &group, &max, &said("一"), 0).await?;
    let failed = commit(&mut conn, &group, &max, &said("二"), 1).await?;
    commit(&mut conn, &group, &max, &said("三"), 2).await?;
    let xiaoming = sender(group.xiaoming, "小明", None);
    let inbound = commit(&mut conn, &group, &xiaoming, &said("四"), 3).await?;
    let endpoint = group.endpoint.id;
    let delivered = Sent::Delivered {
        native_id: "m1",
        quote_id: Some("REFIDX_1"),
    };
    record_delivery(&mut conn, sent, endpoint, &delivered, at(0)).await?;
    let refused = Sent::Failed { error: "风控" };
    record_delivery(&mut conn, failed, endpoint, &refused, at(1)).await?;
    // Only the third row lacks a delivery record; marking it unknown is idempotent.
    assert_eq!(mark_unknown(&mut conn, Platform::Qq, at(9)).await?, 1);
    assert_eq!(mark_unknown(&mut conn, Platform::Qq, at(9)).await?, 0);
    let rows = rows(&mut conn, group.endpoint.conversation, None, inbound).await?;
    let deliveries: Vec<_> = rows.iter().map(|row| row.delivery).collect();
    assert_eq!(
        deliveries,
        [
            Some(Delivery::Sent),
            Some(Delivery::Failed),
            Some(Delivery::Unknown),
            None
        ]
    );
    assert_eq!(by_native_id(&mut conn, endpoint, "m1").await?, Some(sent));
    assert_eq!(
        by_native_id(&mut conn, endpoint, "n3").await?,
        Some(inbound)
    );
    assert_eq!(by_native_id(&mut conn, endpoint, "n2").await?, None);
    assert_eq!(
        by_quote_id(&mut conn, endpoint, "REFIDX_1").await?,
        Some(sent)
    );
    assert_eq!(
        quote_id(&mut conn, sent).await?.as_deref(),
        Some("REFIDX_1")
    );
    assert_eq!(quote_id(&mut conn, failed).await?, None);
    Ok(())
}

/// The rows imported from the bots before this one had nodes nothing
/// writes now: the migration makes each the text it was read as, in its
/// place among the row's other nodes, and the rows read back.
#[sqlx::test]
async fn imported_nodes_read_back_as_text(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let group = group(&mut conn, "group:30001").await?;
    let xiaoming = sender(group.xiaoming, "小明", None);
    let id = commit(&mut conn, &group, &xiaoming, &said("看"), 0).await?;
    let imported = serde_json::json!([
        { "type": "text", "text": "看" },
        { "type": "forward", "count": 3, "native_id": "7000000000000000001" },
        { "type": "forward", "count": null, "native_id": "7000000000000000002" },
        { "type": "emote", "id": "76", "name": "赞", "platform": "qq_legacy" },
        { "type": "unsupported", "source": "qq:record", "description": "record" },
    ]);
    sqlx::query("update messages set nodes = ? where id = ?")
        .bind(imported.to_string())
        .bind(id.get())
        .execute(&mut *conn)
        .await?;
    let migration = crate::MIGRATOR.iter().find(|one| one.version == 5).unwrap();
    sqlx::raw_sql(migration.sql.clone())
        .execute(&mut *conn)
        .await?;
    let conversation = group.endpoint.conversation;
    let row = row(&mut conn, conversation, id).await?.unwrap();
    let text = |text: &str| Node::Text { text: text.into() };
    let nodes = vec![
        text("看"),
        text("[forward: 3 条]"),
        text("[forward]"),
        Node::Emote(Emote {
            id: "76".into(),
            name: Some("赞".into()),
            animated: false,
        }),
        text("[record]"),
    ];
    let content = Content::Message {
        reply_to: None,
        nodes,
    };
    assert_eq!(row.message.content, content);
    Ok(())
}
