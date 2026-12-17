//! Stopping neatly: Ctrl-C or `kill` end a command after it saved and summed up its work.

use std::sync::atomic::{AtomicBool, Ordering};

static REQUESTED: AtomicBool = AtomicBool::new(false);

/// From now on, the first request to stop only sets a flag. The second one ends the program.
pub fn listen() {
    tokio::spawn(async {
        wait().await;
        request();
        wait().await;
        std::process::exit(130);
    });
}

pub fn is_requested() -> bool {
    REQUESTED.load(Ordering::Relaxed)
}

/// For a command that leaves temporary files behind: on Ctrl-C or `kill`, remove them and exit.
/// `serve` has nothing to save, so unlike `listen` the first signal ends it. A hard kill still
/// leaves the files, which is why they go in the temp directory.
pub fn delete_on_signal(paths: Vec<std::path::PathBuf>) {
    tokio::spawn(async move {
        wait().await;
        for path in &paths {
            let _ = std::fs::remove_file(path);
        }
        std::process::exit(130);
    });
}

/// Prints a line. If nobody reads any more, as after `| head -1`, that is a request to stop, and
/// not a crash as with `println!`.
macro_rules! say {
    ($($part:tt)*) => {{
        use std::io::Write;
        if writeln!(std::io::stdout(), $($part)*).is_err() {
            $crate::stop::request();
        }
    }};
}
pub(crate) use say;

pub fn request() {
    REQUESTED.store(true, Ordering::Relaxed);
}

async fn wait() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}
