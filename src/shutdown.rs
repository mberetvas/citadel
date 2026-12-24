//! Stopping a long-running command on the signals a terminal and a service manager send.

use std::future::Future;

use tokio_util::sync::CancellationToken;

/// Run `task` to its end, with a token that `SIGINT` or `SIGTERM` cancels.
pub(crate) async fn until_signal<T, F>(task: impl FnOnce(CancellationToken) -> F) -> T
where
    F: Future<Output = T>,
{
    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    let signal_task = tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        // Before the log line: writing it panics when nobody reads stderr any more, and the
        // signal, which no longer ends the process by itself, would be lost.
        signal_cancel.cancel();
        tracing::info!("shutdown signal received; stopping");
    });

    let res = task(cancel.clone()).await;
    cancel.cancel();
    signal_task.abort();
    res
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
