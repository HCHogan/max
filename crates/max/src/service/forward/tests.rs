use std::collections::BTreeMap;

use axum::http::header::CONTENT_TYPE;
use max_db::usage::used;
use sqlx::SqlitePool;
use tokio::net::TcpListener;

use super::*;
use crate::conversation::testing::group;
use crate::service::testing::serve;

/// What a background agent's call cost is read from the answer as it passes
/// and recorded for the VM's conversation.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_passed_answer_is_metered(pool: SqlitePool) {
    let recorded = format!(
        "{}/../max-llm/recorded/chat-deepseek-2.sse",
        env!("CARGO_MANIFEST_DIR")
    );
    let recorded = std::fs::read(recorded).unwrap();
    let answer = recorded.clone();
    let provider = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { ([(CONTENT_TYPE, "text/event-stream")], answer) }),
    );
    let mut scope = Scope::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    scope.spawn(move |stop| async move {
        let served = axum::serve(listener, provider);
        let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
    });

    let upstream = Arc::new(Upstream {
        provider: "deep".into(),
        protocol: Protocol::Chat,
        base_url,
        api_key: None,
        headers: Vec::new(),
        model: "deepseek-v4-pro".into(),
        window: 100_000,
        max_output: None,
        idle: Duration::from_secs(5),
    });
    let models = Upstreams {
        default: Arc::clone(&upstream),
        effort: None,
        all: BTreeMap::from([(upstream.reference(), upstream)]),
    };
    let mut conn = pool.acquire().await.unwrap();
    let conversation = group(&mut conn).await.conversation;
    let db = Db::from_pool(&pool).await;
    let app = router(Some(Arc::new(models)), db, &mut scope);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/llm/chat/completions",
        listener.local_addr().unwrap()
    );
    scope.spawn(move |stop| serve(conversation, listener, app, stop));

    let client = reqwest::Client::new();
    let asked = json!({ "model": "anything", "stream": true, "messages": [] });
    let answer = client.post(&url).json(&asked).send().await.unwrap();
    assert_eq!(answer.bytes().await.unwrap(), recorded);
    // Closing the scope lets the meter finish what has passed.
    scope.close(Duration::from_secs(5)).await;

    let since = Utc::now() - chrono::Duration::hours(1);
    let used = used(&mut conn, conversation, since).await.unwrap();
    let [used] = used.as_slice() else {
        panic!("{used:?}");
    };
    assert_eq!(
        (used.provider.as_str(), used.model.as_str()),
        ("deep", "deepseek-v4-pro")
    );
    assert_eq!((used.input, used.output), (638, 30));
}
