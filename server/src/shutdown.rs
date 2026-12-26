//! Stopping the server in time.
//!
//! `docker stop` sends SIGTERM and kills the process ten seconds later. Every
//! step of the shutdown in `main` therefore has a limit, nine seconds in all.

use std::time::Duration;

/// How long requests that are still running may take after the signal.
pub const HTTP_DRAIN: Duration = Duration::from_secs(5);

/// How long the clean-up after that may take: background tasks, last
/// telemetry, database connections.
pub const CLEANUP: Duration = Duration::from_secs(3);

/// The share of [`CLEANUP`] for the telemetry collector: an unreachable one must
/// not use up the time for the database.
pub const COLLECTOR: Duration = Duration::from_millis(1500);

/// How long the runtime waits for blocking calls at the very end.
pub const RUNTIME: Duration = Duration::from_secs(1);

/// Wait until somebody asks the server to stop: Ctrl+C, or SIGTERM from
/// `docker stop`, systemd and the like.
///
/// # Panics
///
/// When the signal handlers cannot be installed.
pub async fn requested() {
    #[cfg(unix)]
    let terminated = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install the SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminated = std::future::pending::<()>();

    tokio::select! {
        result = tokio::signal::ctrl_c() => result.expect("Failed to install the Ctrl+C handler"),
        () = terminated => {}
    }
}
