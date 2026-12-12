//! Structured task ownership via [`Scope`], the sole mechanism for spawning
//! async tasks in `max`. See `docs/architecture.md` and `docs/design/runtime.md`.
//!
//! Each spawned task receives a child [`CancellationToken`] cancelled by
//! [`Scope::close`]. Tasks with cleanup work observe the token and exit
//! cooperatively; remaining tasks are aborted once the grace period expires.
//! Dropping a [`Scope`] immediately aborts all owned tasks without waiting.

use std::future::Future;
use std::time::Duration;

use tokio::task::{AbortHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::error;

/// Structured owner for spawned Tokio tasks. See module documentation.
#[derive(Debug, Default)]
pub struct Scope {
    tasks: JoinSet<()>,
    token: CancellationToken,
}

impl Scope {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawns `task` with a child cancellation token tied to this scope. The
    /// returned [`AbortHandle`] can abort this task individually.
    pub fn spawn<F>(&mut self, task: impl FnOnce(CancellationToken) -> F) -> AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.reap();
        self.tasks.spawn(task(self.token.child_token()))
    }

    /// A token cancelled when the scope closes, for what isn't one of its
    /// tasks but ends with them.
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.token.child_token()
    }

    /// Cancels all tasks in the scope, waits up to `grace` for cooperative
    /// shutdown, then aborts any remaining tasks and awaits their termination.
    pub async fn close(mut self, grace: Duration) {
        self.token.cancel();
        let finished = timeout(grace, async {
            while let Some(result) = self.tasks.join_next().await {
                report(result);
            }
        })
        .await;
        if finished.is_err() {
            self.tasks.shutdown().await;
        }
    }

    /// Drains already-completed tasks so long-lived scopes do not accumulate
    /// join handles.
    fn reap(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            report(result);
        }
    }
}

fn report(result: Result<(), tokio::task::JoinError>) {
    if let Err(error) = result
        && error.is_panic()
    {
        error!(%error, "a task panicked");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use tokio::sync::oneshot;
    use tokio::time::{Instant, sleep};

    use super::*;

    /// Tracks how many spawned tasks completed cleanly vs. were dropped/aborted.
    #[derive(Clone, Default)]
    struct Ends {
        finished: Arc<AtomicU32>,
        dropped: Arc<AtomicU32>,
    }

    struct Guard(Ends, bool);

    impl Drop for Guard {
        fn drop(&mut self) {
            let counter = if self.1 {
                &self.0.finished
            } else {
                &self.0.dropped
            };
            counter.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn close_lets_willing_tasks_finish_and_aborts_the_rest() {
        let ends = Ends::default();
        let mut scope = Scope::new();
        let polite = ends.clone();
        scope.spawn(move |token| async move {
            let mut guard = Guard(polite, false);
            token.cancelled().await;
            sleep(Duration::from_secs(1)).await;
            guard.1 = true;
        });
        let stubborn = ends.clone();
        scope.spawn(move |_| async move {
            let _guard = Guard(stubborn, false);
            sleep(Duration::from_secs(3600)).await;
        });
        let start = Instant::now();
        scope.close(Duration::from_secs(5)).await;
        assert_eq!(start.elapsed(), Duration::from_secs(5));
        assert_eq!(ends.finished.load(Ordering::SeqCst), 1);
        assert_eq!(ends.dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn dropping_aborts() {
        let ends = Ends::default();
        let (started, running) = oneshot::channel();
        let mut scope = Scope::new();
        let counted = ends.clone();
        scope.spawn(move |_| async move {
            let _guard = Guard(counted, false);
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        running.await.unwrap();
        drop(scope);
        tokio::task::yield_now().await;
        assert_eq!(ends.dropped.load(Ordering::SeqCst), 1);
    }
}
