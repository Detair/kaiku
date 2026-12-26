//! Stopping the server in time.
//!
//! `docker stop` sends SIGTERM and kills the process ten seconds later. Every
//! step of the shutdown in `main` therefore has a limit, nine seconds in all.

use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// How long requests that are still running, and the follow-up work they
/// started ([`spawn_follow_up`]), may take after the signal.
pub const DRAIN: Duration = Duration::from_secs(5);

/// How long each of the three clean-up steps after that may take.
///
/// The steps: ending the background tasks, flushing the telemetry providers,
/// writing the rest to the database. One limit per step, so that a slow one (an
/// unreachable telemetry collector) does not use up the time of the next.
pub const CLEANUP_STEP: Duration = Duration::from_secs(1);

/// How long the runtime waits for blocking calls at the very end.
pub const RUNTIME: Duration = Duration::from_secs(1);

/// The token that is cancelled when somebody asks the server to stop: Ctrl+C,
/// or SIGTERM from `docker stop`, systemd and the like.
///
/// Call it first thing: without a handler the kernel drops a SIGTERM to the
/// first process of a container.
///
/// # Errors
///
/// When the signal handlers cannot be installed.
pub fn listen() -> std::io::Result<CancellationToken> {
    #[cfg(unix)]
    let requested = {
        use tokio::signal::unix::{signal, SignalKind};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        async move {
            tokio::select! {
                _ = interrupt.recv() => {}
                _ = terminate.recv() => {}
            }
        }
    };
    #[cfg(windows)]
    let requested = {
        let mut interrupt = tokio::signal::windows::ctrl_c()?;
        async move {
            interrupt.recv().await;
        }
    };

    let stop = CancellationToken::new();
    let token = stop.clone();
    tokio::spawn(async move {
        requested.await;
        tracing::info!("Shutdown requested");
        stop.cancel();
    });
    Ok(token)
}

static FOLLOW_UPS: LazyLock<TaskTracker> = LazyLock::new(TaskTracker::new);

/// `tokio::spawn` for work that outlives the request or queue entry behind it.
///
/// Such as a webhook delivery: the shutdown gives it the rest of [`DRAIN`]
/// instead of cutting it off. Not for loops and timers.
pub fn spawn_follow_up<F>(work: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    FOLLOW_UPS.spawn(work)
}

/// Wait until everything started with [`spawn_follow_up`] is done.
pub async fn follow_ups_done() {
    FOLLOW_UPS.close();
    FOLLOW_UPS.wait().await;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use super::*;

    #[tokio::test]
    async fn waits_for_follow_up_work_and_what_that_starts() {
        let done = Arc::new(AtomicBool::new(false));
        let flag = done.clone();
        spawn_follow_up(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            spawn_follow_up(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                flag.store(true, Ordering::SeqCst);
            });
        });
        follow_ups_done().await;
        assert!(done.load(Ordering::SeqCst));
    }
}
