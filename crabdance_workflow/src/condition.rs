//! Condition-await: park a workflow task until a predicate over workflow-local
//! state becomes true (Go's `workflow.Await`, designed in ADR 0005).
//!
//! A `poll_fn` returning `Pending` with no waker registered anywhere would stall
//! forever under the wake-driven dispatcher — nothing ever re-polls it. The
//! [`ConditionFuture`] returned by
//! [`WorkflowContext::await_condition`](crate::WorkflowContext::await_condition)
//! instead parks its waker in a dispatcher-shared [`ConditionWaiters`] registry.
//! When a pump pass would otherwise conclude all-blocked (quiescence), the
//! dispatcher wakes every parked condition waiter — in creation order — and pumps
//! again, converging once a wake-pass resolves no condition (see
//! [`WorkflowDispatcher::execute_until_all_blocked`](crate::dispatcher::WorkflowDispatcher::execute_until_all_blocked)).
//! This reproduces Go's re-evaluate-on-every-yield semantics at pump-pass
//! granularity, and terminates because pure predicates cannot change their answer
//! without some other task running in between.
//!
//! Cancellation is pure local wiring to the ADR 0004 cancellation tree: a parked
//! condition resolves `Err(cancelled)` when the creating context's scope is
//! cancelled (there is no server decision to cancel), so a cancelled workflow is
//! never stuck behind a predicate that can no longer become true.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::cancel_scope::ScopeNode;
use crate::future::DefaultWorkflowError;

/// One registered condition await. The future and the registry share the entry;
/// the registry wakes the parked waker at quiescence, the future marks the entry
/// done when it resolves (or is dropped), letting the registry prune it.
pub(crate) struct ConditionEntry {
    /// Waker of the task parked on this condition, if currently parked.
    waker: Mutex<Option<Waker>>,
    /// The condition resolved (predicate true or cancelled) or its future was
    /// dropped; the registry prunes done entries and never re-wakes them.
    done: AtomicBool,
}

impl ConditionEntry {
    fn park(&self, waker: &Waker) {
        *self.waker.lock().unwrap() = Some(waker.clone());
    }

    fn mark_done(&self) {
        self.done.store(true, Ordering::SeqCst);
        // Drop any parked waker so a pruned entry cannot be woken again.
        *self.waker.lock().unwrap() = None;
    }

    fn is_done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }
}

/// Dispatcher-shared registry of parked condition waiters, in creation order.
///
/// Owned by the [`WorkflowDispatcher`](crate::dispatcher::WorkflowDispatcher)
/// (like the join-waker registry) and shared with the
/// [`WorkflowContext`](crate::WorkflowContext) via `set_dispatcher`, so
/// `await_condition` can register waiters the pump re-arms at quiescence.
#[derive(Default)]
pub struct ConditionWaiters {
    /// Registered condition awaits, in creation order. Done entries are pruned
    /// on each re-arm pass.
    entries: Mutex<Vec<Arc<ConditionEntry>>>,
    /// Set whenever a condition resolves (met or cancelled). The pump consumes
    /// it to decide whether another quiescence re-arm could make progress.
    resolved: AtomicBool,
}

impl ConditionWaiters {
    /// Register a new condition await, in creation order.
    pub(crate) fn register(&self) -> Arc<ConditionEntry> {
        let entry = Arc::new(ConditionEntry {
            waker: Mutex::new(None),
            done: AtomicBool::new(false),
        });
        self.entries.lock().unwrap().push(entry.clone());
        entry
    }

    /// Note that a condition resolved; consumed by [`take_resolved`](Self::take_resolved).
    fn note_resolved(&self) {
        self.resolved.store(true, Ordering::SeqCst);
    }

    /// Whether any condition resolved since the last call (consuming the flag).
    pub(crate) fn take_resolved(&self) -> bool {
        self.resolved.swap(false, Ordering::SeqCst)
    }

    /// Wake every parked, unresolved condition waiter, in creation order, and
    /// prune done entries. Returns how many waiters were woken.
    pub(crate) fn wake_parked(&self) -> usize {
        let mut entries = self.entries.lock().unwrap();
        entries.retain(|e| !e.is_done());
        let mut woken = 0;
        for entry in entries.iter() {
            let waker = entry.waker.lock().unwrap().take();
            if let Some(waker) = waker {
                waker.wake();
                woken += 1;
            }
        }
        woken
    }
}

/// Future returned by
/// [`WorkflowContext::await_condition`](crate::WorkflowContext::await_condition):
/// resolves `Ok(())` once the predicate returns true, or `Err(cancelled)` once
/// the creating context's scope is cancelled.
///
/// The predicate is checked before cancellation on every poll (Go's `Await`
/// checks `condition()` before the context's done channel), so a condition that
/// is already true resolves `Ok(())` even on a cancelled scope.
pub struct ConditionFuture<F> {
    pred: F,
    entry: Arc<ConditionEntry>,
    waiters: Arc<ConditionWaiters>,
    scope: Arc<ScopeNode>,
}

impl<F> ConditionFuture<F> {
    pub(crate) fn new(
        pred: F,
        entry: Arc<ConditionEntry>,
        waiters: Arc<ConditionWaiters>,
        scope: Arc<ScopeNode>,
    ) -> Self {
        Self {
            pred,
            entry,
            waiters,
            scope,
        }
    }

    /// Resolve: mark the entry done (pruning it from the registry) and flag the
    /// resolution so the pump allows another quiescence re-arm — this future's
    /// continuation may have changed state another parked predicate depends on.
    fn resolve(&self) {
        self.entry.mark_done();
        self.waiters.note_resolved();
    }
}

impl<F> Future for ConditionFuture<F>
where
    F: FnMut() -> bool + Send,
{
    type Output = Result<(), DefaultWorkflowError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // Sound: `pred` is only ever called through `&mut` and never moved out
        // of the pinned location; no field is structurally pinned.
        let this = unsafe { self.get_unchecked_mut() };

        if (this.pred)() {
            this.resolve();
            return Poll::Ready(Ok(()));
        }
        // Park on the scope's cancel waiters so a cross-task `scope.cancel()`
        // re-polls this task within the same pump. `park_waiter` re-checks
        // cancellation under the waiters lock, closing the check-then-park race.
        if this.scope.park_waiter(cx.waker()) {
            this.resolve();
            return Poll::Ready(Err(crate::future::WorkflowError::cancelled()));
        }
        this.entry.park(cx.waker());
        Poll::Pending
    }
}

impl<F> Drop for ConditionFuture<F> {
    fn drop(&mut self) {
        // A dropped condition (e.g. a losing `workflow_select!` branch) must not
        // keep the quiescence re-arm waking a task that no longer polls it.
        self.entry.mark_done();
    }
}
