use std::collections::BTreeMap;

use axum::http::header::CONTENT_TYPE;
use futures_util::StreamExt;
use max_db::usage::used;
use sqlx::SqlitePool;
use tokio::net::TcpListener;

use super::*;
use crate::conversation::testing::group;
use crate::llm::{Selected, TurnCalls};
use crate::service::testing::serve;

/// A provider at a local port that answers every call with `answer`, and
/// `/llm` before it for `conversation`'s VM: the URL to call.
async fn proxied(
    scope: &mut Scope,
    pool: &SqlitePool,
    conversation: ConversationId,
    turns: Turns,
    answer: impl Fn() -> Body + Clone + Send + Sync + 'static,
) -> String {
    let provider = Router::new().route(
        "/v1/chat/completions",
        post(move || async move { ([(CONTENT_TYPE, "text/event-stream")], answer()) }),
    );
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
        turns: TurnCalls {
            video: false,
            retries: 2,
            idle_window: Duration::from_secs(300),
            temperature: None,
            top_p: None,
            cache_breakpoints: false,
            cache_ttl: max_llm::Ttl::Short,
        },
    });
    let selected = Selected {
        model: Arc::clone(&upstream),
        effort: None,
    };
    // A model of the protocol `fx` doesn't speak, which a turn may be on.
    let other = Arc::new(Upstream {
        provider: "claude".into(),
        protocol: Protocol::Messages,
        model: "opus".into(),
        ..Upstream::clone(&upstream)
    });
    let all = [upstream, other].map(|upstream| (upstream.reference(), upstream));
    let models = Upstreams {
        job: Some(selected.clone()),
        intent: Some(selected.clone()),
        turn: selected,
        all: BTreeMap::from(all),
    };
    let db = Db::from_pool(pool).await;
    let app = router(Arc::new(models), db, turns, scope);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    scope.spawn(move |stop| serve(conversation, listener, app, stop));
    format!("http://127.0.0.1:{port}/llm/chat/completions")
}

/// A turn's call is made while the turn is open: closing the turn cuts the
/// answer that is streaming, and a call that names it after is refused, as
/// is one that names another conversation's turn.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn a_closed_turn_s_calls_are_cut_and_refused(pool: SqlitePool) {
    let mut conn = pool.acquire().await.unwrap();
    let conversation = group(&mut conn).await.conversation;
    let turns = Turns::default();
    // An answer that begins and then says nothing more.
    let hangs = || {
        let first = futures_util::stream::once(async { Ok(Bytes::from("data: {}\n\n")) });
        let rest = futures_util::stream::pending::<io::Result<Bytes>>();
        Body::from_stream(first.chain(rest))
    };
    let mut scope = Scope::new();
    let url = proxied(&mut scope, &pool, conversation, turns.clone(), hangs).await;
    let (mine, theirs) = (TurnId::new(7), TurnId::new(8));
    let _open = turns.open(conversation, mine);
    let _other = turns.open(ConversationId::new(conversation.get() + 1), theirs);

    let client = reqwest::Client::new();
    let call = |turn: TurnId| {
        let asked = json!({ "stream": true, "messages": [] });
        let call = client.post(&url).json(&asked);
        call.header("x-max-turn", turn.to_string()).send()
    };
    let mut answer = call(mine).await.unwrap();
    assert_eq!(answer.chunk().await.unwrap().unwrap(), "data: {}\n\n");
    turns.close(mine);
    assert!(answer.chunk().await.is_err());
    for turn in [mine, theirs] {
        assert_eq!(call(turn).await.unwrap().status(), StatusCode::CONFLICT);
    }
    scope.close(Duration::from_secs(5)).await;
}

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
    let mut scope = Scope::new();
    let mut conn = pool.acquire().await.unwrap();
    let conversation = group(&mut conn).await.conversation;
    let answers = move || Body::from(answer.clone());
    let url = proxied(&mut scope, &pool, conversation, Turns::default(), answers).await;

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

/// `GET /llm` tells `fx` the models it can call, and an agent every model
/// with how a turn calls it.
#[sqlx::test(migrator = "max_db::MIGRATOR")]
async fn the_catalog_is_fx_s_and_an_agent_s(pool: SqlitePool) {
    let mut scope = Scope::new();
    let mut conn = pool.acquire().await.unwrap();
    let conversation = group(&mut conn).await.conversation;
    let url = proxied(
        &mut scope,
        &pool,
        conversation,
        Turns::default(),
        Body::empty,
    )
    .await;
    let url = url.strip_suffix("/chat/completions").unwrap();
    let about: serde_json::Value = reqwest::get(url).await.unwrap().json().await.unwrap();
    assert_eq!(about["model"], "deep/deepseek-v4-pro");
    let named = |models: &serde_json::Value| -> Vec<String> {
        let models = models.as_array().unwrap().iter();
        models
            .map(|model| model["model"].as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(named(&about["models"]), ["deep/deepseek-v4-pro"]);
    let about: max_proto::llm::About = serde_json::from_value(about).unwrap();
    assert_eq!(about.turn.model, "deep/deepseek-v4-pro");
    let [claude, deep] = about.turn.models.as_slice() else {
        panic!("{about:?}");
    };
    assert_eq!(
        (claude.model.as_str(), claude.protocol),
        ("claude/opus", Protocol::Messages)
    );
    assert_eq!(
        (deep.window, deep.retries, deep.idle_window_secs),
        (100_000, 2, 300)
    );
}
