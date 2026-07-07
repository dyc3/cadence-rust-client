//! Cancellation scopes: a tree of cancellable contexts rooted at the workflow.
//!
//! This is the Rust-idiomatic equivalent of the Go client's cancellation tree
//! (`workflow.WithCancel` / `NewDisconnectedContext`), designed in ADR 0004. A
//! [`CancelScope`] is a thin `Clone` newtype over a child
//! [`WorkflowContext`](crate::WorkflowContext)
//! (`Deref<Target = WorkflowContext>`): operations belong to whichever scope's
//! context created them, and cancelling a scope synchronously emits cancel
//! decisions for every in-flight operation in its subtree, in creation order.
//!
//! Key semantics (see `docs/adr/0004-cancellation-scopes.md`):
//! - `scope.cancel()` lives on the scope object itself (tokio `CancellationToken`
//!   semantics: any clone can cancel). Dropping a scope, a future, or a clone
//!   never cancels anything; use [`CancelScope::drop_guard`] for opt-in RAII.
//! - New operations on a cancelled scope fail fast with a cancelled error and
//!   emit **no** schedule decision; scopes created under a cancelled parent are
//!   born cancelled.
//! - Cancellation affects operations, never code: spawned tasks are not aborted —
//!   they observe cancellation via failing operations or
//!   [`WorkflowContext::is_cancelled`](crate::WorkflowContext::is_cancelled) /
//!   [`WorkflowContext::cancelled`](crate::WorkflowContext::cancelled).
//! - A disconnected scope has no inbound cancel edge from its parent, but still
//!   dies with the execution — cleanup work must be awaited before the root
//!   returns, or it silently never runs.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};

use crate::commands::{
    CancelTimerCommand, RequestCancelActivityCommand, RequestCancelChildWorkflowCommand,
    RequestCancelLocalActivityCommand, WorkflowCommand,
};
use crate::context::CommandSink;
use crate::replay_clock::ReplayClock;

/// Sentinel for "no cancel request recorded" in [`CancelGate::requested_at`].
const NO_CANCEL_REQUEST: i64 = i64::MAX;

/// Shared record of the server's `WorkflowExecutionCancelRequested` event for one
/// decision-task re-execution, bridging the replay engine (which folds the event
/// out of history) and the workflow context (which observes it).
///
/// Cancellation has two visibility mechanisms, both required for replay
/// determinism under the re-execute-from-scratch model:
///
/// - **Position-gated (pull)**: while the re-execution is consuming recorded
///   history, the cancel request only becomes visible once the deterministic
///   clock reaches the decision-task boundary at which the event was recorded
///   ([`CancelGate::visible`]). This reproduces the original interleaving: code
///   that ran before the cancel's batch observes "not cancelled" on every
///   re-execution.
/// - **Delivered (push)**: once the workflow quiesces (nothing recorded left to
///   consume), the worker *delivers* the cancellation
///   ([`WorkflowContext::deliver_cancellation`](crate::WorkflowContext)):
///   the root scope is cancelled, cancel decisions are emitted for in-flight
///   operations, and parked waiters are woken.
///
/// The gate also holds back recorded results that were observed *after* the
/// cancel request ([`CancelGate::blocks_result`]), so a re-execution can never
/// consume a post-cancel outcome before observing the cancellation itself.
pub struct CancelGate {
    /// History event id of `WorkflowExecutionCancelRequested`, or
    /// [`NO_CANCEL_REQUEST`] when none was recorded.
    requested_at: AtomicI64,
    /// Set when the cancellation has been delivered to the workflow (root scope
    /// cancelled and waiters woken) during this task's execution.
    delivered: AtomicBool,
}

impl CancelGate {
    /// A gate with no recorded cancel request (in-memory driver / test envs).
    pub fn none() -> Self {
        Self {
            requested_at: AtomicI64::new(NO_CANCEL_REQUEST),
            delivered: AtomicBool::new(false),
        }
    }

    /// A gate for a history whose `WorkflowExecutionCancelRequested` was
    /// recorded at `event_id`.
    pub fn requested_at(event_id: i64) -> Self {
        Self {
            requested_at: AtomicI64::new(event_id),
            delivered: AtomicBool::new(false),
        }
    }

    /// Record the cancel request's history position (engine fold path).
    pub fn set_requested_at(&self, event_id: i64) {
        // Only the first cancel request is meaningful.
        let _ = self.requested_at.compare_exchange(
            NO_CANCEL_REQUEST,
            event_id,
            Ordering::SeqCst,
            Ordering::SeqCst,
        );
    }

    /// Whether a cancel request exists (recorded in history or delivered live).
    pub fn is_requested(&self) -> bool {
        self.delivered.load(Ordering::SeqCst)
            || self.requested_at.load(Ordering::SeqCst) != NO_CANCEL_REQUEST
    }

    /// Whether the cancellation is awaiting delivery: requested (in history) but
    /// not yet delivered to the workflow.
    pub fn pending_delivery(&self) -> bool {
        !self.delivered.load(Ordering::SeqCst)
            && self.requested_at.load(Ordering::SeqCst) != NO_CANCEL_REQUEST
    }

    /// Mark the cancellation as delivered.
    pub fn mark_delivered(&self) {
        self.delivered.store(true, Ordering::SeqCst);
    }

    /// Whether the cancellation has been delivered to the workflow this task.
    pub fn is_delivered(&self) -> bool {
        self.delivered.load(Ordering::SeqCst)
    }

    /// The recorded cancel-request event id, if any.
    pub fn requested_at_event_id(&self) -> Option<i64> {
        let requested_at = self.requested_at.load(Ordering::SeqCst);
        (requested_at != NO_CANCEL_REQUEST).then_some(requested_at)
    }

    /// Whether the cancellation is visible to workflow code right now: either
    /// delivered, or the deterministic clock has reached the decision-task
    /// boundary at which the cancel request was recorded.
    pub fn visible(&self, clock: &ReplayClock) -> bool {
        if self.delivered.load(Ordering::SeqCst) {
            return true;
        }
        let requested_at = self.requested_at.load(Ordering::SeqCst);
        requested_at != NO_CANCEL_REQUEST && clock.reached(requested_at)
    }

    /// Whether a recorded result observed at `completion_event_id` must be held
    /// back because it post-dates an undelivered cancel request. Serving such a
    /// result early would let a re-execution observe a post-cancel outcome
    /// before observing the cancellation, diverging from the original
    /// interleaving.
    pub fn blocks_result(&self, completion_event_id: i64) -> bool {
        if self.delivered.load(Ordering::SeqCst) {
            return false;
        }
        let requested_at = self.requested_at.load(Ordering::SeqCst);
        requested_at != NO_CANCEL_REQUEST && completion_event_id > requested_at
    }
}

impl Default for CancelGate {
    fn default() -> Self {
        Self::none()
    }
}

/// Which cancel decision an in-flight operation emits when its scope is
/// cancelled, keyed by the operation's deterministic id.
#[derive(Debug, Clone)]
pub(crate) enum OpKind {
    /// Emits `RequestCancelActivityTask` (via the activity state machine).
    Activity { activity_id: String },
    /// Emits a worker-local `RequestCancelLocalActivity` (Go's
    /// `RequestCancelLocalActivity` → `task.cancel()`). Not a wire decision and
    /// no state machine: the worker cancels the running/pending attempt and
    /// records the resulting `CanceledError` in the local-activity marker. The
    /// paired future always uses `wait_for_cancellation = true`, so it resolves
    /// only via that completion path (never eagerly on the cancel itself), which
    /// is what keeps replay deterministic.
    LocalActivity { activity_id: String },
    /// Emits `CancelTimer` (via the timer state machine).
    Timer { timer_id: String },
    /// Emits a child-only `RequestCancelExternalWorkflowExecution` (via the
    /// child-workflow state machine, Go's `RequestCancelChildWorkflow`).
    ChildWorkflow { workflow_id: String },
}

/// Shared state of one scope-registered operation. The operation's future, its
/// manual cancel handle (when one exists) and the owning scope node all hold an
/// `Arc` to the same entry, so cancellation is observed identically whichever
/// path requested it.
pub(crate) struct OpEntry {
    kind: OpKind,
    /// How the paired future resolves after a cancel request: `false` resolves
    /// immediately with a cancelled error; `true` waits for the operation's
    /// terminal event. Timers are always `false` (Go's timer semantics).
    wait_for_cancellation: bool,
    sink: Arc<dyn CommandSink>,
    /// Whether the schedule/start command has been submitted (first poll ran).
    /// A cancel that arrives before submission suppresses the schedule command
    /// entirely and emits no cancel decision either (Go: `Created -> Completed`,
    /// net zero decisions).
    submitted: AtomicBool,
    /// Whether the operation resolved (completed, failed, or cancelled).
    done: AtomicBool,
    /// Whether cancellation has been requested (via the scope or a handle).
    canceled: AtomicBool,
    /// Waker of the task awaiting the paired future, parked while pending, so a
    /// cross-task cancel re-polls it within the same pump.
    waker: Mutex<Option<Waker>>,
}

impl OpEntry {
    pub(crate) fn new(
        kind: OpKind,
        wait_for_cancellation: bool,
        sink: Arc<dyn CommandSink>,
    ) -> Self {
        Self {
            kind,
            wait_for_cancellation,
            sink,
            submitted: AtomicBool::new(false),
            done: AtomicBool::new(false),
            canceled: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }

    /// The operation's deterministic id.
    pub(crate) fn op_id(&self) -> &str {
        match &self.kind {
            OpKind::Activity { activity_id } => activity_id,
            OpKind::LocalActivity { activity_id } => activity_id,
            OpKind::Timer { timer_id } => timer_id,
            OpKind::ChildWorkflow { workflow_id } => workflow_id,
        }
    }

    pub(crate) fn is_canceled(&self) -> bool {
        self.canceled.load(Ordering::SeqCst)
    }

    pub(crate) fn wait_for_cancellation(&self) -> bool {
        self.wait_for_cancellation
    }

    fn mark_submitted(&self) {
        self.submitted.store(true, Ordering::SeqCst);
    }

    fn mark_done(&self) {
        self.done.store(true, Ordering::SeqCst);
    }

    pub(crate) fn park_waker(&self, waker: &Waker) {
        *self.waker.lock().unwrap() = Some(waker.clone());
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }

    /// Request cancellation of this operation.
    ///
    /// Idempotent: only the first request has any effect. If the operation's
    /// schedule command was already submitted, the matching cancel decision is
    /// emitted synchronously and in order via `submit_now` (a determinism
    /// requirement — it cannot be reordered relative to surrounding decisions).
    /// If the operation was never submitted, nothing is emitted at all: its
    /// first poll fail-fasts without a schedule decision (Go's
    /// `Created -> Completed`, net zero decisions).
    pub(crate) fn request_cancel(&self) {
        if self.done.load(Ordering::SeqCst) {
            return;
        }
        if self.canceled.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.submitted.load(Ordering::SeqCst) {
            match &self.kind {
                OpKind::Activity { activity_id } => {
                    self.sink.submit_now(WorkflowCommand::RequestCancelActivity(
                        RequestCancelActivityCommand {
                            activity_id: activity_id.clone(),
                        },
                    ));
                }
                OpKind::LocalActivity { activity_id } => {
                    // Worker-local cancel of the running/pending attempt (Go's
                    // `RequestCancelLocalActivity`). Emitted via `submit_now` for
                    // the same in-order, synchronous discipline as the wire
                    // cancels, even though it drives no decision state machine.
                    self.sink
                        .submit_now(WorkflowCommand::RequestCancelLocalActivity(
                            RequestCancelLocalActivityCommand {
                                activity_id: activity_id.clone(),
                            },
                        ));
                }
                OpKind::Timer { timer_id } => {
                    self.sink
                        .submit_now(WorkflowCommand::CancelTimer(CancelTimerCommand {
                            timer_id: timer_id.clone(),
                        }));
                }
                OpKind::ChildWorkflow { workflow_id } => {
                    self.sink
                        .submit_now(WorkflowCommand::RequestCancelChildWorkflow(
                            RequestCancelChildWorkflowCommand {
                                workflow_id: workflow_id.clone(),
                            },
                        ));
                }
            }
        }
        // Wake the awaiting task so a cross-task cancel is observed within the
        // current pump rather than only on the next decision task.
        self.wake();
    }
}

/// An entry in a scope's creation-ordered registry: an operation or a nested
/// (connected) scope. Cancellation walks this list in order, recursing into
/// nested scopes — the ADR's creation-order cascade.
enum ScopeEntry {
    Op(Arc<OpEntry>),
    Child(Arc<ScopeNode>),
}

/// One node in the cancellation tree. The root node is created with the
/// workflow context; child nodes are created by
/// [`WorkflowContext::new_scope`](crate::WorkflowContext::new_scope) /
/// [`new_disconnected_scope`](crate::WorkflowContext::new_disconnected_scope).
pub(crate) struct ScopeNode {
    /// Explicitly cancelled (via `scope.cancel()`, an ancestor's cascade, or
    /// workflow-cancel delivery).
    cancelled: AtomicBool,
    /// Parent edge for visibility only (a child also observes an ancestor's
    /// cancellation that has not cascaded yet, e.g. the root's position-gated
    /// visibility). `None` for the root and for disconnected scopes.
    parent: Option<Weak<ScopeNode>>,
    /// Root-only: the cancel-request gate and the deterministic clock used for
    /// position-gated visibility of the server's cancel request.
    root_gate: Option<(Arc<CancelGate>, Arc<ReplayClock>)>,
    /// Registered operations and nested scopes, in creation order.
    entries: Mutex<Vec<ScopeEntry>>,
    /// Wakers parked by [`CancelledFuture`]s awaiting this scope's cancellation.
    waiters: Mutex<Vec<Waker>>,
}

impl ScopeNode {
    /// The root node of a workflow execution's cancellation tree.
    pub(crate) fn root(gate: Arc<CancelGate>, clock: Arc<ReplayClock>) -> Arc<Self> {
        Arc::new(Self {
            cancelled: AtomicBool::new(false),
            parent: None,
            root_gate: Some((gate, clock)),
            entries: Mutex::new(Vec::new()),
            waiters: Mutex::new(Vec::new()),
        })
    }

    /// Create a child node under `parent`. When `connected`, the child is
    /// registered in the parent's entry list (inbound cancel edge) and inherits
    /// visibility of ancestor cancellation; it is born cancelled if the parent
    /// already is. A disconnected child has neither.
    pub(crate) fn child(parent: &Arc<ScopeNode>, connected: bool) -> Arc<Self> {
        let node = Arc::new(Self {
            cancelled: AtomicBool::new(connected && parent.is_cancelled()),
            parent: connected.then(|| Arc::downgrade(parent)),
            root_gate: None,
            entries: Mutex::new(Vec::new()),
            waiters: Mutex::new(Vec::new()),
        });
        if connected {
            parent
                .entries
                .lock()
                .unwrap()
                .push(ScopeEntry::Child(node.clone()));
        }
        node
    }

    /// Register an operation created via this scope's context, in creation order.
    pub(crate) fn register_op(&self, op: Arc<OpEntry>) {
        self.entries.lock().unwrap().push(ScopeEntry::Op(op));
    }

    /// Whether this scope is cancelled: its own flag, any connected ancestor's
    /// flag, or (at the root) a position-visible server cancel request.
    pub(crate) fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst) {
            return true;
        }
        if let Some((gate, clock)) = &self.root_gate {
            if gate.visible(clock) {
                return true;
            }
        }
        if let Some(parent) = &self.parent {
            if let Some(parent) = parent.upgrade() {
                return parent.is_cancelled();
            }
        }
        false
    }

    /// Park a waker awaiting this scope's cancellation.
    ///
    /// Holds the waiters lock across the re-check so a cancel racing on another
    /// thread cannot slip between the caller's check and the registration.
    pub(crate) fn park_waiter(&self, waker: &Waker) -> bool {
        let mut waiters = self.waiters.lock().unwrap();
        if self.is_cancelled() {
            return true;
        }
        if !waiters.iter().any(|w| w.will_wake(waker)) {
            waiters.push(waker.clone());
        }
        false
    }

    /// Cancel this scope: mark it cancelled, emit cancel decisions for every
    /// in-flight operation in its subtree in creation order (recursing into
    /// nested connected scopes), and wake all cancellation waiters.
    ///
    /// Idempotent — only the first call walks the subtree. Synchronous — all
    /// decisions are emitted via `submit_now` before this returns.
    pub(crate) fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::SeqCst) {
            return;
        }
        // Snapshot the entries so cancel-decision submission runs without the
        // lock held (an op's cancel path may re-enter the sink); workflow code
        // is single-threaded per pump, so the snapshot is the creation-order
        // truth at cancellation time. Ops/scopes created after this point are
        // born cancelled / fail fast instead.
        let entries: Vec<ScopeEntry> = {
            let entries = self.entries.lock().unwrap();
            entries
                .iter()
                .map(|e| match e {
                    ScopeEntry::Op(op) => ScopeEntry::Op(op.clone()),
                    ScopeEntry::Child(node) => ScopeEntry::Child(node.clone()),
                })
                .collect()
        };
        for entry in entries {
            match entry {
                ScopeEntry::Op(op) => op.request_cancel(),
                ScopeEntry::Child(node) => node.cancel(),
            }
        }
        let waiters: Vec<Waker> = {
            let mut waiters = self.waiters.lock().unwrap();
            waiters.drain(..).collect()
        };
        for waker in waiters {
            waker.wake();
        }
    }

    /// Deliver a workflow-level cancellation (the server's
    /// `WorkflowExecutionCancelRequested`): marks the gate delivered so held-back
    /// recorded results become consumable, then cancels the root scope.
    pub(crate) fn deliver(&self) {
        if let Some((gate, _)) = &self.root_gate {
            gate.mark_delivered();
        }
        self.cancel();
    }
}

/// A cancellation scope handle returned by
/// [`WorkflowContext::new_scope`](crate::WorkflowContext::new_scope) and
/// [`new_disconnected_scope`](crate::WorkflowContext::new_disconnected_scope).
///
/// `CancelScope` derefs to [`WorkflowContext`](crate::WorkflowContext), so every workflow operation is
/// available directly on the scope; operations created through it root in this
/// scope and are cancelled by [`cancel`](Self::cancel). Clones share the same
/// scope (tokio `CancellationToken` semantics: any clone can cancel). To grant
/// scope *membership* without cancel authority, hand out a clone of the inner
/// context (`(*scope).clone()`) instead of the scope itself.
///
/// Dropping a `CancelScope` (or any operation future) never cancels anything;
/// use [`drop_guard`](Self::drop_guard) for opt-in cancel-on-drop, or the
/// [`WorkflowContext::scoped`](crate::WorkflowContext::scoped) combinator which
/// cancels leftovers on every exit path.
#[derive(Clone)]
pub struct CancelScope {
    ctx: crate::context::WorkflowContext,
}

impl CancelScope {
    pub(crate) fn new(ctx: crate::context::WorkflowContext) -> Self {
        Self { ctx }
    }

    /// Cancel this scope and its subtree.
    ///
    /// Synchronously emits cancel decisions (`RequestCancelActivityTask`,
    /// `CancelTimer`, child-workflow request-cancel) for every in-flight
    /// operation rooted in this scope, in creation order, recursing into nested
    /// scopes. In-flight operation futures resolve with the same cancelled
    /// errors manual handle-cancel produces (honoring `wait_for_cancellation`);
    /// new operations on the scope fail fast without emitting a schedule
    /// decision. Idempotent.
    pub fn cancel(&self) {
        self.ctx.scope_node().cancel();
    }

    /// An opt-in RAII guard that cancels this scope when dropped.
    ///
    /// This is the analogue of tokio's `CancellationToken::drop_guard`: plain
    /// drops never cancel, so early `?` returns leak in-flight work unless the
    /// scope is cancelled explicitly, wrapped in
    /// [`scoped`](crate::WorkflowContext::scoped), or guarded with this.
    pub fn drop_guard(&self) -> ScopeDropGuard {
        ScopeDropGuard {
            scope: self.clone(),
            disarmed: false,
        }
    }
}

impl std::ops::Deref for CancelScope {
    type Target = crate::context::WorkflowContext;

    fn deref(&self) -> &Self::Target {
        &self.ctx
    }
}

/// RAII guard returned by [`CancelScope::drop_guard`]: cancels the scope when
/// dropped, unless [`disarm`](Self::disarm)ed first.
pub struct ScopeDropGuard {
    scope: CancelScope,
    disarmed: bool,
}

impl ScopeDropGuard {
    /// Disarm the guard: dropping it no longer cancels the scope.
    pub fn disarm(mut self) {
        self.disarmed = true;
    }
}

impl Drop for ScopeDropGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.scope.cancel();
        }
    }
}

/// Future returned by [`WorkflowContext::cancelled`](crate::WorkflowContext::cancelled):
/// resolves once the context's scope is cancelled (workflow-level cancellation
/// reaches the root scope automatically). The per-scope replacement for the
/// removed `CancellationChannel`.
pub struct CancelledFuture {
    node: Arc<ScopeNode>,
}

impl CancelledFuture {
    pub(crate) fn new(node: Arc<ScopeNode>) -> Self {
        Self { node }
    }
}

impl Future for CancelledFuture {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.node.is_cancelled() {
            return Poll::Ready(());
        }
        if self.node.park_waiter(cx.waker()) {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

/// The scope-aware wrapper around an operation's command submission.
///
/// Created with the deferred schedule command; the command is only submitted on
/// first poll, and only if the operation has not been cancelled by then — a
/// cancelled-before-submission operation resolves with a cancelled error and
/// emits **no** schedule decision (the ADR's fail-fast, and Go's
/// `Created -> Completed` net-zero behavior for pre-submission cancels).
///
/// Once submitted, the underlying future is polled first on every wake, so its
/// first poll claims the recorded decision during replay (and, during replay,
/// consumes a recorded result — including a recorded cancellation). Only while
/// it stays pending does a cancellation resolve the future early (subject to
/// `wait_for_cancellation`).
/// The boxed submission future a [`CommandSink`] returns.
type SubmitFuture =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::future::DefaultWorkflowError>> + Send>>;

pub(crate) struct ScopedOpFuture {
    command: Option<WorkflowCommand>,
    inner: Option<SubmitFuture>,
    op: Arc<OpEntry>,
    node: Arc<ScopeNode>,
}

impl ScopedOpFuture {
    pub(crate) fn new(command: WorkflowCommand, op: Arc<OpEntry>, node: Arc<ScopeNode>) -> Self {
        Self {
            command: Some(command),
            inner: None,
            op,
            node,
        }
    }

    pub(crate) fn op(&self) -> &Arc<OpEntry> {
        &self.op
    }
}

impl Future for ScopedOpFuture {
    type Output = Result<Vec<u8>, crate::future::DefaultWorkflowError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;

        if this.inner.is_none() {
            // First poll. A cancellation that precedes submission — the op was
            // created on an already-cancelled scope, the scope was cancelled
            // between creation and first poll, or workflow cancellation became
            // position-visible — fails fast without a schedule decision.
            if this.op.is_canceled() || this.node.is_cancelled() {
                this.op.canceled.store(true, Ordering::SeqCst);
                this.op.mark_done();
                return Poll::Ready(Err(crate::future::WorkflowError::cancelled()));
            }
            let command = this
                .command
                .take()
                .expect("ScopedOpFuture polled after completion");
            this.op.mark_submitted();
            this.inner = Some(this.op.sink.submit(command));
        }

        let inner = this.inner.as_mut().expect("inner future present");
        match inner.as_mut().poll(cx) {
            Poll::Ready(result) => {
                this.op.mark_done();
                Poll::Ready(result)
            }
            Poll::Pending => {
                // In-flight. If the scope's cancellation became visible without
                // the cascade having reached this op yet (position-gated
                // workflow cancel observed mid-pump), request it now so the
                // cancel decision is emitted at the same deterministic point on
                // every re-execution.
                if !this.op.is_canceled() && this.node.is_cancelled() {
                    this.op.request_cancel();
                }
                if this.op.is_canceled() && !this.op.wait_for_cancellation() {
                    this.op.mark_done();
                    return Poll::Ready(Err(crate::future::WorkflowError::cancelled()));
                }
                // Park so a cross-task cancel re-polls us within the same pump.
                this.op.park_waker(cx.waker());
                Poll::Pending
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::replay_clock::ReplayClock;

    /// AC (#181): position-gated visibility is the load-bearing replay trick for
    /// cancellation determinism (ADR 0004). A cancel request recorded at event
    /// `N` stays invisible until the deterministic clock reaches the
    /// decision-task boundary at which it was recorded — pre-cancel code observes
    /// "not cancelled" on every re-execution — and becomes visible exactly at
    /// that boundary. The root scope's `is_cancelled()` flips at the same
    /// instant, not merely once `requested_at` is set.
    #[test]
    fn cancel_gate_visibility_straddles_recorded_boundary() {
        // Decision tasks started at events 3, 9, 15. The cancel request was
        // recorded at event 7, so the workflow originally observed it at the
        // boundary that follows: decision task started at event 9 (t = 2_000).
        let clock = Arc::new(ReplayClock::from_history(
            vec![(3, 1_000), (9, 2_000), (15, 3_000)],
            /* previous_started_event_id */ 15,
            0,
        ));
        let gate = Arc::new(CancelGate::requested_at(7));
        let root = ScopeNode::root(gate.clone(), clock.clone());

        // The clock sits at the first boundary (event 3 @ t = 1_000): it has not
        // yet reached boundary 9, so the event-7 cancel is invisible and the
        // root scope reports not-cancelled. A regression that made cancellation
        // visible as soon as `requested_at` was set would fail here.
        assert!(
            !gate.visible(&clock),
            "cancel invisible before its boundary"
        );
        assert!(
            !root.is_cancelled(),
            "root not cancelled before the boundary"
        );

        // Consuming an item recorded at event 7 advances the clock to boundary 9
        // (t = 2_000) — the deterministic point the workflow observed the cancel.
        clock.advance_past(7);

        assert!(
            gate.visible(&clock),
            "cancel visible once its recorded boundary is reached"
        );
        assert!(
            root.is_cancelled(),
            "root cancelled at the same boundary the cancel became visible"
        );
    }

    /// A connected child scope inherits the root's position-gated visibility
    /// through its parent edge: it observes the workflow cancellation at the same
    /// boundary, though it was never cancelled directly and holds no gate itself.
    #[test]
    fn child_scope_inherits_position_gated_root_cancel() {
        let clock = Arc::new(ReplayClock::from_history(
            vec![(3, 1_000), (9, 2_000)],
            9,
            0,
        ));
        let gate = Arc::new(CancelGate::requested_at(7));
        let root = ScopeNode::root(gate, clock.clone());
        let child = ScopeNode::child(&root, /* connected */ true);

        assert!(
            !child.is_cancelled(),
            "child not born cancelled before the boundary"
        );
        clock.advance_past(7);
        assert!(
            child.is_cancelled(),
            "child observes the root's position-gated cancel through its parent edge"
        );
    }

    /// AC (#181): held-back-then-released ordering. A recorded result observed
    /// after the cancel request is blocked while the cancellation is undelivered,
    /// and released the instant it is delivered — so a re-execution can never
    /// consume a post-cancel outcome before observing the cancellation itself. A
    /// result recorded *before* the cancel is never held back.
    #[test]
    fn cancel_gate_holds_back_post_cancel_result_until_delivered() {
        let gate = CancelGate::requested_at(7);

        assert!(
            !gate.blocks_result(5),
            "a pre-cancel result is consumed normally"
        );
        assert!(
            gate.blocks_result(12),
            "a post-cancel result is held back until the cancellation is observed"
        );

        gate.mark_delivered();

        assert!(
            !gate.blocks_result(12),
            "delivering the cancellation releases the held-back result"
        );
    }

    /// A delivered cancellation is visible immediately, regardless of the
    /// deterministic clock: delivery (at the quiesce point) is itself the
    /// observation point on every re-execution.
    #[test]
    fn delivered_cancel_is_visible_regardless_of_clock() {
        let clock = ReplayClock::from_history(vec![(3, 1_000), (9, 2_000)], 9, 0);
        let gate = CancelGate::requested_at(7);

        assert!(!gate.visible(&clock), "not yet visible by position");
        gate.mark_delivered();
        assert!(
            gate.visible(&clock),
            "a delivered cancel is visible even before its recorded boundary"
        );
    }

    /// A gate with no recorded cancel request is never visible, never holds back
    /// a result, and reports no request.
    #[test]
    fn no_cancel_request_is_never_visible_or_blocking() {
        let clock = ReplayClock::live(0);
        let gate = CancelGate::none();

        assert!(!gate.is_requested());
        assert!(!gate.visible(&clock));
        assert!(!gate.blocks_result(1_000));
        assert_eq!(gate.requested_at_event_id(), None);
    }
}
