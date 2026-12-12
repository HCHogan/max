//! The ledger's rows read back as written, and the writes that must happen
//! once.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use max_wire::{Attachment, Kind, MediaKind, Platform, Role, Sender};
use serde_json::json;
use sqlx::SqlitePool;

use crate::events::{self, NewEvent};
use crate::media::{self, File};
use crate::sandboxes::{self, Source};
use crate::{Db, links};

async fn sandbox_with_source(db: &Db, native: &str) -> (i64, String) {
    let mut conn = db.write().await.unwrap();
    let sandbox = sandboxes::create(&mut conn).await.unwrap();
    let id = format!("qq-g-{native}");
    let source = Source {
        id: id.clone(),
        sandbox,
        platform: Platform::Qq,
        direct: false,
        native_id: native.to_owned(),
        scope: json!({ "group_openid": native }),
        title: Some("测试群".to_owned()),
    };
    sandboxes::bind(&mut conn, &source).await.unwrap();
    (sandbox, id)
}

fn sender(principal: i64) -> Sender {
    Sender {
        principal,
        name: "小明".to_owned(),
        role: Some(Role::Admin),
        is_owner: false,
    }
}

fn time() -> DateTime<Utc> {
    DateTime::from_timestamp_micros(1_765_600_000_123_456).unwrap()
}

#[sqlx::test(migrations = false)]
async fn an_event_reads_back_as_written(pool: SqlitePool) {
    let db = Db::from_pool(&pool).await;
    let (sandbox, source) = sandbox_with_source(&db, "G1").await;
    let mut conn = db.write().await.unwrap();
    let principal = sandboxes::principal_of(&mut conn, Platform::Qq, "U1", "小明")
        .await
        .unwrap();
    media::store(
        &mut conn,
        &File {
            sha256: "ab".repeat(32),
            size: 3,
            mime: Some("image/png".to_owned()),
        },
    )
    .await
    .unwrap();
    let sender = sender(principal);
    let mentions = BTreeMap::from([(principal, "小明".to_owned())]);
    let attachments = [
        Attachment {
            sha256: Some("ab".repeat(32)),
            kind: MediaKind::Image,
            name: Some("a.png".to_owned()),
            mime: Some("image/png".to_owned()),
            size: Some(3),
            error: None,
        },
        Attachment {
            sha256: None,
            kind: MediaKind::Video,
            name: None,
            mime: None,
            size: None,
            error: Some(max_wire::Unfetched::Timeout),
        },
    ];
    let raw = json!({ "id": "M1", "content": "hi\u{0}" });
    let new = NewEvent {
        sandbox,
        source: &source,
        at: time(),
        kind: Kind::Message,
        sender: &sender,
        addressed: true,
        target: None,
        text: "hi <@1>",
        mentions: &mentions,
        attachments: &attachments,
        native_id: Some("M1"),
        quote_id: None,
        raw: &raw,
    };
    let recorded = events::record(&mut conn, &new).await.unwrap();
    assert!(recorded.new);

    let read = events::get(&mut conn, sandbox, recorded.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.id, recorded.id);
    assert_eq!(read.source, source);
    assert_eq!(read.at, time());
    assert_eq!(read.kind, Kind::Message);
    assert_eq!(read.sender, sender);
    assert!(read.addressed);
    assert_eq!(read.text, "hi <@1>");
    assert_eq!(read.mentions, mentions);
    assert_eq!(read.attachments, attachments);
    assert_eq!(read.native_id.as_deref(), Some("M1"));
    // JSON escapes a NUL, so the payload keeps it.
    assert_eq!(read.raw, raw);
    // The file is the sandbox's now.
    let found = media::find(&mut conn, sandbox, &"ab".repeat(6))
        .await
        .unwrap();
    assert_eq!(found.map(|file| file.size), Some(3));
}

#[sqlx::test(migrations = false)]
async fn a_platform_id_is_recorded_once(pool: SqlitePool) {
    let db = Db::from_pool(&pool).await;
    let (sandbox, source) = sandbox_with_source(&db, "G1").await;
    let mut conn = db.write().await.unwrap();
    let sender = sender(1);
    sandboxes::principal_of(&mut conn, Platform::Qq, "U1", "小明")
        .await
        .unwrap();
    let raw = json!(null);
    let none = BTreeMap::new();
    let new = |native_id| NewEvent {
        sandbox,
        source: &source,
        at: time(),
        kind: Kind::Message,
        sender: &sender,
        addressed: false,
        target: None,
        text: "echo",
        mentions: &none,
        attachments: &[],
        native_id,
        quote_id: None,
        raw: &raw,
    };
    let first = events::record(&mut conn, &new(Some("N1"))).await.unwrap();
    let again = events::record(&mut conn, &new(Some("N1"))).await.unwrap();
    assert!(first.new && !again.new);
    assert_eq!(first.id, again.id);
    // Events without a platform id are each their own.
    let a = events::record(&mut conn, &new(None)).await.unwrap();
    let b = events::record(&mut conn, &new(None)).await.unwrap();
    assert_ne!(a.id, b.id);
    let all = events::after(&mut conn, sandbox, 0, 10).await.unwrap();
    assert_eq!(all.len(), 3);
    assert_eq!(events::head(&mut conn, sandbox).await.unwrap(), b.id);
    let page = events::page(&mut conn, sandbox, 0, b.id, 1, None)
        .await
        .unwrap();
    assert_eq!(page.iter().map(|e| e.id).collect::<Vec<_>>(), [a.id]);
}

#[sqlx::test(migrations = false)]
async fn starting_a_stopped_sandbox_marks_where_it_resumed(pool: SqlitePool) {
    let db = Db::from_pool(&pool).await;
    let (sandbox, source) = sandbox_with_source(&db, "G1").await;
    let mut conn = db.write().await.unwrap();
    sandboxes::principal_of(&mut conn, Platform::Qq, "U1", "小明")
        .await
        .unwrap();
    let sender = sender(1);
    let raw = json!(null);
    let new = NewEvent {
        sandbox,
        source: &source,
        at: time(),
        kind: Kind::Message,
        sender: &sender,
        addressed: true,
        target: None,
        text: "@Max",
        mentions: &BTreeMap::new(),
        attachments: &[],
        native_id: None,
        quote_id: None,
        raw: &raw,
    };
    // Starting one that runs changes nothing.
    assert!(
        !sandboxes::set_enabled(&mut conn, sandbox, true)
            .await
            .unwrap()
    );
    assert!(
        sandboxes::set_enabled(&mut conn, sandbox, false)
            .await
            .unwrap()
    );
    let while_stopped = events::record(&mut conn, &new).await.unwrap();
    assert!(
        sandboxes::set_enabled(&mut conn, sandbox, true)
            .await
            .unwrap()
    );
    let now = sandboxes::get(&mut conn, sandbox).await.unwrap().unwrap();
    assert!(now.enabled);
    assert_eq!(now.resumed_after, while_stopped.id);
}

#[sqlx::test(migrations = false)]
async fn a_file_is_found_only_by_the_sandboxes_it_was_granted(pool: SqlitePool) {
    let db = Db::from_pool(&pool).await;
    let (a, _) = sandbox_with_source(&db, "GA").await;
    let (b, _) = sandbox_with_source(&db, "GB").await;
    let mut conn = db.write().await.unwrap();
    for sha256 in [
        "0123456789ab".to_owned() + &"0".repeat(52),
        "0123456789ab".to_owned() + &"1".repeat(52),
    ] {
        media::store(
            &mut conn,
            &File {
                sha256: sha256.clone(),
                size: 1,
                mime: None,
            },
        )
        .await
        .unwrap();
        media::grant(&mut conn, a, &sha256).await.unwrap();
    }
    // Two files share the prefix: it names neither.
    assert!(
        media::find(&mut conn, a, "0123456789ab")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        media::find(&mut conn, a, "0123456789ab1")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        media::find(&mut conn, b, "0123456789ab1")
            .await
            .unwrap()
            .is_none()
    );
    assert!(media::find(&mut conn, a, "0123").await.unwrap().is_none());

    assert!(links::link(&mut conn, a, b).await.unwrap());
    let of_b = links::of(&mut conn, b).await.unwrap();
    assert_eq!(of_b.enterers.len(), 1);
    assert_eq!(of_b.enterers[0].title.as_deref(), Some("测试群"));
}
