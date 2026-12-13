use std::time::Duration;

use tokio::task::{JoinHandle, JoinSet};
use tracing::warn;

/// Session JoinSet + dispatcher share one timeout; gateway join uses a second timeout of the same duration.
pub(crate) const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LifecyclePhase {
    Running,
    Closing,
    Stopped,
}

/// Wait for every task in `join_set` and optional `extra` until `timeout`.
/// On timeout, abort whatever is still running and await those joins (never drop a handle).
pub(crate) async fn drain_join_set(
    join_set: &mut JoinSet<()>,
    extra: Option<JoinHandle<()>>,
    timeout: Duration,
) {
    match extra {
        Some(handle) => drain_with_extra(join_set, handle, timeout).await,
        None => drain_only(join_set, timeout).await,
    }
}

async fn drain_only(join_set: &mut JoinSet<()>, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if join_set.is_empty() {
            return;
        }
        tokio::select! {
            biased;
            result = join_set.join_next() => {
                if result.is_none() {
                    return;
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                warn!("graceful shutdown timed out, aborting remaining tasks");
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                return;
            }
        }
    }
}

async fn drain_with_extra(
    join_set: &mut JoinSet<()>,
    mut extra: JoinHandle<()>,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut extra_done = false;
    loop {
        if join_set.is_empty() && extra_done {
            return;
        }
        tokio::select! {
            biased;
            result = join_set.join_next(), if !join_set.is_empty() => {
                if result.is_none() && extra_done {
                    return;
                }
            }
            result = &mut extra, if !extra_done => {
                let _ = result;
                extra_done = true;
            }
            _ = tokio::time::sleep_until(deadline) => {
                warn!("graceful shutdown timed out, aborting remaining tasks");
                join_set.abort_all();
                if !extra_done {
                    extra.abort();
                    let _ = extra.await;
                }
                while join_set.join_next().await.is_some() {}
                return;
            }
        }
    }
}

/// Join `handle` until `timeout`. On timeout abort and await once; never await twice.
pub(crate) async fn join_or_abort(mut handle: JoinHandle<()>, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    tokio::select! {
        biased;
        _ = &mut handle => {}
        _ = tokio::time::sleep_until(deadline) => {
            warn!("gateway task did not exit before deadline, aborting");
            handle.abort();
            let _ = handle.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct DropProbe {
        dropped: Arc<AtomicUsize>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn drain_join_set_timeout_aborts_and_joins_pending_tasks() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut join_set = JoinSet::new();
        let probe = DropProbe {
            dropped: dropped.clone(),
        };
        join_set.spawn(async move {
            let _probe = probe;
            std::future::pending::<()>().await;
        });
        let extra_dropped = Arc::new(AtomicUsize::new(0));
        let extra_probe = DropProbe {
            dropped: extra_dropped.clone(),
        };
        let extra = tokio::spawn(async move {
            let _probe = extra_probe;
            std::future::pending::<()>().await;
        });

        drain_join_set(&mut join_set, Some(extra), Duration::ZERO).await;

        assert!(join_set.is_empty());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
        assert_eq!(extra_dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn join_or_abort_timeout_aborts_pending_handle_once() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let probe = DropProbe {
            dropped: dropped.clone(),
        };
        let handle = tokio::spawn(async move {
            let _probe = probe;
            std::future::pending::<()>().await;
        });
        join_or_abort(handle, Duration::ZERO).await;
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn drain_join_set_completes_ready_tasks_without_abort() {
        let dropped = Arc::new(AtomicUsize::new(0));
        let mut join_set = JoinSet::new();
        let probe = DropProbe {
            dropped: dropped.clone(),
        };
        join_set.spawn(async move {
            let _probe = probe;
        });
        drain_join_set(&mut join_set, None, Duration::from_secs(2)).await;
        assert!(join_set.is_empty());
        assert_eq!(dropped.load(Ordering::SeqCst), 1);
    }
}
