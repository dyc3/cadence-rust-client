//! In-flight task tracking for graceful worker shutdown.
//!
//! On stop the worker first halts its pollers (so no new tasks are fetched),
//! then *drains* the executions already in flight — waiting, bounded by
//! `worker_stop_timeout`, for them to finish — and finally aborts whatever is
//! still running. [`TaskTracker`] is the seam that makes the "wait for the
//! in-flight executions to finish" step possible: it is the tokio analogue of
//! Go's `baseWorker` `shutdownWG` WaitGroup (`internal/internal_worker_base.go`),
//! plus the ability to forcibly abort the stragglers once the window elapses
//! (Go merely stops waiting). Issue #59.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;
use tokio::task::AbortHandle;

/// Tracks detached, in-flight task executions so they can be drained on shutdown.
///
/// A task spawned through [`TaskTracker::spawn`] keeps its [`AbortHandle`] in a
/// registry until it finishes, at which point it removes itself and — when it was
/// the last one — wakes any [`TaskTracker::wait_idle`] waiter. Cloning shares the
/// same registry, so one tracker can be handed to every subsystem that spawns
/// executions (the decision/activity poll loops and the local-activity executor)
/// and drained as a whole.
#[derive(Clone, Default)]
pub struct TaskTracker {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    handles: Mutex<HashMap<u64, AbortHandle>>,
    next_id: AtomicU64,
    idle: Notify,
}

/// Removes a task's registry entry when its future is dropped — on normal
/// completion *and* on abort (an aborted task never runs code after its last
/// await point, so cleanup must live in a `Drop` impl, not after `fut.await`).
struct Deregister {
    inner: Arc<Inner>,
    id: u64,
}

impl Drop for Deregister {
    fn drop(&mut self) {
        let mut handles = self.inner.handles.lock().unwrap();
        handles.remove(&self.id);
        if handles.is_empty() {
            self.inner.idle.notify_waiters();
        }
    }
}

impl TaskTracker {
    /// Create an empty tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn a tracked task onto the current runtime. Its abort handle is retained
    /// until the task finishes or is aborted, at which point it deregisters itself
    /// — notifying [`wait_idle`](Self::wait_idle) when it was the last outstanding
    /// task.
    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let deregister = Deregister {
            inner: Arc::clone(&self.inner),
            id,
        };

        // Hold the registry lock across the spawn+insert so the task's self-removal
        // (which takes the same lock) cannot run before the handle is registered —
        // otherwise a task that finishes immediately could leave a stale entry that
        // never drains.
        let mut handles = self.inner.handles.lock().unwrap();
        let handle = tokio::spawn(async move {
            let _deregister = deregister;
            fut.await;
        });
        handles.insert(id, handle.abort_handle());
    }

    /// Number of tracked tasks that have not yet finished.
    pub fn len(&self) -> usize {
        self.inner.handles.lock().unwrap().len()
    }

    /// Whether no tracked task remains.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Wait until no tracked task remains.
    ///
    /// The caller must first stop feeding the tracker (i.e. stop the pollers) so the
    /// outstanding count only decreases; otherwise this may wait longer than
    /// intended. Bound the wait with [`tokio::time::timeout`] to enforce
    /// `worker_stop_timeout`.
    pub async fn wait_idle(&self) {
        loop {
            // Register for the notification *before* checking emptiness so the
            // transition to empty cannot slip between the check and the await.
            let notified = self.inner.idle.notified();
            if self.is_empty() {
                return;
            }
            notified.await;
        }
    }

    /// Abort every still-running tracked task. Used once the drain window elapses.
    /// Each task deregisters itself as its future is dropped, so the tracker
    /// drains to empty after the aborts are processed.
    pub fn abort_all(&self) {
        // Clone the handles out of the lock: an abort can drop the task's future
        // (and run its `Deregister`) on this thread, which takes the same lock.
        let handles: Vec<AbortHandle> = self
            .inner
            .handles
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for handle in handles {
            handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn wait_idle_returns_immediately_when_empty() {
        let tracker = TaskTracker::new();
        // No tasks tracked: draining is instantaneous.
        tokio::time::timeout(Duration::from_secs(1), tracker.wait_idle())
            .await
            .expect("empty tracker drains immediately");
    }

    #[tokio::test(start_paused = true)]
    async fn wait_idle_resolves_after_tracked_tasks_finish() {
        let tracker = TaskTracker::new();
        for _ in 0..5 {
            tracker.spawn(async {
                tokio::time::sleep(Duration::from_secs(1)).await;
            });
        }
        assert_eq!(tracker.len(), 5);
        tracker.wait_idle().await;
        assert!(tracker.is_empty(), "all tracked tasks drained");
    }

    #[tokio::test(start_paused = true)]
    async fn abort_all_cancels_outstanding_tasks() {
        use std::sync::atomic::AtomicBool;

        let tracker = TaskTracker::new();
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        tracker.spawn(async move {
            // Runs far longer than the drain window; must be aborted, never setting
            // the flag.
            tokio::time::sleep(Duration::from_secs(3600)).await;
            flag.store(true, Ordering::SeqCst);
        });

        // The drain times out because the task outlives the window...
        assert!(
            tokio::time::timeout(Duration::from_secs(1), tracker.wait_idle())
                .await
                .is_err(),
            "long task must not drain within the window"
        );
        // ...so we abort it.
        tracker.abort_all();
        // The aborted task must deregister itself (via its drop guard), so the
        // tracker drains to empty rather than leaking the entry.
        tokio::time::timeout(Duration::from_secs(1), tracker.wait_idle())
            .await
            .expect("aborted tasks must deregister and drain the tracker");
        assert!(tracker.is_empty(), "no leaked entries after abort_all");
        assert!(
            !finished.load(Ordering::SeqCst),
            "aborted task must not run to completion"
        );
    }
}
