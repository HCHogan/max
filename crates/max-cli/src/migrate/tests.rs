//! A v1 database with made-up rows, copied.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use max_db::{Db, events, media, sandboxes};
use max_wire::{Kind, Platform};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePool};

use super::{Copied, migrate};

/// A directory of the test's own, made anew.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("max-migrate-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn a_v1_database_is_copied_with_its_ids() {
    let dir = scratch("copy");
    let old = dir.join("old.db");
    let options = SqliteConnectOptions::new()
        .filename(&old)
        .create_if_missing(true);
    let pool = SqlitePool::connect_with(options).await.unwrap();
    sqlx::raw_sql(include_str!("v1.sql"))
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;
    let new = dir.join("new.db");
    let owners = HashSet::from([(Platform::Qq, "U_XM".to_owned())]);
    let copied = migrate(&old, &new, &owners).await.unwrap();
    assert_eq!(
        copied,
        Copied {
            sandboxes: 2,
            sources: 3,
            events: 6,
            files: 1
        }
    );

    let db = Db::open(&new).await.unwrap();
    let mut conn = db.write().await.unwrap();
    let qq = events::after(&mut conn, 5, 0, 10).await.unwrap();
    // Max's refused message, the order to kill and the reaction to the
    // refused message are left out; what the old account heard is kept.
    assert_eq!(
        qq.iter().map(|e| e.id).collect::<Vec<_>>(),
        [99, 100, 101, 104]
    );
    let (heard, hi) = (&qq[0], &qq[1]);
    assert_eq!(
        (heard.source.as_str(), heard.sender.principal),
        ("qq-legacy-g-20002", 2)
    );
    assert_eq!(hi.source, "qq-g-G_TEST");
    assert_eq!(hi.text, "hi <@1>");
    assert_eq!(hi.mentions, BTreeMap::from([(1, "Max".to_owned())]));
    assert_eq!(hi.attachments[0].sha256.as_deref(), Some(&*"a".repeat(64)));
    assert_eq!(hi.attachments[0].name.as_deref(), Some("a.png"));
    assert!(hi.sender.is_owner && hi.addressed);
    let reply = &qq[2];
    assert_eq!(reply.native_id.as_deref(), Some("M101"));
    assert_eq!(reply.target, Some(100));
    assert_eq!(reply.raw["ext_info"], json!({ "ref_idx": "REF101" }));
    assert_eq!(
        (qq[3].kind, qq[3].target, &*qq[3].text),
        (Kind::React, Some(101), "👍")
    );

    let discord = events::after(&mut conn, 6, 0, 10).await.unwrap();
    // 小红 was merged into 小明.
    assert_eq!(discord[0].sender.principal, 2);
    assert_eq!(discord[0].text, "<@all> 看这里");
    assert_eq!(discord[1].kind, Kind::Other);
    assert_eq!(discord[1].text, "pick");
    assert_eq!(discord[1].raw["values"], json!(["a"]));

    let source = sandboxes::source_by_id(&mut conn, "dc-c-800")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.scope["guild_id"], "700");
    assert!(!sandboxes::get(&mut conn, 6).await.unwrap().unwrap().enabled);
    assert!(
        media::find(&mut conn, 6, &"a".repeat(12))
            .await
            .unwrap()
            .is_some()
    );
    assert!(max_db::links::linked(&mut conn, 5, 6).await.unwrap());
    // New events come after the copied ones.
    let next = sandboxes::create(&mut conn).await.unwrap();
    assert_eq!(next, 7);
    let seq: i64 = sqlx::query_scalar("select seq from sqlite_sequence where name = 'events'")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(seq, 107);
    // A second copy into the same file is refused.
    drop(conn);
    db.close().await;
    assert!(migrate(&old, &new, &owners).await.is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
