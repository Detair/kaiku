//! Shared utility functions

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::time::{Duration, Instant};

use futures::FutureExt;

/// First pause before [`keep_running`] starts a task again.
const RESTART_PAUSE_MIN: Duration = Duration::from_secs(1);
/// Longest pause; a task that ran longer than this starts over at the first.
const RESTART_PAUSE_MAX: Duration = Duration::from_mins(1);

/// Run a background task that has to live as long as the server.
///
/// A panic ends only the task it happens in, so a loop that is started once
/// would be missing until the next restart of the server. Here the panic is
/// logged as an error and `body` runs again after a pause (1 s, doubling to
/// 60 s while it keeps panicking). What `body` captured stays available to
/// the next run. Ends when `body` returns.
pub async fn keep_running(task: &'static str, mut body: impl AsyncFnMut()) {
    let mut pause = RESTART_PAUSE_MIN;
    loop {
        let started = Instant::now();
        let Err(panic) = AssertUnwindSafe(body()).catch_unwind().await else {
            return;
        };
        if started.elapsed() > RESTART_PAUSE_MAX {
            pause = RESTART_PAUSE_MIN;
        }
        tracing::error!(
            task,
            panic = panic_message(&*panic),
            restart_in = ?pause,
            "Background task panicked; starting it again"
        );
        tokio::time::sleep(pause).await;
        pause = (pause * 2).min(RESTART_PAUSE_MAX);
    }
}

/// The text of a caught panic, for the log.
pub fn panic_message(panic: &(dyn Any + Send)) -> &str {
    panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("(no text)")
}

/// Format file size in human-readable units
///
/// # Examples
///
/// ```
/// use vc_server::util::format_file_size;
///
/// assert_eq!(format_file_size(512), "512 bytes");
/// assert_eq!(format_file_size(2048), "2KB");
/// assert_eq!(format_file_size(5 * 1024 * 1024), "5.0MB");
/// ```
pub fn format_file_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} bytes")
    } else if bytes < 1024 * 1024 {
        format!("{}KB", bytes / 1024)
    } else {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Fill `buf` from the operating system's CSPRNG.
///
/// # Panics
/// If the operating system cannot provide random bytes.
pub fn fill_os_random(buf: &mut [u8]) {
    use rand::TryRng;
    rand::rngs::SysRng
        .try_fill_bytes(buf)
        .expect("the operating system must provide random bytes");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn keep_running_starts_again_after_a_panic() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut runs = 0;
        // Spawned, as the server does it: the task must be `Send`.
        let task = tokio::spawn(keep_running("test", async move || {
            runs += 1;
            // Something borrowed from the captures across an await point.
            let tx = &tx;
            tokio::task::yield_now().await;
            tx.send(runs).unwrap();
            match runs {
                1 => panic!("a literal"),
                2 => panic!("run {runs}"),
                _ => {}
            }
        }));
        task.await.expect("the panics do not end the task");
        let mut seen = Vec::new();
        while let Some(run) = rx.recv().await {
            seen.push(run);
        }
        assert_eq!(seen, [1, 2, 3], "ends with the run that returns");
    }

    #[test]
    fn panic_message_reads_both_text_types() {
        let text = |f: fn()| std::panic::catch_unwind(f).unwrap_err();
        assert_eq!(panic_message(&*text(|| panic!("literal"))), "literal");
        let formatted = text(|| panic!("run {}", std::hint::black_box(1)));
        assert_eq!(panic_message(&*formatted), "run 1");
        let other = text(|| std::panic::panic_any(1));
        assert_eq!(panic_message(&*other), "(no text)");
    }

    #[test]
    fn test_format_file_size() {
        assert_eq!(format_file_size(0), "0 bytes");
        assert_eq!(format_file_size(512), "512 bytes");
        assert_eq!(format_file_size(1023), "1023 bytes");
        assert_eq!(format_file_size(1024), "1KB");
        assert_eq!(format_file_size(2048), "2KB");
        assert_eq!(format_file_size(256 * 1024), "256KB");
        assert_eq!(format_file_size(1024 * 1024 - 1), "1023KB");
        assert_eq!(format_file_size(1024 * 1024), "1.0MB");
        assert_eq!(format_file_size(5 * 1024 * 1024), "5.0MB");
        assert_eq!(format_file_size(5_500_000), "5.2MB");
    }
}
