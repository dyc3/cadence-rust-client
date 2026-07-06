//! Workflow context and core functions for authoring workflows.
//!
//! This module provides the main API for implementing workflows including
//! scheduling activities, child workflows, handling signals, and more.

use crate::commands::{
    RecordMarkerCommand, ScheduleActivityCommand, ScheduleLocalActivityCommand,
    StartChildWorkflowCommand, StartTimerCommand, WorkflowCommand,
};
use crate::local_activity::LocalActivityMarkerData;
use crabdance_core::{
    ActivityOptions, ChildWorkflowOptions, DataConverter, DataConverterExt, JsonDataConverter,
    PropagationContext, RetryPolicy, WorkflowInfo, QUERY_TYPE_OPEN_SESSIONS,
};
use futures::future::poll_fn;
use serde::Serialize;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};
use std::time::Duration;
use tracing::debug;

// Type aliases to reduce complexity
type PendingSpawnTasks = Arc<Mutex<Option<Arc<Mutex<Vec<WorkflowTask>>>>>>;
type CompletedResults = Arc<Mutex<Option<Arc<Mutex<HashMap<u64, Box<dyn Any + Send>>>>>>>;
/// Shared (with the dispatcher) registry of wakers parked on a spawned task's
/// completion, keyed by the awaited task id. `None` until a dispatcher is attached.
type JoinWakersSlot = Arc<Mutex<Option<JoinWakers>>>;
/// Shared (with the dispatcher) registry of parked condition waiters (ADR 0005),
/// re-armed by the pump at quiescence. `None` until a dispatcher is attached.
type ConditionWaitersSlot = Arc<Mutex<Option<Arc<ConditionWaiters>>>>;
/// Per-name signal queues; each payload carries the history event id it was
/// recorded at (`i64::MAX` for signals injected at runtime, e.g. by tests), so
/// consuming a signal can advance the [`ReplayClock`].
type SignalQueues = Arc<Mutex<HashMap<String, Vec<(i64, Vec<u8>)>>>>;
/// Wakers parked by a blocked [`SignalChannel::recv`], keyed by signal name. A task
/// that finds its queue empty parks its real waker here; [`WorkflowContext::add_signal`]
/// drains and wakes the matching name when a signal is delivered, so a task blocked on
/// `recv` mid-pump is re-polled within the same decision task rather than only on the
/// next one. Shared between the context and every [`SignalChannel`] it hands out.
type SignalWakers = Arc<Mutex<HashMap<String, Vec<Waker>>>>;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::cancel_scope::{
    CancelGate, CancelScope, CancelledFuture, OpEntry, OpKind, ScopeNode, ScopedOpFuture,
};
use crate::channel::{channel, Receiver, Sender};
use crate::condition::{ConditionFuture, ConditionWaiters};
use crate::dispatcher::{JoinWakers, WorkflowDispatcher, WorkflowTask};
use crate::replay_clock::ReplayClock;
use crabdance_core::ResourceContext;

/// Marker names for side effects
pub const SIDE_EFFECT_MARKER_NAME: &str = "SideEffect";
pub const MUTABLE_SIDE_EFFECT_MARKER_NAME: &str = "MutableSideEffect";
pub const VERSION_MARKER_NAME: &str = "Version";

/// Default version constant (-1) used when no version is specified
pub const DEFAULT_VERSION: i32 = -1;

/// Search-attribute key under which `get_version` records the change/version pairs,
/// matching the Go client's `CadenceChangeVersion`.
pub const CADENCE_CHANGE_VERSION_SEARCH_ATTRIBUTE: &str = "CadenceChangeVersion";

/// First-execution options for [`WorkflowContext::get_version_with_options`],
/// mirroring Go's `GetVersionOption` (`ExecuteWithVersion` / `ExecuteWithMinVersion`).
///
/// These only affect the version chosen the *first* time a changeID is seen during
/// live execution; cached and replayed versions are unaffected.
#[derive(Debug, Clone, Default)]
pub struct GetVersionOptions {
    custom_version: Option<i32>,
    use_min_version: bool,
}

impl GetVersionOptions {
    /// Force a specific version on first execution (Go's `ExecuteWithVersion`).
    pub fn execute_with_version(version: i32) -> Self {
        Self {
            custom_version: Some(version),
            use_min_version: false,
        }
    }

    /// Force `min_supported` on first execution (Go's `ExecuteWithMinVersion`).
    pub fn execute_with_min_version() -> Self {
        Self {
            custom_version: None,
            use_min_version: true,
        }
    }
}

/// Type alias for query handlers.
///
/// A handler receives the encoded query arguments and returns either the encoded
/// result or a failure reason (mirroring Go's `func([]byte) ([]byte, error)`). The
/// reason is a `String` because it is a wire/boundary value: the worker copies it
/// into a `WorkflowQueryResult.error_message` and the test environment surfaces it as
/// a [`QueryError::HandlerFailed`].
pub type QueryHandler = Box<dyn Fn(Vec<u8>) -> Result<Vec<u8>, String> + Send + Sync>;

/// Why executing a workflow query failed (Go's query error semantics).
#[derive(Debug, Clone, thiserror::Error)]
pub enum QueryError {
    /// No handler is registered for the requested query type. The message lists the
    /// known types, matching Go's "unknown queryType ... KnownQueryTypes=[...]".
    #[error("unknown queryType {query_type}. KnownQueryTypes=[{known_types}]")]
    UnknownQueryType {
        query_type: String,
        known_types: String,
    },
    /// The registered handler returned an error.
    #[error("query handler for {query_type} failed: {reason}")]
    HandlerFailed { query_type: String, reason: String },
}

/// The recorded-history seed a [`WorkflowContext`] starts from — the caches and
/// flags a decision-task replay reconstructs before workflow code runs. The worker
/// produces one from its `ReplayEngine`; the in-memory driver/testsuite use
/// [`ReplayState::empty`]. Consuming it ([`WorkflowContext::with_replay_state`]) is
/// the single deep entry point for building a seeded context, replacing nine
/// positional caches plus a handful of post-construction setters.
pub struct ReplayState {
    /// Per-name signal payloads, each with the history event id it was recorded at.
    pub signals: HashMap<String, Vec<(i64, Vec<u8>)>>,
    pub side_effect_results: HashMap<u64, Vec<u8>>,
    pub mutable_side_effects: HashMap<String, Vec<u8>>,
    pub change_versions: HashMap<String, i32>,
    /// Shared with the producing engine (an `Arc` clone), so a local activity
    /// completing mid-task is visible to both.
    pub local_activity_results: Arc<Mutex<HashMap<String, LocalActivityMarkerData>>>,
    /// The workflow-cancel gate, shared with the producing engine (an `Arc`
    /// clone): records whether/where a `WorkflowExecutionCancelRequested` was
    /// folded out of history, and whether it has been delivered to the workflow
    /// this task. See [`CancelGate`].
    pub cancel_gate: Arc<CancelGate>,
    /// The deterministic clock + replay flag, shared with the producing engine
    /// (an `Arc` clone) so both advance together as execution consumes history.
    pub clock: Arc<ReplayClock>,
}

impl ReplayState {
    /// An empty seed (no recorded history) starting a live clock at
    /// `current_time_nanos` — for in-memory runs that have no replay engine.
    pub fn empty(current_time_nanos: i64) -> Self {
        Self {
            signals: HashMap::new(),
            side_effect_results: HashMap::new(),
            mutable_side_effects: HashMap::new(),
            change_versions: HashMap::new(),
            local_activity_results: Arc::new(Mutex::new(HashMap::new())),
            cancel_gate: Arc::new(CancelGate::none()),
            clock: Arc::new(ReplayClock::live(current_time_nanos)),
        }
    }
}

/// Out-of-band view of a scheduled activity's outcome, used by observers that
/// *probe* rather than await — [`crate::session::SessionInfo::state`] watching
/// the long-running session-creation activity for worker death. Unlike a
/// genuine await (whose observation point is fixed by where the code blocks),
/// a probe proceeds when there is no outcome, so the sink must gate visibility
/// by the workflow's deterministic clock: an outcome only becomes `Ready` once
/// virtual time reaches the history position where it was recorded, keeping
/// re-executions identical to the original.
#[derive(Debug)]
pub enum ActivityWatchState {
    /// This sink cannot observe activity outcomes out-of-band (in-memory
    /// driver / test sinks); the caller should fall back to its own mechanism.
    Unsupported,
    /// No outcome is visible yet at the workflow's current virtual time.
    Pending,
    /// The activity resolved and virtual time has reached its outcome.
    Ready(Result<Vec<u8>, DefaultWorkflowError>),
}

/// Trait for handling workflow commands (implemented by worker)
pub trait CommandSink: Send + Sync {
    fn submit(
        &self,
        command: WorkflowCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>>;

    /// Observe a scheduled activity's outcome out-of-band (see
    /// [`ActivityWatchState`]). The default sink cannot.
    fn watch_activity(&self, _activity_id: &str) -> ActivityWatchState {
        ActivityWatchState::Unsupported
    }

    /// Submit a fire-and-forget command synchronously and in order, without yielding
    /// to the async runtime.
    ///
    /// This exists for markers recorded from *synchronous* workflow APIs such as
    /// [`WorkflowContext::get_version`], where spawning a detached `tokio` task would
    /// escape the deterministic dispatcher (the marker could be recorded out of order,
    /// late, or not at all — a replay-corrupting bug). Marker submissions resolve
    /// immediately, so the default implementation drives the returned future with a
    /// single no-op poll, recording the command in place before returning.
    fn submit_now(&self, command: WorkflowCommand) {
        let mut future = self.submit(command);
        let waker = futures::task::noop_waker();
        let mut cx = std::task::Context::from_waker(&waker);
        // Markers complete on the first poll; we deliberately do not loop, since a
        // Pending result would mean a non-marker (genuinely async) command was routed
        // through the synchronous path.
        let _ = future.as_mut().poll(&mut cx);
    }
}

/// No-op command sink for testing/initialization
struct NoopCommandSink;
impl CommandSink for NoopCommandSink {
    fn submit(
        &self,
        _command: WorkflowCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>> {
        Box::pin(async { Err(WorkflowError::message("No command sink configured")) })
    }
}

/// Workflow context for executing workflow logic
#[derive(Clone)]
pub struct WorkflowContext {
    workflow_info: WorkflowInfo,
    command_sink: Arc<dyn CommandSink>,
    sequence: Arc<AtomicU64>,
    signals: SignalQueues,
    // Wakers parked by blocked `SignalChannel::recv`s, keyed by signal name. Woken by
    // `add_signal` so a task blocked on `recv` is re-polled when a signal is delivered
    // mid-pump (not just on the next decision task).
    signal_wakers: SignalWakers,
    query_handlers: Arc<Mutex<HashMap<String, QueryHandler>>>,
    // This context's node in the cancellation tree (ADR 0004). The root context
    // holds the root node; contexts produced by `new_scope` /
    // `new_disconnected_scope` hold child nodes. Operations register in the
    // node of the context that created them.
    scope: Arc<ScopeNode>,
    // Side effect result caches for replay
    side_effect_results: Arc<Mutex<HashMap<u64, Vec<u8>>>>,
    mutable_side_effects: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    // When false (default), workflow logs are suppressed during replay (Go's
    // EnableLoggingInReplay). The worker sets this from its options.
    log_in_replay: Arc<AtomicBool>,
    // Deterministic clock + replay flag, shared with the worker's replay engine.
    clock: Arc<ReplayClock>,
    // Version markers cache for workflow versioning
    change_versions: Arc<Mutex<HashMap<String, i32>>>,
    // Search attributes, seeded from WorkflowInfo and updated by upsert_search_attributes.
    search_attributes: Arc<Mutex<HashMap<String, Vec<u8>>>>,
    // Cron: result of the previous run, if this workflow was started by a cron schedule.
    last_completion_result: Arc<Mutex<Option<Vec<u8>>>>,
    // Propagated trace context / baggage, extracted from the workflow's start header by
    // the worker (see ContextPropagator). Available to workflow code and injectable into
    // outbound activity/child headers.
    propagation_context: Arc<Mutex<PropagationContext>>,
    // The most recently created session (see the `session` module), exposed via
    // `get_session_info`.
    current_session: Arc<Mutex<Option<crate::session::SessionInfo>>>,
    // Every session created in this workflow and not yet completed/failed, keyed
    // by session id (Go's `openSessions` map on the workflow environment,
    // maintained by `AddSession`/`RemoveSession`). Served by the built-in
    // `__open_sessions` query registered in `with_replay_state`.
    open_sessions: Arc<Mutex<HashMap<String, crate::session::SessionInfo>>>,
    // History size accounting for the current decision task (set by the worker).
    history_count: Arc<AtomicU64>,
    total_history_bytes: Arc<AtomicU64>,
    // Local activity results cache for replay
    local_activity_results: Arc<Mutex<HashMap<String, LocalActivityMarkerData>>>,
    // Dispatcher for managing spawned tasks
    dispatcher: Arc<Mutex<Option<Arc<Mutex<WorkflowDispatcher>>>>>,
    // Pending tasks queue (shared with dispatcher for lock-free spawning)
    pending_spawn_tasks: PendingSpawnTasks,
    // Completed results (shared with dispatcher for lock-free join)
    completed_results: CompletedResults,
    // Join wakers (shared with dispatcher) so a JoinHandle can park its waker on the
    // awaited task's completion and be re-polled precisely when that task finishes.
    join_wakers: JoinWakersSlot,
    // Condition waiters (shared with dispatcher) so `await_condition` futures can
    // register waiters the pump re-arms at quiescence (ADR 0005).
    condition_waiters: ConditionWaitersSlot,
    // Task sequence counter
    task_sequence: Arc<AtomicU64>,
    // Channel sequence counter
    channel_sequence: Arc<AtomicU64>,
    resources: Option<Arc<dyn Any + Send + Sync>>,
    // Configured payload converter (the worker injects its own; defaults to JSON)
    converter: Arc<dyn DataConverter>,
}

/// Build the initial search-attribute cache from a workflow's `WorkflowInfo`.
fn seed_search_attributes(workflow_info: &WorkflowInfo) -> HashMap<String, Vec<u8>> {
    workflow_info.search_attributes.clone().unwrap_or_default()
}

impl WorkflowContext {
    pub fn new(workflow_info: WorkflowInfo) -> Self {
        let start_time_nanos = workflow_info.start_time.timestamp_nanos_opt().unwrap_or(0);
        Self::with_replay_state(
            workflow_info,
            Arc::new(NoopCommandSink),
            ReplayState::empty(start_time_nanos),
            None,
        )
    }

    /// Build a context seeded from a [`ReplayState`] — the single deep constructor.
    /// It wraps the seed's caches into the context's shared cells and applies the
    /// replay flags and deterministic clock, so callers state the seed, not the
    /// wiring. The `ReplayState`'s plain maps are wrapped here exactly once (no
    /// per-call-site repackaging).
    pub fn with_replay_state(
        workflow_info: WorkflowInfo,
        sink: Arc<dyn CommandSink>,
        state: ReplayState,
        resources: Option<Arc<dyn Any + Send + Sync>>,
    ) -> Self {
        let search_attributes = seed_search_attributes(&workflow_info);

        // The open-sessions registry and its built-in `__open_sessions` query
        // handler (Go answers this query type from the workflow environment's
        // `openSessions` map before consulting user handlers). The handler
        // prunes sessions that are no longer open — observing a session's state
        // also polls its retained creation future, so a session whose worker
        // died since the last decision shows up failed and is dropped, matching
        // Go's `RemoveSession` in the creation-future watcher.
        let open_sessions: Arc<Mutex<HashMap<String, crate::session::SessionInfo>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let query_handlers: Arc<Mutex<HashMap<String, QueryHandler>>> =
            Arc::new(Mutex::new(HashMap::new()));
        {
            let open_sessions = open_sessions.clone();
            query_handlers.lock().unwrap().insert(
                QUERY_TYPE_OPEN_SESSIONS.to_string(),
                Box::new(move |_args| {
                    let mut sessions = open_sessions.lock().unwrap();
                    sessions.retain(|_, s| s.state() == crate::session::SessionState::Open);
                    let mut infos: Vec<crate::session::OpenSessionInfo> = sessions
                        .values()
                        .map(crate::session::OpenSessionInfo::from)
                        .collect();
                    // Stable output: Go iterates a map (unordered); sort here so
                    // repeated queries answer identically.
                    infos.sort_by(|a, b| a.session_id.cmp(&b.session_id));
                    serde_json::to_vec(&infos).map_err(|e| format!("encode open sessions: {e}"))
                }),
            );
        }

        Self {
            workflow_info,
            command_sink: sink,
            sequence: Arc::new(AtomicU64::new(0)),
            signals: Arc::new(Mutex::new(state.signals)),
            signal_wakers: Arc::new(Mutex::new(HashMap::new())),
            query_handlers,
            scope: ScopeNode::root(state.cancel_gate, state.clock.clone()),
            side_effect_results: Arc::new(Mutex::new(state.side_effect_results)),
            mutable_side_effects: Arc::new(Mutex::new(state.mutable_side_effects)),
            log_in_replay: Arc::new(AtomicBool::new(false)),
            clock: state.clock,
            change_versions: Arc::new(Mutex::new(state.change_versions)),
            search_attributes: Arc::new(Mutex::new(search_attributes)),
            last_completion_result: Arc::new(Mutex::new(None)),
            propagation_context: Arc::new(Mutex::new(PropagationContext::new())),
            current_session: Arc::new(Mutex::new(None)),
            open_sessions,
            history_count: Arc::new(AtomicU64::new(0)),
            total_history_bytes: Arc::new(AtomicU64::new(0)),
            local_activity_results: state.local_activity_results,
            dispatcher: Arc::new(Mutex::new(None)),
            pending_spawn_tasks: Arc::new(Mutex::new(None)),
            completed_results: Arc::new(Mutex::new(None)),
            join_wakers: Arc::new(Mutex::new(None)),
            condition_waiters: Arc::new(Mutex::new(None)),
            // Start task_sequence at 1 because root workflow task is ID 0
            task_sequence: Arc::new(AtomicU64::new(1)),
            channel_sequence: Arc::new(AtomicU64::new(0)),
            resources,
            converter: Arc::new(JsonDataConverter),
        }
    }

    /// A handle to the shared query-handler registry — the worker reads it after the
    /// workflow runs to dispatch queries.
    pub fn query_handlers_handle(&self) -> Arc<Mutex<HashMap<String, QueryHandler>>> {
        self.query_handlers.clone()
    }

    pub fn with_resources(mut self, resources: Option<Arc<dyn Any + Send + Sync>>) -> Self {
        self.resources = resources;
        self
    }

    /// Inject the configured payload converter (the worker calls this to thread
    /// its `DataConverter` into workflow code; defaults to JSON otherwise).
    pub fn with_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.converter = converter;
        self
    }

    /// Borrow the configured payload converter.
    pub fn converter(&self) -> &dyn DataConverter {
        self.converter.as_ref()
    }

    /// Clone the configured payload converter. Used by the `#[workflow]` /
    /// `call_activity!` macros to encode/decode payloads through the seam.
    pub fn converter_arc(&self) -> Arc<dyn DataConverter> {
        self.converter.clone()
    }

    /// Set replay mode
    pub fn set_replay_mode(&self, is_replay: bool) {
        self.clock.set_replay(is_replay);
    }

    /// Set current workflow time (from deterministic source)
    pub fn set_current_time_nanos(&self, time_nanos: i64) {
        self.clock.set_time(time_nanos);
    }

    /// Set side effect results cache (used during replay)
    pub fn set_side_effect_results(&self, results: HashMap<u64, Vec<u8>>) {
        let mut cache = self.side_effect_results.lock().unwrap();
        *cache = results;
    }

    /// Set mutable side effects cache (used during replay)
    pub fn set_mutable_side_effects(&self, effects: HashMap<String, Vec<u8>>) {
        let mut cache = self.mutable_side_effects.lock().unwrap();
        *cache = effects;
    }

    /// Set change versions cache (used during replay)
    pub fn set_change_versions(&self, versions: HashMap<String, i32>) {
        let mut cache = self.change_versions.lock().unwrap();
        *cache = versions;
    }

    /// Set local activity results cache (used during replay)
    pub fn set_local_activity_results(&self, results: HashMap<String, LocalActivityMarkerData>) {
        let mut cache = self.local_activity_results.lock().unwrap();
        *cache = results;
    }

    fn next_id(&self) -> String {
        let seq = self.sequence.fetch_add(1, Ordering::SeqCst);
        format!("{}", seq)
    }

    /// Get the next sequence ID as u64 (for side effects).
    ///
    /// Stored as u64, but Go's side-effect marker carries an `int32`
    /// `sideEffectID`, so `encode_side_effect_details` rejects ids above
    /// `i32::MAX` with a deterministic error (#130).
    fn next_sequence_id(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::SeqCst)
    }

    /// Get workflow information
    pub fn workflow_info(&self) -> &WorkflowInfo {
        &self.workflow_info
    }

    /// Register an operation in this context's cancellation scope and wrap its
    /// schedule command in the scope-aware future (submits lazily on first poll;
    /// fails fast without a schedule decision when the scope is cancelled).
    fn scoped_op(
        &self,
        kind: OpKind,
        wait_for_cancellation: bool,
        command: WorkflowCommand,
    ) -> ScopedOpFuture {
        let op = Arc::new(OpEntry::new(
            kind,
            wait_for_cancellation,
            self.command_sink.clone(),
        ));
        self.scope.register_op(op.clone());
        ScopedOpFuture::new(command, op, self.scope.clone())
    }

    /// Execute an activity
    ///
    /// You probably want to use the [`crabdance_macros::call_activity`] macro instead of calling this directly, as it saves a lot of boilerplate around serialization and type safety.
    ///
    /// The activity id is drawn from the deterministic sequence when this is
    /// *called*, not when the returned future is first polled, so id assignment
    /// stays stable under racing combinators like `tokio::select!` (see
    /// [`WorkflowContext::sleep`]). The schedule decision is still only
    /// submitted when the future is polled.
    ///
    /// The activity roots in this context's cancellation scope: cancelling the
    /// scope emits `RequestCancelActivityTask` for it (honoring
    /// [`ActivityOptions::wait_for_cancellation`]), and executing on an
    /// already-cancelled scope fails fast with [`WorkflowError::Cancelled`]
    /// without emitting a schedule decision.
    pub fn execute_activity(
        &self,
        activity_type: &str,
        args: Option<Vec<u8>>,
        options: ActivityOptions,
    ) -> impl Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static {
        let activity_id = self.next_id();
        let wait_for_cancellation = options.wait_for_cancellation;
        let command = WorkflowCommand::ScheduleActivity(ScheduleActivityCommand {
            activity_id: activity_id.clone(),
            activity_type: activity_type.to_string(),
            args,
            options,
        });
        self.scoped_op(
            OpKind::Activity { activity_id },
            wait_for_cancellation,
            command,
        )
    }

    /// Execute an activity, returning a [`CancellableActivity`] that can be cancelled
    /// from workflow code (Go's `RequestCancelActivity` via a cancellable context).
    ///
    /// Awaiting the returned [`CancellableActivity`] resolves to the activity result,
    /// exactly like [`execute_activity`](Self::execute_activity). To cancel, take an
    /// [`ActivityCancelHandle`] with [`CancellableActivity::cancel_handle`] *before*
    /// awaiting (awaiting consumes the activity) and call
    /// [`ActivityCancelHandle::cancel`] from another `select!` branch or task. Cancelling
    /// a running activity submits a `RequestCancelActivityTask` decision (Go's activity
    /// cancel semantics).
    ///
    /// [`ActivityOptions::wait_for_cancellation`] controls how the future resolves after
    /// a cancel request: when `false` (the default) it resolves immediately with
    /// [`WorkflowError::Cancelled`]; when `true` it resolves only once the activity's
    /// terminal event (`ActivityTaskCanceled`, or a racing completion/failure) arrives.
    ///
    /// Like [`execute_activity`](Self::execute_activity), the activity id is drawn from
    /// the deterministic sequence when this is *called*, not when the future is first
    /// polled, so id assignment stays stable under racing combinators during replay.
    pub fn execute_activity_cancellable(
        &self,
        activity_type: &str,
        args: Option<Vec<u8>>,
        options: ActivityOptions,
    ) -> CancellableActivity {
        let activity_id = self.next_id();
        let wait_for_cancellation = options.wait_for_cancellation;
        let command = WorkflowCommand::ScheduleActivity(ScheduleActivityCommand {
            activity_id: activity_id.clone(),
            activity_type: activity_type.to_string(),
            args,
            options,
        });
        let future = self.scoped_op(
            OpKind::Activity { activity_id },
            wait_for_cancellation,
            command,
        );
        let handle = ActivityCancelHandle {
            op: future.op().clone(),
        };
        CancellableActivity { future, handle }
    }

    /// Execute a local activity (executed synchronously in workflow thread)
    ///
    /// The activity id is drawn from the deterministic sequence at call time
    /// (see [`WorkflowContext::sleep`]); the replay-cache lookup or schedule
    /// decision happens only when the returned future is polled.
    pub fn execute_local_activity(
        &self,
        activity_type: &str,
        args: Option<Vec<u8>>,
        options: LocalActivityOptions,
    ) -> impl Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static {
        let activity_id = self.next_id();
        let activity_type = activity_type.to_string();
        let clock = self.clock.clone();
        let local_activity_results = self.local_activity_results.clone();
        let scope = self.scope.clone();
        // Register the operation in this context's cancellation scope at CALL time
        // (creation order drives the cancel cascade, exactly like activities /
        // timers / children). Local activities honor Go's cancel semantics: the
        // cancelled attempt completes with a `CanceledError` recorded in its
        // marker, and the future resolves from that completion — never eagerly on
        // the cancel — so `wait_for_cancellation = true`. `RequestCancelLocalActivity`
        // is worker-local (no wire decision), but the OpEntry plumbing is identical.
        let op = Arc::new(OpEntry::new(
            OpKind::LocalActivity {
                activity_id: activity_id.clone(),
            },
            true,
            self.command_sink.clone(),
        ));
        self.scope.register_op(op.clone());
        async move {
            // Fail fast on a cancelled scope before consulting the replay cache
            // or scheduling: cancellation state is deterministic, so a run that
            // fail-fasts here recorded no marker in history either. This mirrors
            // `ScopedOpFuture`'s pre-submission fail-fast (Go's `Created ->
            // Completed`, net-zero decisions) and deliberately emits nothing.
            if scope.is_cancelled() {
                return Err(WorkflowError::cancelled());
            }
            // During replay, resolve from the recorded marker when one exists.
            if clock.is_replay() {
                let marker_data = {
                    let cache = local_activity_results.lock().unwrap();
                    cache.get(&activity_id).cloned()
                };
                if let Some(marker_data) = marker_data {
                    // A recorded marker resolves on the poll *after* the first,
                    // never the first itself: in the original execution no marker
                    // can precede the local activity's own scheduling, so sibling
                    // branches racing in the same pass (`workflow_select!` arms)
                    // were polled — and submitted their decisions — before any
                    // result resolved the race (issue #65; see
                    // `crate::future::yield_once`).
                    crate::future::yield_once().await;
                    // The marker's completion time is when the workflow originally
                    // observed this result (Go advances replay time from local
                    // activity markers too).
                    clock.advance_time(marker_data.replay_time.timestamp_nanos_opt().unwrap_or(0));
                    return crate::local_activity::marker_data_to_result(marker_data);
                }
                // No recorded marker for this local activity yet. Unlike side
                // effects, a missing local-activity marker is NOT non-determinism:
                // it happens when the activity was still running as the previous
                // decision task heartbeated (issue #56) — its marker has not been
                // written to history. Fall through to schedule it, matching Go,
                // which re-attaches the in-flight execution (laResultCh) or re-runs
                // the activity rather than failing the workflow.
            }

            // Execution mode - schedule local activity through the scope-aware
            // future so an in-flight local activity is interrupted only via the
            // completion path when its scope is cancelled (`wait_for_cancellation
            // = true`): the cancel request submits `RequestCancelLocalActivity`,
            // the worker records a cancelled marker, and this future resolves from
            // that marker — never eagerly, keeping replay deterministic.
            let command = WorkflowCommand::ScheduleLocalActivity(ScheduleLocalActivityCommand {
                activity_id,
                activity_type,
                args,
                options,
            });
            ScopedOpFuture::new(command, op, scope).await
        }
    }

    /// Execute a child workflow
    ///
    /// When no explicit `workflow_id` is set in `options`, the id is drawn from
    /// the deterministic sequence at call time (see [`WorkflowContext::sleep`]);
    /// an explicit id consumes no sequence number. The start decision is only
    /// submitted when the returned future is polled.
    ///
    /// The child roots in this context's cancellation scope: cancelling the
    /// scope requests cancellation of the child (honoring
    /// [`ChildWorkflowOptions::wait_for_cancellation`] and Go's v0.18.4
    /// pre-start race semantics), and starting on an already-cancelled scope
    /// fails fast without emitting a start decision.
    pub fn execute_child_workflow(
        &self,
        workflow_type: &str,
        args: Option<Vec<u8>>,
        options: ChildWorkflowOptions,
    ) -> impl Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static {
        let workflow_id = if options.workflow_id.is_empty() {
            self.next_id()
        } else {
            options.workflow_id.clone()
        };
        let wait_for_cancellation = options.wait_for_cancellation;

        let command = WorkflowCommand::StartChildWorkflow(StartChildWorkflowCommand {
            workflow_id: workflow_id.clone(),
            workflow_type: workflow_type.to_string(),
            args,
            options,
        });
        self.scoped_op(
            OpKind::ChildWorkflow { workflow_id },
            wait_for_cancellation,
            command,
        )
    }

    /// Execute a child workflow, returning a [`CancellableChildWorkflow`] that can
    /// be cancelled from workflow code (completing the #62/#63 handle symmetry
    /// for children; Go's `RequestCancelChildWorkflow` via a cancellable context).
    ///
    /// Awaiting the returned [`CancellableChildWorkflow`] resolves to the child's
    /// result, exactly like [`execute_child_workflow`](Self::execute_child_workflow).
    /// To cancel, take a [`ChildWorkflowCancelHandle`] with
    /// [`CancellableChildWorkflow::cancel_handle`] *before* awaiting (awaiting
    /// consumes the child) and call [`ChildWorkflowCancelHandle::cancel`] from
    /// another `select!` branch or task. Cancelling a started child submits a
    /// child-only `RequestCancelExternalWorkflowExecution` decision; a child
    /// cancelled between its start decision and its started event follows Go's
    /// v0.18.4 hold-and-forward behavior.
    ///
    /// [`ChildWorkflowOptions::wait_for_cancellation`] controls how the future
    /// resolves after a cancel request: when `false` (the default) it resolves
    /// immediately with [`WorkflowError::Cancelled`]; when `true` it resolves
    /// only once the child's terminal event arrives.
    pub fn execute_child_workflow_cancellable(
        &self,
        workflow_type: &str,
        args: Option<Vec<u8>>,
        options: ChildWorkflowOptions,
    ) -> CancellableChildWorkflow {
        let workflow_id = if options.workflow_id.is_empty() {
            self.next_id()
        } else {
            options.workflow_id.clone()
        };
        let wait_for_cancellation = options.wait_for_cancellation;

        let command = WorkflowCommand::StartChildWorkflow(StartChildWorkflowCommand {
            workflow_id: workflow_id.clone(),
            workflow_type: workflow_type.to_string(),
            args,
            options,
        });
        let future = self.scoped_op(
            OpKind::ChildWorkflow { workflow_id },
            wait_for_cancellation,
            command,
        );
        let handle = ChildWorkflowCancelHandle {
            op: future.op().clone(),
        };
        CancellableChildWorkflow { future, handle }
    }

    /// Get a signal channel for receiving signals
    pub fn get_signal_channel(&self, signal_name: &str) -> SignalChannel {
        SignalChannel::new(
            signal_name,
            self.signals.clone(),
            self.signal_wakers.clone(),
            self.clock.clone(),
        )
    }

    /// Deliver a signal to the workflow (used by the worker on signal events and by the
    /// test environment to inject signals before a run). A runtime-injected signal has
    /// no history position, so it is tagged `i64::MAX` — consuming it is always live.
    pub fn add_signal(&self, signal_name: &str, payload: Vec<u8>) {
        self.signals
            .lock()
            .unwrap()
            .entry(signal_name.to_string())
            .or_default()
            .push((i64::MAX, payload));
        // Wake any `recv` parked on this signal name so a task blocked on it is
        // re-polled within the current pump (see `SignalWakers`). This is load-bearing
        // under the poll-on-wake dispatcher: without it, a signal delivered to an
        // already-blocked task would not be observed until the next decision task.
        if let Some(wakers) = self.signal_wakers.lock().unwrap().remove(signal_name) {
            for waker in wakers {
                waker.wake();
            }
        }
    }

    /// Signal an external workflow
    ///
    /// The signal id is drawn from the deterministic sequence at call time (see
    /// [`WorkflowContext::sleep`]); the decision is only submitted when the
    /// returned future is polled.
    pub fn signal_external_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        signal_name: &str,
        args: Option<Vec<u8>>,
    ) -> impl Future<Output = Result<(), DefaultWorkflowError>> + Send + 'static {
        let command = WorkflowCommand::SignalExternalWorkflow(
            crate::commands::SignalExternalWorkflowCommand {
                signal_id: self.next_id(),
                domain: None, // TODO: support domain
                workflow_id: workflow_id.to_string(),
                run_id: run_id.map(|s| s.to_string()),
                signal_name: signal_name.to_string(),
                args,
                child_workflow_only: false,
            },
        );
        let sink = self.command_sink.clone();
        async move {
            let _ = sink.submit(command).await?;
            Ok(())
        }
    }

    /// Request cancellation of an external workflow
    ///
    /// The cancellation id is drawn from the deterministic sequence at call time
    /// (see [`WorkflowContext::sleep`]); the decision is only submitted when the
    /// returned future is polled.
    pub fn request_cancel_external_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
    ) -> impl Future<Output = Result<(), DefaultWorkflowError>> + Send + 'static {
        let command = WorkflowCommand::RequestCancelExternalWorkflow(
            crate::commands::RequestCancelExternalWorkflowCommand {
                cancellation_id: self.next_id(),
                domain: None, // TODO: support domain
                workflow_id: workflow_id.to_string(),
                run_id: run_id.map(|s| s.to_string()),
                child_workflow_only: false,
            },
        );
        let sink = self.command_sink.clone();
        async move {
            let _ = sink.submit(command).await?;
            Ok(())
        }
    }

    /// Execute a side effect (non-deterministic operation)
    ///
    /// Side effects are operations that are not deterministic and should only be
    /// executed once. The result is cached in workflow history and replayed
    /// during workflow replay to ensure determinism.
    ///
    /// # Example
    /// ```rust,ignore
    /// let uuid = ctx.side_effect(|| uuid::Uuid::new_v4().to_string()).await;
    /// ```
    ///
    /// The side-effect id is drawn from the deterministic sequence at call time
    /// (see [`WorkflowContext::sleep`]); `f` only runs — and the marker is only
    /// recorded — when the returned future is polled.
    pub fn side_effect<F, R>(&self, f: F) -> impl Future<Output = R> + Send + 'static
    where
        F: FnOnce() -> R + Send + 'static,
        R: Serialize + serde::de::DeserializeOwned + Send + 'static,
    {
        use crate::side_effect_serialization::encode_side_effect_details;

        let side_effect_id = self.next_sequence_id();
        let clock = self.clock.clone();
        let side_effect_results = self.side_effect_results.clone();
        let sink = self.command_sink.clone();
        let converter = self.converter_arc();
        async move {
            // Check if we're in replay mode
            let is_replay = clock.is_replay();

            if is_replay {
                // During replay: retrieve cached result
                let cache = side_effect_results.lock().unwrap();
                if let Some(encoded_result) = cache.get(&side_effect_id) {
                    // Deserialize result via the configured converter.
                    let result: R = match converter.decode(encoded_result) {
                        Ok(r) => r,
                        Err(e) => {
                            panic!(
                                "Failed to deserialize side effect result for id={}: {}",
                                side_effect_id, e
                            );
                        }
                    };
                    return result;
                } else {
                    panic!(
                        "Side effect id={} not found during replay. This indicates non-deterministic workflow code.",
                        side_effect_id
                    );
                }
            }

            // During execution: run the side effect
            let result = f();

            // Serialize result via the configured converter (Go-compatible
            // framing from #51). Go's SideEffect likewise panics on encode error.
            let encoded_result = match converter.encode(&result) {
                Ok(bytes) => bytes,
                Err(e) => {
                    panic!(
                        "Failed to serialize side effect result for id={}: {}",
                        side_effect_id, e
                    );
                }
            };

            // Encode (side_effect_id, result) for the marker through the
            // configured converter's multi-value framing (#130), matching Go's
            // `encodeArgs(dc, ...)`. Go's SideEffect likewise fails the decision
            // on an encode error; beyond a converter bug this only fires when
            // the deterministic sequence id exceeds Go's int32 sideEffectID
            // range — the panic is deterministic, so replay fails the same way.
            let details = match encode_side_effect_details(
                converter.as_ref(),
                side_effect_id,
                &encoded_result,
            ) {
                Ok(bytes) => bytes,
                Err(e) => panic!(
                    "Failed to encode side effect marker details for id={}: {}",
                    side_effect_id, e
                ),
            };

            // Record marker in history
            let command = RecordMarkerCommand {
                marker_name: SIDE_EFFECT_MARKER_NAME.to_string(),
                details,
                header: None,
            };

            // Store in cache for potential future use
            {
                let mut cache = side_effect_results.lock().unwrap();
                cache.insert(side_effect_id, encoded_result);
            }

            // Send command to record marker
            let _ = sink.submit(WorkflowCommand::RecordMarker(command)).await;

            result
        }
    }

    /// Execute a mutable side effect (cached side effect with value comparison)
    ///
    /// Mutable side effects are similar to side effects but allow the value to change
    /// over time. A new marker is only recorded when the value actually changes.
    /// During replay, the cached value is returned.
    ///
    /// # Example
    /// ```rust,ignore
    /// let counter = ctx.mutable_side_effect("counter", || 0u32, None).await;
    /// ```
    ///
    /// Unlike [`WorkflowContext::side_effect`], no deterministic sequence number
    /// is drawn: the marker is keyed by the caller-supplied `id`, so poll-order-
    /// dependent combinators cannot shift id assignment and this can safely stay
    /// an `async fn`.
    /// Encode a mutable-side-effect value through the configured [`DataConverter`]
    /// (Go-compatible framing from #51). Matching Go's `encodeValue`, a
    /// serialization failure is a workflow authoring error and panics with a
    /// descriptive message rather than an opaque `unwrap`.
    fn encode_side_effect_value<R: Serialize>(&self, id: &str, value: &R) -> Vec<u8> {
        match self.converter().encode(value) {
            Ok(bytes) => bytes,
            Err(e) => panic!("Failed to serialize mutable side effect value for id='{id}': {e}"),
        }
    }

    pub async fn mutable_side_effect<F, R, Eq>(&self, id: &str, f: F, equals: Option<Eq>) -> R
    where
        F: FnOnce() -> R,
        R: Serialize + serde::de::DeserializeOwned + Clone,
        Eq: Fn(&R, &R) -> bool,
    {
        use crate::side_effect_serialization::encode_mutable_side_effect_details;

        let is_replay = self.clock.is_replay();

        // Check cache for existing result
        let cached_result = {
            let cache = self.mutable_side_effects.lock().unwrap();
            cache.get(id).cloned()
        };

        if let Some(encoded_result) = cached_result {
            let cached_value: R = self
                .converter()
                .decode(&encoded_result)
                .expect("Failed to deserialize mutable side effect result");

            if is_replay {
                // During replay: just return cached value
                return cached_value;
            }

            // During execution: check if value changed
            let new_value = f();

            let is_equal = if let Some(eq_fn) = equals {
                eq_fn(&cached_value, &new_value)
            } else {
                // Default comparison using serialization
                let new_encoded = self.encode_side_effect_value(id, &new_value);
                encoded_result == new_encoded
            };

            if is_equal {
                // Value unchanged, don't record new marker
                return cached_value;
            }

            // Value changed, record new marker and update cache
            let new_encoded = self.encode_side_effect_value(id, &new_value);

            let details = match encode_mutable_side_effect_details(
                self.converter(),
                id,
                &new_encoded,
            ) {
                Ok(bytes) => bytes,
                Err(e) => {
                    panic!("Failed to encode mutable side effect marker details for id='{id}': {e}")
                }
            };
            let command = RecordMarkerCommand {
                marker_name: MUTABLE_SIDE_EFFECT_MARKER_NAME.to_string(),
                details,
                header: None,
            };

            // Update cache
            {
                let mut cache = self.mutable_side_effects.lock().unwrap();
                cache.insert(id.to_string(), new_encoded);
            }

            // Send command to record marker
            let _ = self
                .command_sink
                .submit(WorkflowCommand::RecordMarker(command))
                .await;

            return new_value;
        }

        if is_replay {
            panic!(
                "Mutable side effect id='{}' not found during replay. This indicates non-deterministic workflow code.",
                id
            );
        }

        // First execution: record initial value
        let result = f();
        let encoded_result = self.encode_side_effect_value(id, &result);
        let details =
            match encode_mutable_side_effect_details(self.converter(), id, &encoded_result) {
                Ok(bytes) => bytes,
                Err(e) => {
                    panic!("Failed to encode mutable side effect marker details for id='{id}': {e}")
                }
            };

        let command = RecordMarkerCommand {
            marker_name: MUTABLE_SIDE_EFFECT_MARKER_NAME.to_string(),
            details,
            header: None,
        };

        // Update cache
        {
            let mut cache = self.mutable_side_effects.lock().unwrap();
            cache.insert(id.to_string(), encoded_result);
        }

        // Send command to record marker
        let _ = self
            .command_sink
            .submit(WorkflowCommand::RecordMarker(command))
            .await;

        result
    }

    /// Get version for backwards-compatible workflow changes
    ///
    /// This function implements workflow versioning to allow safe, backwards-compatible
    /// changes to workflow definitions. It returns a version number that determines
    /// which code path to execute.
    ///
    /// # Arguments
    /// * `change_id` - Unique identifier for this versioning change (e.g., "add-new-step-v2")
    /// * `min_supported` - Minimum version supported by current code
    /// * `max_supported` - Maximum version supported by current code
    ///
    /// # Behavior
    /// - On first execution: Returns `max_supported` (or DEFAULT_VERSION if in replay)
    /// - On replay: Returns cached version from history
    /// - Version is validated against [min_supported, max_supported] range
    /// - DEFAULT_VERSION (-1) is never recorded as a marker
    /// - Version is stable for the entire workflow execution per changeID
    ///
    /// # Panics
    /// Panics if:
    /// - Version is less than min_supported (code removed support)
    /// - Version is greater than max_supported (workflow history too new)
    ///
    /// # Example
    /// ```rust,ignore
    /// let version = ctx.get_version("add-approval-step", DEFAULT_VERSION, 2);
    /// if version >= 1 {
    ///     // New code path with approval step
    ///     ctx.execute_activity("approval", ...).await?;
    /// }
    /// // Original code continues...
    /// ```
    pub fn get_version(&self, change_id: &str, min_supported: i32, max_supported: i32) -> i32 {
        self.get_version_with_options(
            change_id,
            min_supported,
            max_supported,
            GetVersionOptions::default(),
        )
    }

    /// [`get_version`](Self::get_version) with explicit first-execution options.
    ///
    /// Mirrors Go's `GetVersion(ctx, changeID, min, max, opts...)`:
    /// - cached changeID → the recorded version (validated against the range);
    /// - replay (uncached) → `DEFAULT_VERSION`;
    /// - [`GetVersionOptions::execute_with_version`] → the supplied version;
    /// - [`GetVersionOptions::execute_with_min_version`] → `min_supported`;
    /// - otherwise → `max_supported`.
    ///
    /// On first execution (not replay) of a non-default version, the version marker is
    /// recorded through the deterministic command pipeline and the `CadenceChangeVersion`
    /// search attribute is upserted, matching Go.
    pub fn get_version_with_options(
        &self,
        change_id: &str,
        min_supported: i32,
        max_supported: i32,
        options: GetVersionOptions,
    ) -> i32 {
        // Step 1: a version already assigned to this changeID is stable for the run.
        {
            let versions = self.change_versions.lock().unwrap();
            if let Some(&version) = versions.get(change_id) {
                Self::validate_version(change_id, version, min_supported, max_supported);
                return version;
            }
        }

        // Step 2: choose the version for this first execution.
        let is_replay = self.clock.is_replay();
        let version = if is_replay {
            // The actual version is loaded from history markers (seeded into the cache);
            // an uncached changeID during replay predates this change → DEFAULT_VERSION.
            DEFAULT_VERSION
        } else if let Some(custom) = options.custom_version {
            custom
        } else if options.use_min_version {
            min_supported
        } else {
            max_supported
        };

        // Step 3: validate the chosen version is in range.
        Self::validate_version(change_id, version, min_supported, max_supported);

        // Step 4: on first non-replay execution of a non-default version, record the
        // marker (synchronously and in order via submit_now — not a detached spawn) and
        // upsert the CadenceChangeVersion search attribute, matching Go.
        if !is_replay && version != DEFAULT_VERSION {
            use crate::side_effect_serialization::encode_version_details;

            let details = match encode_version_details(self.converter(), change_id, version) {
                Ok(bytes) => bytes,
                Err(e) => panic!(
                    "Failed to encode version marker details for change_id='{change_id}': {e}"
                ),
            };
            let command = RecordMarkerCommand {
                marker_name: VERSION_MARKER_NAME.to_string(),
                details,
                header: None,
            };
            self.command_sink
                .submit_now(WorkflowCommand::RecordMarker(command));

            self.upsert_change_version_search_attribute(change_id, version);
        }

        // Step 5: record the version so it is stable for the rest of the run.
        {
            let mut versions = self.change_versions.lock().unwrap();
            versions.insert(change_id.to_string(), version);
        }

        version
    }

    /// Upsert the `CadenceChangeVersion` search attribute (a JSON array of
    /// `"<changeID>-<version>"` entries for this and all prior changes), matching Go.
    fn upsert_change_version_search_attribute(&self, change_id: &str, version: i32) {
        let mut entries = vec![format!("{change_id}-{version}")];
        {
            let versions = self.change_versions.lock().unwrap();
            for (existing_id, existing_version) in versions.iter() {
                // Skip the change being recorded (added above) and any default-version
                // entries, which are not meaningful recorded versions.
                if existing_id == change_id || *existing_version == DEFAULT_VERSION {
                    continue;
                }
                entries.push(format!("{existing_id}-{existing_version}"));
            }
        }
        // Sort for a deterministic payload — HashMap iteration order is unspecified,
        // and this attribute is recorded through the deterministic command pipeline.
        entries.sort();
        // Search attributes are a separate wire contract from workflow payloads:
        // the server indexes them as plain JSON, so they intentionally bypass the
        // configurable DataConverter (matching Go, where search-attribute values
        // are json.Marshal'ed regardless of the workflow's converter).
        match serde_json::to_vec(&entries) {
            Ok(encoded) => {
                self.upsert_search_attributes(vec![(
                    CADENCE_CHANGE_VERSION_SEARCH_ATTRIBUTE.to_string(),
                    encoded,
                )]);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "failed to encode CadenceChangeVersion search attribute; upsert skipped"
                );
            }
        }
    }

    /// Validate version is within supported range
    ///
    /// # Panics
    /// Panics if version is outside [min_supported, max_supported] range
    fn validate_version(change_id: &str, version: i32, min_supported: i32, max_supported: i32) {
        if version < min_supported {
            panic!(
                "Workflow code removed support of version {} for '{}' changeID. \
                 The oldest supported version is {}",
                version, change_id, min_supported
            );
        }
        if version > max_supported {
            panic!(
                "Workflow code is too old to support version {} for '{}' changeID. \
                 The maximum supported version is {}",
                version, change_id, max_supported
            );
        }
    }

    /// Set a query handler.
    ///
    /// The handler receives the encoded query arguments and returns either the encoded
    /// result or a failure reason (Go's `func([]byte) ([]byte, error)`). Use `Ok(bytes)`
    /// to answer the query and `Err(reason)` to fail it.
    pub fn set_query_handler<F>(&self, query_type: &str, handler: F)
    where
        F: Fn(Vec<u8>) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    {
        let mut handlers = self.query_handlers.lock().unwrap();
        handlers.insert(query_type.to_string(), Box::new(handler));
    }

    /// The query types with a registered handler, sorted for stable output.
    pub fn known_query_types(&self) -> Vec<String> {
        let handlers = self.query_handlers.lock().unwrap();
        let mut types: Vec<String> = handlers.keys().cloned().collect();
        types.sort();
        types
    }

    /// Invoke the registered handler for `query_type` against the workflow's current
    /// state, returning the handler's encoded result.
    ///
    /// This reads the live handler registry, so a query issued from a delayed callback
    /// mid-execution reflects state as of that virtual time, and a query issued after
    /// completion reflects the final state (Go keeps the workflow state around). An
    /// unmatched type yields [`QueryError::UnknownQueryType`] listing the known types;
    /// a handler that returns `Err` yields [`QueryError::HandlerFailed`].
    pub fn query(&self, query_type: &str, args: Vec<u8>) -> Result<Vec<u8>, QueryError> {
        let handler = {
            let handlers = self.query_handlers.lock().unwrap();
            match handlers.get(query_type) {
                Some(handler) => handler(args),
                None => {
                    // Compute the known types from the guard we already hold — calling
                    // `known_query_types()` here would re-lock the same (non-reentrant)
                    // mutex and deadlock.
                    let mut types: Vec<String> = handlers.keys().cloned().collect();
                    types.sort();
                    return Err(QueryError::UnknownQueryType {
                        query_type: query_type.to_string(),
                        known_types: types.join(", "),
                    });
                }
            }
        };
        handler.map_err(|reason| QueryError::HandlerFailed {
            query_type: query_type.to_string(),
            reason,
        })
    }

    /// Upsert (insert or update) workflow search attributes.
    ///
    /// The attributes are merged into the workflow's search-attribute set and, during
    /// execution, an `UpsertWorkflowSearchAttributes` decision is emitted through the
    /// deterministic command pipeline (synchronously and in order, like a marker — not
    /// a detached task). On replay the local set is updated from the seeded value and
    /// no decision is re-emitted, mirroring how versions and side effects replay.
    pub fn upsert_search_attributes(&self, search_attributes: Vec<(String, Vec<u8>)>) {
        if search_attributes.is_empty() {
            return;
        }

        // Merge into the local set so get_search_attributes reflects the upsert
        // immediately, on both the execution and replay paths.
        {
            let mut current = self.search_attributes.lock().unwrap();
            for (key, value) in &search_attributes {
                current.insert(key.clone(), value.clone());
            }
        }

        // Emit the decision only during execution; on replay it is already in history.
        if !self.clock.is_replay() {
            let command = crate::commands::UpsertSearchAttributesCommand { search_attributes };
            self.command_sink
                .submit_now(WorkflowCommand::UpsertSearchAttributes(command));
        }
    }

    /// Get the workflow's current search attributes (initial set merged with any
    /// upserts performed during the workflow).
    pub fn get_search_attributes(&self) -> HashMap<String, Vec<u8>> {
        self.search_attributes.lock().unwrap().clone()
    }

    /// Whether the workflow is currently replaying history (Go's `IsReplaying`).
    ///
    /// Use this to suppress non-replay-safe side effects (e.g. external logging) when
    /// the dispatcher is re-deriving state from history rather than executing live.
    pub fn is_replaying(&self) -> bool {
        self.clock.is_replay()
    }

    /// Whether this run has a previous-run result available (cron workflows).
    pub fn has_last_completion_result(&self) -> bool {
        self.last_completion_result.lock().unwrap().is_some()
    }

    /// The encoded result of the previous run, if this workflow was started by a cron
    /// schedule and the previous run completed successfully (Go's `LastCompletionResult`).
    pub fn get_last_completion_result(&self) -> Option<Vec<u8>> {
        self.last_completion_result.lock().unwrap().clone()
    }

    /// Set the previous-run result (called by the worker from the started event).
    pub fn set_last_completion_result(&self, result: Option<Vec<u8>>) {
        *self.last_completion_result.lock().unwrap() = result;
    }

    /// Number of events in the workflow's history for the current decision task.
    pub fn get_history_count(&self) -> u64 {
        self.history_count.load(Ordering::SeqCst)
    }

    /// Approximate size, in bytes, of the workflow's history for the current decision
    /// task. This is a best-effort serialized size (the server-tracked figure is not
    /// surfaced on the poll path); use it for relative growth signals, not exact limits.
    pub fn get_total_history_bytes(&self) -> u64 {
        self.total_history_bytes.load(Ordering::SeqCst)
    }

    /// Set the history-size accounting (called by the worker per decision task).
    pub fn set_history_size(&self, count: u64, total_bytes: u64) {
        self.history_count.store(count, Ordering::SeqCst);
        self.total_history_bytes
            .store(total_bytes, Ordering::SeqCst);
    }

    /// Wrap a single encoded payload in an [`EncodedValue`](crabdance_core::EncodedValue)
    /// for lazy, typed decoding (Go's `workflow.NewValue`).
    pub fn new_value(&self, data: Vec<u8>) -> crabdance_core::EncodedValue {
        crabdance_core::EncodedValue::new(data)
    }

    /// Wrap an encoded multi-value payload in an
    /// [`EncodedValues`](crabdance_core::EncodedValues) (Go's `workflow.NewValues`).
    pub fn new_values(&self, data: Vec<u8>) -> crabdance_core::EncodedValues {
        crabdance_core::EncodedValues::new(data)
    }

    /// Set the propagated trace context / baggage, called by the worker after extracting
    /// it from the workflow's start header through the configured `ContextPropagator`s.
    pub fn set_propagation_context(&self, context: PropagationContext) {
        *self.propagation_context.lock().unwrap() = context;
    }

    /// Share the propagation context with another holder (e.g. the worker's command
    /// sink, so it can inject the live context into outbound activity / child-workflow
    /// headers). Builder-style: call immediately after construction, before cloning.
    pub fn with_shared_propagation(mut self, handle: Arc<Mutex<PropagationContext>>) -> Self {
        self.propagation_context = handle;
        self
    }

    /// A handle to this context's propagation context, for sharing with the command sink.
    pub fn propagation_handle(&self) -> Arc<Mutex<PropagationContext>> {
        self.propagation_context.clone()
    }

    /// The propagated trace context / baggage available to this workflow (Go's header
    /// values exposed to workflow code).
    pub fn propagation_context(&self) -> PropagationContext {
        self.propagation_context.lock().unwrap().clone()
    }

    /// Build a header carrier for an outbound boundary (scheduling an activity or child
    /// workflow) by injecting the current propagation context through `propagators`.
    pub fn inject_propagation(
        &self,
        propagators: &[Arc<dyn crabdance_core::ContextPropagator>],
    ) -> crabdance_core::PropagationCarrier {
        let context = self.propagation_context.lock().unwrap();
        let mut carrier = crabdance_core::PropagationCarrier::new();
        for propagator in propagators {
            propagator.inject(&context, &mut carrier);
        }
        carrier
    }

    // ---- Sessions (see the `session` module) ----

    /// The most recently created session, if any (Go's `GetSessionInfo`).
    pub fn get_session_info(&self) -> Option<crate::session::SessionInfo> {
        self.current_session.lock().unwrap().clone()
    }

    fn set_current_session(&self, session: Option<crate::session::SessionInfo>) {
        *self.current_session.lock().unwrap() = session;
    }

    /// Register a newly-established session in the open-sessions registry served
    /// by the built-in `__open_sessions` query (Go's `AddSession`).
    fn add_open_session(&self, session: &crate::session::SessionInfo) {
        self.open_sessions
            .lock()
            .unwrap()
            .insert(session.session_id.clone(), session.clone());
    }

    /// Drop a session from the open-sessions registry (Go's `RemoveSession`).
    /// Failed sessions are additionally pruned lazily by the query handler,
    /// which observes their state transition.
    fn remove_open_session(&self, session_id: &str) {
        self.open_sessions.lock().unwrap().remove(session_id);
    }

    /// Create a session: schedule the internal creation activity on the creation task
    /// list, await the worker's signal carrying the resource-specific task list, and
    /// return the [`SessionInfo`](crate::session::SessionInfo). Activities run with
    /// [`execute_activity_in_session`](Self::execute_activity_in_session) then pin to
    /// that worker. Fails if an open session already exists in this context.
    pub async fn create_session(
        &self,
        base_task_list: &str,
        options: crate::session::SessionOptions,
    ) -> Result<crate::session::SessionInfo, DefaultWorkflowError> {
        // Default to the workflow's own task list, so the creation activity lands on the
        // session worker hosting this workflow (Go derives this from the activity options).
        let base = if base_task_list.is_empty() {
            self.workflow_info.task_list.as_str()
        } else {
            base_task_list
        };
        let creation_tasklist = crate::session::session_creation_tasklist(base);
        self.create_session_on(&creation_tasklist, options).await
    }

    /// Recreate a session on the same worker as a previous one, from its recreate
    /// token (Go's `RecreateSession`).
    pub async fn recreate_session(
        &self,
        recreate_token: &[u8],
        options: crate::session::SessionOptions,
    ) -> Result<crate::session::SessionInfo, DefaultWorkflowError> {
        let token: crate::session::RecreateToken = serde_json::from_slice(recreate_token)
            .map_err(|e| WorkflowError::message(format!("invalid recreate token: {e}")))?;
        self.create_session_on(&token.tasklist, options).await
    }

    async fn create_session_on(
        &self,
        creation_tasklist: &str,
        options: crate::session::SessionOptions,
    ) -> Result<crate::session::SessionInfo, DefaultWorkflowError> {
        if let Some(existing) = self.get_session_info() {
            if existing.state() == crate::session::SessionState::Open {
                return Err(WorkflowError::message(
                    "found existing open session in the context",
                ));
            }
        }

        // SideEffect-stable session id, consistent across replay.
        let session_id: String = self.side_effect(|| uuid::Uuid::new_v4().to_string()).await;

        // The session worker signals the creation response on a channel named by
        // the session id (Go's `tasklistChan`); take the channel before scheduling
        // so the signal cannot be missed.
        let mut response_channel = self.get_signal_channel(&session_id);

        let creation_options = ActivityOptions {
            task_list: creation_tasklist.to_string(),
            schedule_to_start_timeout: options.creation_timeout,
            start_to_close_timeout: options.execution_timeout,
            heartbeat_timeout: options.heartbeat_timeout,
            // A full session worker fails creation with "too many outstanding
            // sessions"; the server retries it with backoff bounded by the
            // creation timeout instead of failing the session immediately
            // (Go's `createSession` retry policy).
            retry_policy: Some(crate::session::session_creation_retry_policy(
                options.creation_timeout,
            )),
            ..Default::default()
        };

        // The session's internal cancellation scope (ADR 0004): the creation
        // activity and every in-session activity root here, so session failure
        // and `complete_session` can cancel whatever is still in flight (Go's
        // `sessionCtx = WithCancel(completionCtx)`). The completion activity
        // deliberately roots *outside* this scope (Go runs it on the
        // uncancelled `completionCtx`).
        let session_scope = self.new_scope();
        let session_scope_node = session_scope.scope_node().clone();

        // The (long-running) creation activity acquires a session token, signals
        // the creation response, then heartbeats for the session's lifetime (Go's
        // `sessionCreationActivity`). Race the response signal against the
        // activity's own future — signal first, deterministically — mirroring Go's
        // selector over `tasklistChan` and the creation future:
        //   - signal received → the session is established; keep watching the
        //     creation activity for a later failure (worker death);
        //   - future fails first → session creation failed;
        //   - future succeeds first with a decodable response → a *short-running*
        //     creation activity that returned the response as its result (the
        //     in-memory test environment, like Go's
        //     `sessionCreationActivityForTest`).
        //
        // The command is built by hand (rather than through `execute_activity`)
        // so the activity id is known: after establishment the still-running
        // activity is watched *out-of-band* through the sink's replay-gated
        // `watch_activity` seam, keyed by that id. It is registered in the
        // session scope (via `scoped_op`), so completing or failing the session
        // requests its cancellation (Go's creation activity under `sessionCtx`).
        let creation_activity_id = self.next_id();
        let creation_command = WorkflowCommand::ScheduleActivity(ScheduleActivityCommand {
            activity_id: creation_activity_id.clone(),
            activity_type: crate::session::SESSION_CREATION_ACTIVITY.to_string(),
            args: Some(session_id.clone().into_bytes()),
            options: creation_options,
        });
        let creation_future: crate::session::CreationFuture = Box::pin(session_scope.scoped_op(
            OpKind::Activity {
                activity_id: creation_activity_id.clone(),
            },
            false,
            creation_command,
        ));
        let response_future = Box::pin(async move { response_channel.recv().await });

        use futures::future::Either;
        match futures::future::select(response_future, creation_future).await {
            Either::Left((Some(payload), _creation_future)) => {
                let response: crate::session::SessionCreationResponse =
                    serde_json::from_slice(&payload).map_err(|e| {
                        WorkflowError::message(format!("invalid session response: {e}"))
                    })?;
                let info = crate::session::SessionInfo::open(
                    session_id,
                    response.host_name,
                    response.resource_id,
                    response.tasklist,
                );
                // Watch the still-running creation activity out-of-band: it
                // failing later with a non-cancellation error (heartbeat timeout
                // on worker death) marks the session failed (Go's
                // creation-future watcher). The watch goes through the sink's
                // clock-gated `watch_activity` — not the raw future, whose poll
                // would consume the recorded result at re-execution-dependent
                // points and diverge on replay.
                info.attach_creation_watch(self.command_sink.clone(), creation_activity_id);
                info.attach_scope_node(session_scope_node);
                self.set_current_session(Some(info.clone()));
                self.add_open_session(&info);
                Ok(info)
            }
            Either::Left((None, _)) => Err(WorkflowError::message(
                "session creation response channel closed",
            )),
            Either::Right((Ok(response_bytes), _)) => {
                // Short-running creation activity: the response arrived as the
                // activity result, so there is no pending future to watch.
                let response: crate::session::SessionCreationResponse =
                    serde_json::from_slice(&response_bytes).map_err(|e| {
                        WorkflowError::message(format!("invalid session response: {e}"))
                    })?;
                let info = crate::session::SessionInfo::open(
                    session_id,
                    response.host_name,
                    response.resource_id,
                    response.tasklist,
                );
                info.attach_scope_node(session_scope_node);
                self.set_current_session(Some(info.clone()));
                self.add_open_session(&info);
                Ok(info)
            }
            Either::Right((Err(e), _)) => Err(e),
        }
    }

    /// Execute an activity within `session`, pinning it to the session's worker by
    /// scheduling on the resource-specific task list.
    ///
    /// A session that is not open — in particular one that *failed* because its
    /// worker died and the creation activity heartbeat-timed out — yields
    /// [`SessionFailedError`](crate::session::SessionFailedError) without
    /// scheduling anything, Go's `ErrSessionFailed` semantics (match it with
    /// [`is_session_failed_error`](crate::session::is_session_failed_error)).
    ///
    /// Delegates to [`WorkflowContext::execute_activity`], so the activity id is
    /// drawn from the deterministic sequence at call time (when the session is
    /// open); a failed session consumes no sequence number.
    ///
    /// The activity roots in the session's internal cancellation scope (not this
    /// context's): session failure and
    /// [`complete_session`](Self::complete_session) request cancellation of
    /// still-in-flight session activities (Go cancels them through the session
    /// context's cancellation tree). The `SessionFailedError` check deliberately
    /// precedes the scope's cancelled fail-fast.
    pub fn execute_activity_in_session(
        &self,
        session: &crate::session::SessionInfo,
        activity_type: &str,
        args: Option<Vec<u8>>,
        mut options: ActivityOptions,
    ) -> impl Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static {
        let prepared = if session.state() == crate::session::SessionState::Open {
            options.task_list = session.tasklist.clone();
            // Root in the session's scope when it has one (established
            // sessions); sessions built directly in tests fall back to this
            // context's scope.
            let ctx = match session.scope_node() {
                Some(node) => self.with_scope_node(node),
                None => self.clone(),
            };
            Ok(ctx.execute_activity(activity_type, args, options))
        } else {
            Err(crate::session::session_failed_error())
        };
        async move {
            match prepared {
                Ok(activity) => activity.await,
                Err(err) => Err(err),
            }
        }
    }

    /// Complete a session, releasing the worker's token via the internal completion
    /// activity. A no-op if the session is not open.
    ///
    /// Cancels the session's internal scope first — requesting cancellation of
    /// the long-running creation activity and any still-in-flight session
    /// activities (Go's `CompleteSession` calls `sessionCancelFunc()` before the
    /// completion activity) — then runs the completion activity rooted in *this*
    /// context, outside the session scope, so it survives the cancellation.
    ///
    /// Delegates to [`WorkflowContext::execute_activity`], so the completion
    /// activity's id is drawn from the deterministic sequence at call time (when
    /// the session is open).
    pub fn complete_session(
        &self,
        session: &crate::session::SessionInfo,
    ) -> impl Future<Output = ()> + Send + 'static {
        let completion = if session.state() == crate::session::SessionState::Open {
            // Cancel in-flight session work before scheduling the completion
            // activity, matching Go's decision order.
            session.cancel_scope();
            let completion_options = ActivityOptions {
                task_list: session.tasklist.clone(),
                schedule_to_start_timeout: Duration::from_secs(3),
                start_to_close_timeout: Duration::from_secs(3),
                ..Default::default()
            };
            Some(self.execute_activity(
                crate::session::SESSION_COMPLETION_ACTIVITY,
                Some(session.session_id.clone().into_bytes()),
                completion_options,
            ))
        } else {
            None
        };
        let ctx = self.clone();
        let session = session.clone();
        async move {
            if let Some(completion) = completion {
                let _ = completion.await;
                // Closed: stop watching the (long-running) creation activity — the
                // worker completes it on its own once it observes the completion.
                session.mark_closed();
                ctx.set_current_session(None);
                // Go's `RemoveSession` at the end of `completeSession`.
                ctx.remove_open_session(&session.session_id);
            }
        }
    }

    /// Sleep for a duration (workflow-aware).
    ///
    /// The timer id is drawn from the deterministic sequence when `sleep` is
    /// *called*, not when the returned future is first polled. This keeps id
    /// assignment stable when the future is handed to a racing combinator
    /// (`tokio::select!` polls branches in random order and may never poll this
    /// future once another branch is ready) — with lazy assignment, whether the
    /// timer consumed a sequence number would differ between original execution
    /// and replay, shifting every later id and diverging from history. The
    /// timer decision itself is still only submitted when the future is polled.
    /// The timer roots in this context's cancellation scope: cancelling the
    /// scope cancels the timer and resolves this future early (its `()` output
    /// cannot carry the cancellation — check
    /// [`is_cancelled`](Self::is_cancelled), or use
    /// [`new_timer`](Self::new_timer) to observe it as an error).
    pub fn sleep(&self, duration: Duration) -> impl Future<Output = ()> + Send + 'static {
        let timer_id = self.next_id();
        let command = WorkflowCommand::StartTimer(StartTimerCommand {
            timer_id: timer_id.clone(),
            duration,
        });
        let future = self.scoped_op(OpKind::Timer { timer_id }, false, command);
        async move {
            let _ = future.await;
        }
    }

    /// Get current workflow time (deterministic)
    pub fn now(&self) -> chrono::DateTime<chrono::Utc> {
        let nanos = self.clock.now_nanos();
        chrono::DateTime::from_timestamp(nanos / 1_000_000_000, (nanos % 1_000_000_000) as u32)
            .unwrap_or_else(chrono::Utc::now)
    }

    /// Get current workflow time (alias for `now`)
    pub fn current_time(&self) -> chrono::DateTime<chrono::Utc> {
        self.now()
    }

    /// Create a cancellable workflow timer that fires after `duration`.
    ///
    /// Returns a [`CancellableTimer`], which is a `Future`: awaiting it resolves
    /// `Ok(())` when the timer fires and `Err(`[`TimerCanceled`]`)` if it is
    /// cancelled first. To cancel, take a [`TimerCancelHandle`] with
    /// [`CancellableTimer::cancel_handle`] *before* awaiting (awaiting consumes the
    /// timer) and call [`TimerCancelHandle::cancel`] from another `select!` branch
    /// or task. Cancelling a started timer submits a `CancelTimer` decision (Go's
    /// timer-cancel semantics) and resolves the future as cancelled; cancelling a
    /// timer that already fired is a no-op.
    ///
    /// Like [`sleep`](Self::sleep), the timer id is drawn from the deterministic
    /// sequence when `new_timer` is *called*, not when the future is first polled,
    /// so id assignment stays stable under racing combinators during replay.
    ///
    /// For a fire-and-forget delay that cannot be cancelled, prefer
    /// [`sleep`](Self::sleep).
    pub fn new_timer(&self, duration: Duration) -> CancellableTimer {
        let timer_id = self.next_id();
        let command = WorkflowCommand::StartTimer(StartTimerCommand {
            timer_id: timer_id.clone(),
            duration,
        });
        let future = self.scoped_op(OpKind::Timer { timer_id }, false, command);
        let handle = TimerCancelHandle {
            op: future.op().clone(),
        };
        CancellableTimer { future, handle }
    }

    /// Enable or disable workflow log emission during replay (Go's
    /// `EnableLoggingInReplay`). Disabled by default, so replayed history does not
    /// re-emit logs. The worker sets this from its options.
    pub fn set_logging_enabled_in_replay(&self, enabled: bool) {
        self.log_in_replay.store(enabled, Ordering::SeqCst);
    }

    /// Whether a workflow log statement should be emitted right now: always during live
    /// execution, and during replay only when logging-in-replay is enabled.
    pub fn should_log(&self) -> bool {
        !self.clock.is_replay() || self.log_in_replay.load(Ordering::SeqCst)
    }

    /// Emit a workflow log event through `tracing`, suppressed during replay unless
    /// logging-in-replay is enabled. Events are tagged with the workflow id, run id and
    /// type so they can be correlated.
    ///
    /// Prefer these over calling `tracing` directly from workflow code, since they
    /// honor the replay-aware emission guard (the analogue of Go's injected logger).
    pub fn log_debug(&self, message: &str) {
        if self.should_log() {
            let exec = &self.workflow_info.workflow_execution;
            tracing::debug!(
                workflow_id = %exec.workflow_id,
                run_id = %exec.run_id,
                workflow_type = %self.workflow_info.workflow_type.name,
                "{message}"
            );
        }
    }

    /// See [`log_debug`](Self::log_debug).
    pub fn log_info(&self, message: &str) {
        if self.should_log() {
            let exec = &self.workflow_info.workflow_execution;
            tracing::info!(
                workflow_id = %exec.workflow_id,
                run_id = %exec.run_id,
                workflow_type = %self.workflow_info.workflow_type.name,
                "{message}"
            );
        }
    }

    /// See [`log_debug`](Self::log_debug).
    pub fn log_warn(&self, message: &str) {
        if self.should_log() {
            let exec = &self.workflow_info.workflow_execution;
            tracing::warn!(
                workflow_id = %exec.workflow_id,
                run_id = %exec.run_id,
                workflow_type = %self.workflow_info.workflow_type.name,
                "{message}"
            );
        }
    }

    /// See [`log_debug`](Self::log_debug).
    pub fn log_error(&self, message: &str) {
        if self.should_log() {
            let exec = &self.workflow_info.workflow_execution;
            tracing::error!(
                workflow_id = %exec.workflow_id,
                run_id = %exec.run_id,
                workflow_type = %self.workflow_info.workflow_type.name,
                "{message}"
            );
        }
    }

    // Metrics are native via the `metrics` facade. The worker emits parity metrics
    // (poller/task/panic/quota) directly; workflow code can emit its own with the
    // `metrics` crate, guarding with `should_log()` to honor replay-aware emission. The
    // previous no-op MetricsScope/Counter/Timer/Gauge traits were removed.

    /// Continue workflow as new
    pub async fn continue_as_new(
        &self,
        workflow_type: &str,
        args: Option<Vec<u8>>,
        options: ContinueAsNewOptions,
    ) -> ! {
        let command =
            WorkflowCommand::ContinueAsNewWorkflow(crate::commands::ContinueAsNewWorkflowCommand {
                workflow_type: workflow_type.to_string(),
                input: args,
                options,
            });

        let _ = self.command_sink.submit(command).await;

        // Block forever
        std::future::pending().await
    }

    // ---- Cancellation scopes (ADR 0004; see the `cancel_scope` module) ----

    /// This context's node in the cancellation tree (crate-internal wiring).
    pub(crate) fn scope_node(&self) -> &Arc<ScopeNode> {
        &self.scope
    }

    /// Clone this context with a different scope node — the child context a
    /// [`CancelScope`] wraps.
    fn with_scope_node(&self, scope: Arc<ScopeNode>) -> WorkflowContext {
        let mut ctx = self.clone();
        ctx.scope = scope;
        ctx
    }

    /// Create a child cancellation scope of this context's scope.
    ///
    /// Operations created through the returned [`CancelScope`] (which derefs to
    /// a [`WorkflowContext`]) root in the new scope; [`CancelScope::cancel`]
    /// cancels exactly that subtree. Cancelling this (parent) context's scope —
    /// including workflow-level cancellation reaching the root — cancels the
    /// child scope too. A scope created under an already-cancelled parent is
    /// born cancelled.
    pub fn new_scope(&self) -> CancelScope {
        let node = ScopeNode::child(&self.scope, true);
        CancelScope::new(self.with_scope_node(node))
    }

    /// Create a *disconnected* cancellation scope: same type as
    /// [`new_scope`](Self::new_scope), but with no inbound cancel edge from this
    /// context (Go's `NewDisconnectedContext`). Parent or workflow-level
    /// cancellation does not reach it; only its own clones can cancel it.
    ///
    /// Intended for cleanup/compensation work that must run after cancellation.
    /// **The scope still dies with the execution**: work in a disconnected scope
    /// must be awaited before the workflow returns — fire-and-forget cleanup
    /// silently never runs, because the execution closes first.
    pub fn new_disconnected_scope(&self) -> CancelScope {
        let node = ScopeNode::child(&self.scope, false);
        CancelScope::new(self.with_scope_node(node))
    }

    /// Run `f` inside a fresh child scope, cancelling whatever is left in-flight
    /// in that scope on every exit path (normal return *and* early `?` error
    /// returns). This is the documented default for lexical uses — races,
    /// parallel batches — where [`workflow_select!`](crate::workflow_select)
    /// losers would otherwise leak live operations (dropping a future never
    /// cancels the server-side work).
    ///
    /// ```rust,ignore
    /// let winner = ctx
    ///     .scoped(|scope| async move {
    ///         workflow_select! {
    ///             r = scope.execute_activity("Fast", None, opts.clone()) => r,
    ///             r = scope.execute_activity("Slow", None, opts) => r,
    ///         }
    ///     })
    ///     .await; // the losing activity receives a cancel request here
    /// ```
    pub fn scoped<F, Fut>(&self, f: F) -> impl Future<Output = Fut::Output> + Send + 'static
    where
        F: FnOnce(CancelScope) -> Fut,
        Fut: Future + Send + 'static,
        Fut::Output: Send,
    {
        let scope = self.new_scope();
        let future = f(scope.clone());
        async move {
            let output = future.await;
            scope.cancel();
            output
        }
    }

    /// Whether this context's cancellation scope is cancelled. For the root
    /// context this reports workflow-level cancellation (the server's
    /// `WorkflowExecutionCancelRequested` cancels the root scope automatically,
    /// at its history-ordered position).
    pub fn is_cancelled(&self) -> bool {
        self.scope.is_cancelled()
    }

    /// Resolves once this context's scope is cancelled (for the root context:
    /// once the workflow is cancelled). The per-scope replacement for the
    /// removed `CancellationChannel`.
    ///
    /// Cancellation affects operations, never code: nothing aborts a spawned
    /// task, so long-running logic should either await this or let a cancelled
    /// operation error surface (match with
    /// [`WorkflowError::is_cancelled`](crate::future::WorkflowError::is_cancelled)).
    pub fn cancelled(&self) -> CancelledFuture {
        CancelledFuture::new(self.scope.clone())
    }

    /// Deliver a workflow-level cancellation to the root scope: engine wiring
    /// for the server's `WorkflowExecutionCancelRequested` (the worker calls
    /// this at the event's history-ordered position) and the testsuite's
    /// cancel-workflow trigger. Not for workflow code — cancel a
    /// [`CancelScope`] instead.
    #[doc(hidden)]
    pub fn deliver_cancellation(&self) {
        self.scope.deliver();
    }

    // ---- Condition-await (ADR 0005; see the `condition` module) ----

    /// Block until `pred` returns true (Go's `workflow.Await`).
    ///
    /// Resolves `Ok(())` once the predicate returns true, or `Err` with
    /// [`WorkflowError::Cancelled`] once this context's cancellation scope is
    /// cancelled (including workflow-level cancellation reaching the root
    /// scope), so a cancelled workflow is never stuck behind a predicate that
    /// can no longer become true. The predicate is checked before cancellation,
    /// matching Go: a condition that is already true resolves `Ok(())` even on
    /// a cancelled scope. Note the double await at the call site —
    /// `ctx.await_condition(...).await?` — the method builds the future, the
    /// `.await` drives it.
    ///
    /// The dispatcher re-evaluates parked predicates whenever the workflow
    /// would otherwise be fully blocked (every predicate is re-checked against
    /// the state each pump pass produces), so there is nothing to wake or
    /// notify: mutate the shared state (from a signal handler task, another
    /// spawned task, …) and the predicate observes it.
    ///
    /// # Predicates must be pure and deterministic
    ///
    /// The predicate may be re-evaluated at **any dispatcher-chosen point**, an
    /// unspecified number of times, during live execution *and* during replay.
    /// It must only read workflow-local state — no side effects, no wall clock,
    /// no RNG, no I/O. A predicate that consults anything outside workflow
    /// state diverges on replay exactly like any other non-deterministic
    /// workflow code; a predicate with side effects additionally corrupts state
    /// every re-evaluation. The dispatcher's convergence argument (a
    /// re-evaluation pass that resolves no condition ends the cycle) also
    /// relies on purity: an impure predicate can oscillate and stall the
    /// workflow.
    ///
    /// # Example
    /// ```rust,ignore
    /// let approvals = Arc::new(Mutex::new(0u32));
    /// // ... a spawned signal-handler task increments `approvals` ...
    /// let needed = approvals.clone();
    /// ctx.await_condition(move || *needed.lock().unwrap() >= 2).await?;
    /// ```
    pub fn await_condition<F>(&self, pred: F) -> ConditionFuture<F>
    where
        F: FnMut() -> bool + Send,
    {
        // Register at call time so registry order is creation order, like every
        // other deterministic-id draw.
        let waiters = {
            let slot = self.condition_waiters.lock().unwrap();
            slot.as_ref()
                .expect("Condition waiters not set on WorkflowContext — await_condition requires an attached dispatcher. This is a bug.")
                .clone()
        };
        let entry = waiters.register();
        ConditionFuture::new(pred, entry, waiters, self.scope.clone())
    }

    /// [`await_condition`](Self::await_condition) bounded by a durable timer —
    /// Go's `AwaitWithTimeout` `(ok, err)` rendered in Rust:
    ///
    /// - `Ok(true)` — the condition was met;
    /// - `Ok(false)` — `timeout` elapsed first;
    /// - `Err` ([`WorkflowError::Cancelled`]) — this context's scope was
    ///   cancelled first.
    ///
    /// The wait is backed by a real cancellable workflow timer. When the
    /// condition wins after the timer was scheduled, the timer is cancelled (a
    /// `CancelTimer` decision), so histories do not accumulate stray
    /// timer-fired events. If the condition is already true at the first poll,
    /// the timer is never scheduled at all — no timer decisions are emitted
    /// (deterministic: predicates are pure over deterministic workflow state).
    /// The condition is polled before the timer, so it wins ties within a pump
    /// pass.
    ///
    /// The timer id and the condition's registry slot are drawn at call time,
    /// like every other workflow primitive, so id assignment stays stable under
    /// racing combinators during replay. The predicate purity rules of
    /// [`await_condition`](Self::await_condition) apply unchanged.
    pub fn await_condition_with_timeout<F>(
        &self,
        timeout: Duration,
        pred: F,
    ) -> impl Future<Output = Result<bool, DefaultWorkflowError>> + Send + 'static
    where
        F: FnMut() -> bool + Send + 'static,
    {
        let timer = self.new_timer(timeout);
        let condition = self.await_condition(pred);
        async move {
            let timer_cancel = timer.cancel_handle();
            futures::pin_mut!(condition);
            match futures::future::select(condition, timer).await {
                futures::future::Either::Left((met, _timer)) => {
                    // Condition resolved (met or cancelled) first: cancel the
                    // internal timer so no stray TimerFired lands in history.
                    // A no-op if the timer was never scheduled (condition true
                    // at first poll) — zero timer decisions in that case.
                    timer_cancel.cancel();
                    met.map(|()| true)
                }
                futures::future::Either::Right((fired, _condition)) => match fired {
                    Ok(()) => Ok(false),
                    // Only scope cancellation can cancel the internal timer
                    // (nobody else holds its handle); surface it as cancelled.
                    Err(TimerCanceled) => Err(WorkflowError::cancelled()),
                },
            }
        }
    }

    /// Create a new channel for coordinating between spawned tasks
    ///
    /// # Arguments
    /// * `buffer_size` - Capacity of the channel buffer. Use 0 for unbuffered.
    ///
    /// # Returns
    /// A tuple of (Sender, Receiver)
    ///
    /// # Example
    /// ```rust,ignore
    /// let (tx, rx) = ctx.new_channel(10);
    /// ```
    pub fn new_channel<T>(&self, buffer_size: usize) -> (Sender<T>, Receiver<T>) {
        let _channel_id = self.channel_sequence.fetch_add(1, Ordering::SeqCst);
        channel(buffer_size)
    }

    /// Spawn a new task in the workflow
    ///
    /// The task will be executed cooperatively by the workflow dispatcher.
    /// Tasks are polled in creation order to ensure deterministic execution.
    ///
    /// # Arguments
    /// * `f` - The future to execute
    ///
    /// # Returns
    /// A JoinHandle that can be awaited to get the task result
    ///
    /// # Example
    /// ```rust,ignore
    /// let handle = ctx.spawn(async move {
    ///     ctx.execute_activity("process", args, options).await
    /// });
    ///
    /// let result = handle.join().await?;
    /// ```
    pub fn spawn<F>(&self, f: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let task_id = self.task_sequence.fetch_add(1, Ordering::SeqCst);

        debug!(task_id, "spawning workflow task");

        // Create the task
        let task = WorkflowTask::new(task_id, format!("task-{}", task_id), f);

        // Get completed_results Arc (for JoinHandle) - no dispatcher lock needed
        let completed_results_arc = {
            let completed_opt = self.completed_results.lock().unwrap();
            completed_opt
                .as_ref()
                .expect("Completed results not set on WorkflowContext. This is a bug.")
                .clone()
        };

        // Get join_wakers Arc (for JoinHandle) so it can park its waker on completion.
        let join_wakers_arc = {
            let join_opt = self.join_wakers.lock().unwrap();
            join_opt
                .as_ref()
                .expect("Join wakers not set on WorkflowContext. This is a bug.")
                .clone()
        };

        // Add task to pending queue WITHOUT locking the dispatcher
        // This avoids deadlock when spawning from within a task
        let pending_tasks_opt = self.pending_spawn_tasks.lock().unwrap();
        if let Some(pending_tasks_arc) = pending_tasks_opt.as_ref() {
            let mut pending = pending_tasks_arc.lock().unwrap();
            let queue_len = pending.len();
            pending.push(task);
            debug!(
                task_id,
                queue_len = queue_len + 1,
                "task added to pending queue"
            );
        } else {
            panic!("Pending tasks queue not set on WorkflowContext. This is a bug.");
        }

        JoinHandle {
            task_id,
            completed_results: completed_results_arc,
            join_wakers: join_wakers_arc,
            _phantom: std::marker::PhantomData,
        }
    }

    /// Set the dispatcher for this context (for workflow executor)
    pub fn set_dispatcher(&self, dispatcher: Arc<Mutex<WorkflowDispatcher>>) {
        // Get the dispatcher's pending_tasks, completed_results, join_wakers and
        // condition_waiters Arcs to share with context.
        let (pending_tasks_arc, completed_results_arc, join_wakers_arc, condition_waiters_arc) = {
            let disp = dispatcher.lock().unwrap();
            (
                disp.pending_tasks.clone(),
                disp.get_completed_results_arc(),
                disp.get_join_wakers_arc(),
                disp.get_condition_waiters_arc(),
            )
        };

        // Store the dispatcher
        let mut disp_opt = self.dispatcher.lock().unwrap();
        *disp_opt = Some(dispatcher);

        // Share the dispatcher's pending_tasks Arc with context
        let mut pending_opt = self.pending_spawn_tasks.lock().unwrap();
        *pending_opt = Some(pending_tasks_arc);

        // Share the dispatcher's completed_results Arc with context
        let mut completed_opt = self.completed_results.lock().unwrap();
        *completed_opt = Some(completed_results_arc);

        // Share the dispatcher's join_wakers Arc with context
        let mut join_opt = self.join_wakers.lock().unwrap();
        *join_opt = Some(join_wakers_arc);

        // Share the dispatcher's condition_waiters Arc with context
        let mut condition_opt = self.condition_waiters.lock().unwrap();
        *condition_opt = Some(condition_waiters_arc);
    }

    /// Get the dispatcher (for workflow executor)
    pub fn get_dispatcher(&self) -> Option<Arc<Mutex<WorkflowDispatcher>>> {
        self.dispatcher.lock().unwrap().clone()
    }

    pub fn resources<R: 'static>(&self) -> Option<&R> {
        self.resources
            .as_ref()
            .and_then(|resources| resources.downcast_ref::<R>())
    }

    pub fn resource_context(&self) -> Option<ResourceContext<'_>> {
        self.resources
            .as_ref()
            .map(|resources| ResourceContext::Workflow {
                resources: resources.as_ref(),
            })
    }
}

/// Local activity options
#[derive(Debug, Clone)]
pub struct LocalActivityOptions {
    pub schedule_to_close_timeout: Duration,
    pub retry_policy: Option<RetryPolicy>,
}

/// Handle for a spawned workflow task
pub struct JoinHandle<T> {
    task_id: u64,
    completed_results: Arc<Mutex<HashMap<u64, Box<dyn Any + Send>>>>,
    // Registry (shared with the dispatcher) where a still-pending join parks its waker,
    // keyed by the awaited task id, so the pump re-polls this joiner precisely when the
    // awaited task completes rather than re-polling every blocked task.
    join_wakers: JoinWakers,
    _phantom: std::marker::PhantomData<T>,
}

impl<T: Send + 'static> JoinHandle<T> {
    /// Wait for the task to complete and get its result
    ///
    /// In the workflow execution model, this will poll until the task completes.
    /// The actual execution happens in execute_until_all_blocked().
    pub async fn join(self) -> Result<T, JoinError> {
        debug!(task_id = self.task_id, "waiting for task to complete");
        // Poll until task is complete
        poll_fn(|cx| {
            let results = self.completed_results.lock().unwrap();
            if results.contains_key(&self.task_id) {
                debug!(task_id = self.task_id, "task is complete");
                Poll::Ready(())
            } else {
                // Not complete: park our waker on the awaited task's id so the
                // dispatcher wakes us exactly when it completes (rather than
                // relying on the pump to re-poll every blocked task each pass).
                // Hold the completed_results lock across registration so a completion
                // racing on another thread cannot slip between our check and our
                // registration and leave us parked forever.
                let mut parked = self.join_wakers.lock().unwrap();
                let wakers = parked.entry(self.task_id).or_default();
                if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
                    wakers.push(cx.waker().clone());
                }
                Poll::Pending
            }
        })
        .await;

        // Get the result
        debug!(task_id = self.task_id, "getting task result");
        let mut results = self.completed_results.lock().unwrap();
        let results_count = results.len();
        debug!(results_count, "locked results");
        let result = results
            .remove(&self.task_id)
            .ok_or(JoinError::TaskNotComplete(self.task_id))?;
        let remaining_count = results.len();
        debug!(
            task_id = self.task_id,
            remaining_count, "removed task result"
        );

        // Downcast to the expected type
        result
            .downcast::<T>()
            .map(|boxed| *boxed)
            .map_err(|_| JoinError::TaskCancelled(self.task_id))
    }
}

/// Error returned when joining a task fails
#[derive(Debug, Clone)]
pub enum JoinError {
    /// Task has not completed yet
    TaskNotComplete(u64),
    /// Task was cancelled
    TaskCancelled(u64),
}

impl std::fmt::Display for JoinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            JoinError::TaskNotComplete(id) => write!(f, "task {} not complete", id),
            JoinError::TaskCancelled(id) => write!(f, "task {} cancelled", id),
        }
    }
}

impl std::error::Error for JoinError {}

/// Continue as new options
#[derive(Debug, Clone, Default)]
pub struct ContinueAsNewOptions {
    pub task_list: String,
    pub execution_start_to_close_timeout: Duration,
    pub task_start_to_close_timeout: Duration,
    pub retry_policy: Option<RetryPolicy>,
    pub cron_schedule: Option<String>,
    pub memo: Option<Vec<(String, Vec<u8>)>>,
    pub search_attributes: Option<Vec<(String, Vec<u8>)>>,
}

/// Signal channel for receiving signals
pub struct SignalChannel {
    signal_name: String,
    signals: SignalQueues,
    wakers: SignalWakers,
    clock: Arc<ReplayClock>,
}

impl SignalChannel {
    pub fn new(
        signal_name: &str,
        signals: SignalQueues,
        wakers: SignalWakers,
        clock: Arc<ReplayClock>,
    ) -> Self {
        Self {
            signal_name: signal_name.to_string(),
            signals,
            wakers,
            clock,
        }
    }

    /// Pop the oldest pending signal payload and advance the deterministic
    /// clock/replay state past the history position it was recorded at.
    fn pop(&mut self) -> Option<Vec<u8>> {
        let mut signals = self.signals.lock().unwrap();
        if let Some(list) = signals.get_mut(&self.signal_name) {
            if !list.is_empty() {
                let (event_id, payload) = list.remove(0);
                self.clock.advance_past(event_id);
                return Some(payload);
            }
        }
        None
    }

    pub async fn recv(&mut self) -> Option<Vec<u8>> {
        poll_fn(|cx| match self.pop() {
            Some(payload) => Poll::Ready(Some(payload)),
            None => {
                // Park the real waker keyed by signal name so `add_signal` re-polls this
                // task when a matching signal is delivered mid-pump. Dedup by `will_wake`
                // so repeated polls of the same parked task don't accumulate wakers.
                let mut wakers = self.wakers.lock().unwrap();
                let list = wakers.entry(self.signal_name.clone()).or_default();
                if !list.iter().any(|w| w.will_wake(cx.waker())) {
                    list.push(cx.waker().clone());
                }
                Poll::Pending
            }
        })
        .await
    }

    pub fn try_recv(&mut self) -> Option<Vec<u8>> {
        self.pop()
    }
}

// The former `CancellationChannel` was subsumed by `WorkflowContext::cancelled()`
// (a per-scope future; see the `cancel_scope` module and ADR 0004).

/// Error returned by awaiting a [`CancellableTimer`] that was cancelled before it fired.
///
/// Cancellation is deterministic workflow control flow, not a failure: it is the
/// Rust analogue of Go's `CanceledError` delivered to a cancelled timer future.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("timer was cancelled before it fired")]
pub struct TimerCanceled;

/// A cheap, cloneable handle used to cancel a [`CancellableTimer`].
///
/// Obtain one with [`CancellableTimer::cancel_handle`] before awaiting the timer,
/// then hand it to another `select!` branch or spawned task and call
/// [`cancel`](Self::cancel). Cancelling is idempotent and is a no-op once the timer
/// has fired or been cancelled.
#[derive(Clone)]
pub struct TimerCancelHandle {
    op: Arc<OpEntry>,
}

impl TimerCancelHandle {
    /// The deterministic id of the timer this handle cancels.
    pub fn timer_id(&self) -> &str {
        self.op.op_id()
    }

    /// Whether cancellation has already been requested through this timer.
    pub fn is_canceled(&self) -> bool {
        self.op.is_canceled()
    }

    /// Request cancellation of the timer.
    ///
    /// Submits a `CancelTimer` decision for the timer (driving the timer decision
    /// state machine's cancel transition) and causes the paired [`CancellableTimer`]
    /// future to resolve with [`TimerCanceled`]. Idempotent: repeated calls, or a
    /// call after the timer already fired, do nothing. Cancelling a timer whose
    /// start decision was never submitted (the future was never polled) emits no
    /// decisions at all.
    ///
    /// The `CancelTimer` command is submitted synchronously and in order (like a
    /// marker), so it cannot be reordered relative to surrounding workflow decisions
    /// — a determinism requirement.
    pub fn cancel(&self) {
        self.op.request_cancel();
    }
}

/// A cancellable workflow timer returned by [`WorkflowContext::new_timer`].
///
/// This is a `Future`: awaiting it resolves `Ok(())` when the timer fires and
/// `Err(`[`TimerCanceled`]`)` if it is cancelled first (see
/// [`cancel_handle`](Self::cancel_handle)).
pub struct CancellableTimer {
    future: ScopedOpFuture,
    handle: TimerCancelHandle,
}

impl CancellableTimer {
    /// Obtain a [`TimerCancelHandle`] for this timer.
    ///
    /// Call this *before* awaiting the timer — awaiting consumes the
    /// `CancellableTimer` — then use the returned handle to cancel it from
    /// elsewhere.
    pub fn cancel_handle(&self) -> TimerCancelHandle {
        self.handle.clone()
    }

    /// The deterministic id assigned to this timer.
    pub fn timer_id(&self) -> &str {
        self.handle.timer_id()
    }
}

impl Future for CancellableTimer {
    type Output = Result<(), TimerCanceled>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        // The underlying scope-aware future polls the StartTimer submission
        // first (its first poll registers/claims the timer decision against
        // replay history) and resolves with a cancelled error whether the
        // cancellation came from this timer's handle, its owning scope, or a
        // recorded `TimerCanceled` in history.
        match Pin::new(&mut self.future).poll(cx) {
            // The timer fired.
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(WorkflowError::Cancelled { .. })) => Poll::Ready(Err(TimerCanceled)),
            // Any other resolution is treated as the timer completing.
            Poll::Ready(Err(_)) => Poll::Ready(Ok(())),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// A cheap, cloneable handle used to cancel a [`CancellableActivity`].
///
/// Obtain one with [`CancellableActivity::cancel_handle`] before awaiting the activity,
/// then hand it to another `select!` branch or spawned task and call
/// [`cancel`](Self::cancel). Cancelling is idempotent and is a no-op once the activity
/// has completed or been cancelled.
#[derive(Clone)]
pub struct ActivityCancelHandle {
    op: Arc<OpEntry>,
}

impl ActivityCancelHandle {
    /// The deterministic id of the activity this handle cancels.
    pub fn activity_id(&self) -> &str {
        self.op.op_id()
    }

    /// Whether cancellation has already been requested through this handle.
    pub fn is_canceled(&self) -> bool {
        self.op.is_canceled()
    }

    /// Request cancellation of the activity.
    ///
    /// Submits a `RequestCancelActivityTask` decision for the activity (driving the
    /// activity decision state machine's cancel transition). Whether the paired
    /// [`CancellableActivity`] future then resolves immediately depends on the
    /// activity's `wait_for_cancellation` option. Idempotent: repeated calls, or a call
    /// after the activity already completed, do nothing. Cancelling an activity whose
    /// schedule decision was never submitted (the future was never polled) emits no
    /// decisions at all.
    ///
    /// The `RequestCancelActivityTask` command is submitted synchronously and in order
    /// (like a marker), so it cannot be reordered relative to surrounding workflow
    /// decisions — a determinism requirement.
    pub fn cancel(&self) {
        self.op.request_cancel();
    }
}

/// A cancellable activity returned by [`WorkflowContext::execute_activity_cancellable`].
///
/// This is a `Future`: awaiting it resolves to the activity result
/// (`Result<Vec<u8>, `[`DefaultWorkflowError`]`>`), exactly like
/// [`WorkflowContext::execute_activity`]. A cancelled activity resolves with
/// [`WorkflowError::Cancelled`] — immediately when the activity's
/// [`wait_for_cancellation`](crabdance_core::ActivityOptions::wait_for_cancellation) is
/// `false`, or only once its terminal event arrives when `true`.
pub struct CancellableActivity {
    future: ScopedOpFuture,
    handle: ActivityCancelHandle,
}

impl CancellableActivity {
    /// Obtain an [`ActivityCancelHandle`] for this activity.
    ///
    /// Call this *before* awaiting the activity — awaiting consumes the
    /// `CancellableActivity` — then use the returned handle to cancel it from elsewhere.
    pub fn cancel_handle(&self) -> ActivityCancelHandle {
        self.handle.clone()
    }

    /// The deterministic id assigned to this activity.
    pub fn activity_id(&self) -> &str {
        self.handle.activity_id()
    }
}

impl Future for CancellableActivity {
    type Output = Result<Vec<u8>, DefaultWorkflowError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        // The underlying scope-aware future polls the ScheduleActivity
        // submission first (its first poll registers/claims the decision
        // against replay history — including consuming a recorded
        // cancellation) and handles `wait_for_cancellation` for cancellations
        // from this handle or the owning scope.
        Pin::new(&mut self.future).poll(cx)
    }
}

/// A cheap, cloneable handle used to cancel a [`CancellableChildWorkflow`].
///
/// Obtain one with [`CancellableChildWorkflow::cancel_handle`] before awaiting the
/// child, then hand it to another `select!` branch or spawned task and call
/// [`cancel`](Self::cancel). Cancelling is idempotent and is a no-op once the child
/// has completed or been cancelled.
#[derive(Clone)]
pub struct ChildWorkflowCancelHandle {
    op: Arc<OpEntry>,
}

impl ChildWorkflowCancelHandle {
    /// The workflow id of the child this handle cancels.
    pub fn workflow_id(&self) -> &str {
        self.op.op_id()
    }

    /// Whether cancellation has already been requested through this handle.
    pub fn is_canceled(&self) -> bool {
        self.op.is_canceled()
    }

    /// Request cancellation of the child workflow.
    ///
    /// Drives the child-workflow decision state machine's cancel transition: a
    /// started child emits a child-only `RequestCancelExternalWorkflowExecution`
    /// decision; a child cancelled between its start decision and its started
    /// event follows Go's v0.18.4 hold-and-forward behavior (the cancel decision
    /// is emitted once the started event arrives); a child whose start decision
    /// was never sent emits no decisions at all. Whether the paired
    /// [`CancellableChildWorkflow`] future resolves immediately depends on
    /// `wait_for_cancellation`. Idempotent.
    pub fn cancel(&self) {
        self.op.request_cancel();
    }
}

/// A cancellable child workflow returned by
/// [`WorkflowContext::execute_child_workflow_cancellable`].
///
/// This is a `Future`: awaiting it resolves to the child's result
/// (`Result<Vec<u8>, `[`DefaultWorkflowError`]`>`), exactly like
/// [`WorkflowContext::execute_child_workflow`]. A cancelled child resolves with
/// [`WorkflowError::Cancelled`] — immediately when the child's
/// [`wait_for_cancellation`](crabdance_core::ChildWorkflowOptions::wait_for_cancellation)
/// is `false`, or only once its terminal event arrives when `true`.
pub struct CancellableChildWorkflow {
    future: ScopedOpFuture,
    handle: ChildWorkflowCancelHandle,
}

impl CancellableChildWorkflow {
    /// Obtain a [`ChildWorkflowCancelHandle`] for this child workflow.
    ///
    /// Call this *before* awaiting the child — awaiting consumes the
    /// `CancellableChildWorkflow` — then use the returned handle to cancel it from
    /// elsewhere.
    pub fn cancel_handle(&self) -> ChildWorkflowCancelHandle {
        self.handle.clone()
    }

    /// The workflow id assigned to this child.
    pub fn workflow_id(&self) -> &str {
        self.handle.workflow_id()
    }
}

impl Future for CancellableChildWorkflow {
    type Output = Result<Vec<u8>, DefaultWorkflowError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.future).poll(cx)
    }
}

// Re-export types from future module
pub use crate::future::{ActivityError, DefaultActivityError, DefaultWorkflowError, WorkflowError};

// Workflow logging is native via `tracing` — see WorkflowContext::log_info etc., which
// emit through `tracing` with a replay-aware guard. The previous `Logger`/`ConsoleLogger`
// trait stubs were removed in favor of the ecosystem-standard facade.

// Metrics are emitted natively through the `metrics` facade (see crabdance_worker's
// `metrics` module for the parity metric names). The previous MetricsScope/Counter/
// Timer/Gauge trait stubs were removed in favor of the ecosystem-standard facade.

#[cfg(test)]
mod tests {
    use super::*;
    use crabdance_core::{WorkflowExecution, WorkflowType};

    fn create_test_workflow_info() -> WorkflowInfo {
        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: "test-workflow-123".to_string(),
                run_id: "test-run-456".to_string(),
            },
            workflow_type: WorkflowType {
                name: "TestWorkflow".to_string(),
            },
            task_list: "test-task-list".to_string(),
            start_time: chrono::Utc::now(),
            execution_start_to_close_timeout: std::time::Duration::from_secs(3600),
            task_start_to_close_timeout: std::time::Duration::from_secs(10),
            attempt: 1,
            continued_execution_run_id: None,
            parent_workflow_execution: None,
            cron_schedule: None,
            memo: None,
            search_attributes: None,
            domain: String::new(),
            original_run_id: None,
            parent_workflow_domain: None,
            retry_policy: None,
            first_execution_run_id: None,
            binary_checksum: None,
            decision_started_event_id: 0,
            history_bytes_server: 0,
            history_count: 0,
            total_history_bytes: 0,
            last_completion_result: None,
        }
    }

    #[tokio::test]
    async fn test_get_version_first_execution_returns_max() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);
        ctx.set_replay_mode(false);

        let version = ctx.get_version("test-change", DEFAULT_VERSION, 3);
        assert_eq!(version, 3, "First execution should return max_supported");
    }

    #[tokio::test]
    async fn test_get_version_replay_returns_default() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);
        ctx.set_replay_mode(true);

        let version = ctx.get_version("test-change", DEFAULT_VERSION, 3);
        assert_eq!(
            version, DEFAULT_VERSION,
            "Replay mode should return DEFAULT_VERSION"
        );
    }

    #[tokio::test]
    async fn test_get_version_returns_cached() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);
        ctx.set_replay_mode(false);

        let v1 = ctx.get_version("test-change", DEFAULT_VERSION, 3);
        let v2 = ctx.get_version("test-change", DEFAULT_VERSION, 5);

        // Second call returns cached version, not new max
        assert_eq!(v1, v2, "Should return cached version");
        assert_eq!(v1, 3, "Cached version should be original max_supported");
    }

    #[tokio::test]
    async fn test_get_version_different_change_ids_independent() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);
        ctx.set_replay_mode(false);

        let v1 = ctx.get_version("change-1", DEFAULT_VERSION, 2);
        let v2 = ctx.get_version("change-2", DEFAULT_VERSION, 5);

        assert_eq!(v1, 2, "First change ID should return its max");
        assert_eq!(v2, 5, "Second change ID should return its max");
    }

    #[test]
    #[should_panic(expected = "removed support of version")]
    fn test_get_version_panics_if_version_too_low() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);

        // Simulate replayed version = 0
        let mut versions = HashMap::new();
        versions.insert("test-change".to_string(), 0);
        ctx.set_change_versions(versions);

        // Min supported is now 1, should panic
        ctx.get_version("test-change", 1, 3);
    }

    #[test]
    #[should_panic(expected = "too old to support version")]
    fn test_get_version_panics_if_version_too_high() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);

        // Simulate replayed version = 5
        let mut versions = HashMap::new();
        versions.insert("test-change".to_string(), 5);
        ctx.set_change_versions(versions);

        // Max supported is now 3, should panic
        ctx.get_version("test-change", DEFAULT_VERSION, 3);
    }

    #[tokio::test]
    async fn test_get_version_validates_cached_version_on_each_call() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);

        // First call with wide range
        ctx.set_replay_mode(false);
        let v1 = ctx.get_version("test-change", DEFAULT_VERSION, 5);
        assert_eq!(v1, 5);

        // Second call with same range - should work
        let v2 = ctx.get_version("test-change", DEFAULT_VERSION, 5);
        assert_eq!(v2, 5);

        // Verify cached version is still within an even wider range
        let v3 = ctx.get_version("test-change", DEFAULT_VERSION, 10);
        assert_eq!(v3, 5, "Should return cached version even with wider range");
    }

    #[tokio::test]
    async fn test_default_version_handling() {
        let workflow_info = create_test_workflow_info();
        let ctx = WorkflowContext::new(workflow_info);
        ctx.set_replay_mode(true);

        // DEFAULT_VERSION should be valid in range
        let version = ctx.get_version("test-change", DEFAULT_VERSION, 3);
        assert_eq!(version, DEFAULT_VERSION);

        // Verify it got cached
        let version2 = ctx.get_version("test-change", DEFAULT_VERSION, 3);
        assert_eq!(version2, DEFAULT_VERSION);
    }
}
