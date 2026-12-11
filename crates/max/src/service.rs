//! Host-side Max tools exposed to VM programs over the guest HTTP service.
//! Each tool implements [`tool::Tool`]. See `docs/design/tools.md`.

pub(crate) mod acts;
mod chat_file;
mod config;
mod edit_message;
mod find_stickers;
mod forward;
mod help;
mod history;
mod http;
mod keywords;
mod media;
mod mute_member;
mod program;
mod recall_message;
pub(crate) mod rows;
mod send_components;
mod send_file;
mod send_image;
mod send_voice;
pub mod tool;
mod web_search;

pub use forward::{Opened, Turns, api, router as agents};
pub(crate) use http::hung_up;
pub use http::{Caller, Calling, Waited, Whose, router, serve};
pub use media::router as media;
pub use mute_member::MuteMember;

#[cfg(test)]
mod runner_tests;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use chrono::FixedOffset;
use max_db::Db;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tracing::warn;

use crate::adapter::Adapters;
use crate::conversation::{Place, Poster};
use crate::media::store::Store;
use crate::search::Search;

/// Shared host dependencies constructed once at startup. Optional services are
/// `None` when not configured.
#[derive(Clone)]
pub struct Services {
    /// The database.
    pub db: Db,
    /// Local timezone offset used when formatting timestamps for tools.
    pub offset: FixedOffset,
    /// Web search client backing `web_search`.
    pub search: Option<Arc<Search>>,
    /// Content-addressed media store for sent images, files, and voice notes.
    pub store: Option<Arc<Store>>,
    /// The open turns, as `/llm` knows them.
    pub turns: Turns,
    /// Registered chat platform adapters.
    pub platforms: Adapters,
}

/// Formats `Services` using configured platform keys (adapters do not implement `Debug`).
impl fmt::Debug for Services {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Services")
            .field("offset", &self.offset)
            .field("search", &self.search)
            .field("store", &self.store)
            .field("platforms", &self.platforms.keys().collect::<Vec<_>>())
            .finish_non_exhaustive()
    }
}

/// Execution context for a tool call originating from a conversation's VM.
/// Every caller inside a VM (turn code, background jobs, subagents, resident
/// units) has uniform access to all tools.
#[derive(Debug)]
pub struct Context {
    /// Shared host services (database, media store, adapters, search).
    pub services: Arc<Services>,
    /// Target conversation metadata and platform location.
    pub place: Arc<Place>,
    /// Per-page token budget matching the active model's item cap.
    pub page_tokens: u32,
    /// Per-call wall-clock timeout in effect when the call started.
    pub call_time: Duration,
    /// Handle for posting or mutating messages in the conversation; `None` in
    /// `vm-check` and isolated unit tests.
    pub poster: Option<Poster>,
}

#[cfg(test)]
impl Services {
    /// Minimal `Services` with only a database and UTC+8 offset.
    #[must_use]
    pub fn bare(db: Db) -> Self {
        Self {
            db,
            offset: crate::conversation::testing::offset(),
            search: None,
            store: None,
            turns: Turns::default(),
            platforms: Adapters::new(),
        }
    }
}

#[cfg(test)]
impl Context {
    /// Test context for `place` with 2000-token pages, no `/work`, and no poster.
    #[must_use]
    pub fn check(services: Services, place: Arc<Place>) -> Self {
        Self {
            services: Arc::new(services),
            place,
            page_tokens: 2000,
            call_time: max_core::limits::CALL_TIME,
            poster: None,
        }
    }
}

/// Structured tool error returned to the calling program.
#[derive(Debug)]
pub struct Failure {
    /// Stable machine-readable error code.
    pub code: &'static str,
    /// Human-readable error message returned to the caller.
    pub message: String,
    /// Underlying database error logged internally and omitted from caller responses.
    cause: Option<sqlx::Error>,
}

/// Compares caller-visible `code` and `message` only.
impl PartialEq for Failure {
    fn eq(&self, other: &Self) -> bool {
        (self.code, &self.message) == (other.code, &other.message)
    }
}

impl Eq for Failure {}

impl Failure {
    /// Creates a caller-visible failure with no internal cause.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            cause: None,
        }
    }

    /// Logs the internal database error cause, if present.
    pub(crate) fn log(&self, tool: &str) {
        if let Some(error) = &self.cause {
            warn!(tool, %error, "a Max tool's query failed");
        }
    }

    /// Failure returned when Max shuts down while a call is pending or in flight.
    #[must_use]
    pub fn closed() -> Self {
        Self::new("closed", "Max stopped before it was done")
    }
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        Self {
            cause: Some(error),
            ..Self::new("internal", "the database failed; try again later")
        }
    }
}

/// Dispatches Max tool `name` with `args`, or the act of the bus's named so
/// ([`acts`]), enforcing `context.call_time`.
///
/// # Errors
///
/// Returns the tool's [`Failure`], `unknown_tool` if `name` is not registered,
/// or `timeout` if execution exceeds `context.call_time`.
pub async fn call(name: &str, context: &Context, args: Value) -> Result<Value, Failure> {
    let run = async {
        let Some(tool) = tool::find(name) else {
            let acted = acts::run(name, context, args).await;
            return acted.unwrap_or_else(|| Err(unknown(name)));
        };
        tool.call(context, args).await
    };
    let done = tokio::time::timeout(context.call_time, run)
        .await
        .unwrap_or_else(|_| Err(http::late(context.call_time)));
    if let Err(failure) = &done {
        failure.log(name);
    }
    done
}

/// Builds an `unknown_tool` failure for an unregistered tool name.
fn unknown(name: &str) -> Failure {
    Failure::new("unknown_tool", format!("there is no tool named {name}"))
}

fn internal() -> Failure {
    Failure::new("internal", "something went wrong; try again later")
}

fn arguments<T: DeserializeOwned>(tool: &str, args: Value) -> Result<T, Failure> {
    serde_json::from_value(args).map_err(|error| {
        Failure::new(
            "bad_arguments",
            format!("{tool}'s arguments are wrong: {error}"),
        )
    })
}

/// Test helpers substituting for conversation actors and the VM Unix socket.
#[cfg(test)]
pub(crate) mod testing {
    use axum::extract::ConnectInfo;
    use axum::{Extension, Router};
    use max_core::ids::ConversationId;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
    use tokio_util::sync::CancellationToken;

    use super::{Caller, Context, call};
    use crate::conversation::Signal;
    use crate::scope::Scope;

    /// Serves `app` on TCP `listener` until `stop`, attributing every request
    /// to `conversation` so local Node `fetch` tests do not need a Unix socket.
    pub(crate) async fn serve(
        conversation: ConversationId,
        listener: TcpListener,
        app: Router,
        stop: CancellationToken,
    ) {
        let app = app.layer(Extension(ConnectInfo(Caller(Some(conversation)))));
        let served = axum::serve(listener, app);
        let _ = served.with_graceful_shutdown(stop.cancelled_owned()).await;
    }

    /// Spawns a test dispatcher in `scope` that executes incoming `Signal::Call`
    /// requests directly against `context`.
    pub(crate) fn answering(scope: &mut Scope, context: Context) -> UnboundedSender<Signal> {
        let (calls, mut called) = unbounded_channel();
        scope.spawn(move |_| async move {
            while let Some(signal) = called.recv().await {
                let Signal::Call {
                    conversation,
                    tool,
                    args,
                    reply,
                    ..
                } = signal
                else {
                    panic!("{signal:?}");
                };
                assert_eq!(conversation, context.place.conversation);
                let _ = reply.send(call(&tool, &context, args).await);
            }
        });
        calls
    }
}
