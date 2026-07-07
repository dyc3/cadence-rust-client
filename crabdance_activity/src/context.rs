//! Activity context and functions for authoring activities.
//!
//! This module provides the API for implementing activities including
//! heartbeats, context access, and activity information.

use crabdance_core::{
    DataConverter, JsonDataConverter, PropagationContext, ResourceContext, RetryPolicy,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The worker-side backend an [`ActivityContext`] delegates to for live
/// interactions with a running activity task.
///
/// The worker implements this and injects it into the context; the test suite
/// and local activities leave it absent, in which case heartbeats are dropped and
/// cancellation always reports `false`. Activity authors call the equivalent
/// methods on [`ActivityContext`] rather than this trait directly.
pub trait ActivityRuntime: Send + Sync {
    /// Forward a heartbeat (with optional progress details) to the worker, which
    /// relays it to the Cadence server.
    fn record_heartbeat(&self, details: Option<Vec<u8>>);

    /// Whether the server has requested cancellation of this activity. The worker
    /// learns of cancellation through heartbeat responses.
    fn is_cancelled(&self) -> bool;
}

/// Handle passed to every activity, exposing the activity's metadata and its
/// live channels to the worker: heartbeating, cancellation and worker-shutdown
/// signals, deadlines, injected resources, logging, and metrics.
///
/// The worker constructs one per activity task and passes it as the first
/// argument to your `#[activity]` function. It is cheap to [`Clone`] (all
/// interior state is shared behind `Arc`s).
#[derive(Clone)]
pub struct ActivityContext {
    activity_info: ActivityInfo,
    deadline: Option<Instant>,
    worker_stop_channel: Option<tokio::sync::watch::Receiver<bool>>,
    runtime: Option<std::sync::Arc<dyn ActivityRuntime>>,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    // Configured payload converter (the worker injects its own; defaults to JSON)
    converter: Arc<dyn DataConverter>,
    // Trace context / baggage extracted from the activity task's header through
    // the worker's configured `ContextPropagator`s (Go propagates the header
    // into the activity's `context.Context`). Empty when no propagators are
    // configured or the task carried no header.
    propagation: PropagationContext,
}

impl ActivityContext {
    /// Build a context for a normal (server-dispatched) activity task from its
    /// [`ActivityInfo`] and the worker's [`ActivityRuntime`]. The worker calls
    /// this; pass `None` for the runtime to get a detached context (heartbeats are
    /// dropped and cancellation reports `false`), as the test suite does.
    pub fn new(
        activity_info: ActivityInfo,
        runtime: Option<std::sync::Arc<dyn ActivityRuntime>>,
    ) -> Self {
        Self {
            deadline: activity_info.deadline,
            worker_stop_channel: None,
            activity_info,
            runtime,
            resources: None,
            converter: Arc::new(JsonDataConverter),
            propagation: PropagationContext::new(),
        }
    }

    /// Create a new activity context for a local activity execution
    ///
    /// Local activities are executed synchronously in the workflow worker process,
    /// so they don't have task tokens or heartbeat capabilities.
    pub fn new_for_local_activity(
        workflow_info: crabdance_core::WorkflowInfo,
        activity_type: String,
        activity_id: String,
        attempt: i32,
        scheduled_time: std::time::SystemTime,
    ) -> Self {
        use std::time::{Duration, UNIX_EPOCH};

        // Convert SystemTime to chrono::DateTime
        let scheduled_time_chrono = {
            let duration_since_epoch = scheduled_time
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::from_secs(0));
            let secs = duration_since_epoch.as_secs() as i64;
            let nanos = duration_since_epoch.subsec_nanos();
            chrono::DateTime::from_timestamp(secs, nanos).unwrap_or_else(chrono::Utc::now)
        };

        let activity_info = ActivityInfo {
            task_token: Vec::new(), // Local activities don't have task tokens
            workflow_execution: WorkflowExecution {
                workflow_id: workflow_info.workflow_execution.workflow_id,
                run_id: workflow_info.workflow_execution.run_id,
            },
            activity_id,
            activity_type,
            attempt,
            scheduled_time: scheduled_time_chrono,
            started_time: chrono::Utc::now(),
            deadline: None, // Set by executor based on timeout
            heartbeat_timeout: Duration::from_secs(0), // Local activities don't heartbeat
            heartbeat_details: None,
        };

        Self {
            deadline: None,
            worker_stop_channel: None,
            activity_info,
            runtime: None, // Local activities don't have runtime
            resources: None,
            converter: Arc::new(JsonDataConverter),
            propagation: PropagationContext::new(),
        }
    }

    /// Like [`new_for_local_activity`](Self::new_for_local_activity), but also
    /// makes the worker's typed resource set available to the local activity (so
    /// resource-guard arguments resolve).
    pub fn new_for_local_activity_with_resources(
        workflow_info: crabdance_core::WorkflowInfo,
        activity_type: String,
        activity_id: String,
        attempt: i32,
        scheduled_time: std::time::SystemTime,
        resources: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        let mut ctx = Self::new_for_local_activity(
            workflow_info,
            activity_type,
            activity_id,
            attempt,
            scheduled_time,
        );
        ctx.resources = Some(resources);
        ctx
    }

    /// Build a context for a server-dispatched activity as in
    /// [`new`](Self::new), additionally attaching the worker's typed resource set
    /// so resource-guard arguments resolve.
    pub fn with_resources(
        activity_info: ActivityInfo,
        runtime: Option<std::sync::Arc<dyn ActivityRuntime>>,
        resources: Arc<dyn std::any::Any + Send + Sync>,
    ) -> Self {
        Self {
            deadline: activity_info.deadline,
            worker_stop_channel: None,
            activity_info,
            runtime,
            resources: Some(resources),
            converter: Arc::new(JsonDataConverter),
            propagation: PropagationContext::new(),
        }
    }

    /// Inject the configured payload converter (the worker calls this to thread
    /// its `DataConverter` into activity code; defaults to JSON otherwise).
    pub fn with_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.converter = converter;
        self
    }

    /// Set the propagated trace context / baggage extracted from the activity
    /// task's header (the worker calls this after running the task header
    /// through its configured `ContextPropagator`s).
    pub fn set_propagation_context(&mut self, propagation: PropagationContext) {
        self.propagation = propagation;
    }

    /// The propagated trace context / baggage available to this activity —
    /// e.g. a W3C `traceparent` set at StartWorkflow and carried through the
    /// workflow's outbound activity header. Empty when the worker has no
    /// propagators configured or the task carried no header.
    pub fn propagation_context(&self) -> &PropagationContext {
        &self.propagation
    }

    /// Borrow the configured payload converter, used to decode this activity's
    /// input and encode its result.
    pub fn converter(&self) -> &dyn DataConverter {
        self.converter.as_ref()
    }

    /// Clone the configured payload converter. Used by the `#[activity]` macro
    /// to encode/decode payloads through the seam.
    pub fn converter_arc(&self) -> Arc<dyn DataConverter> {
        self.converter.clone()
    }

    /// Wire in the worker's shutdown-notification channel. The worker calls this;
    /// it backs [`is_worker_stopping`](Self::is_worker_stopping) and
    /// [`worker_stopping`](Self::worker_stopping).
    pub fn set_worker_stop_channel(&mut self, channel: tokio::sync::watch::Receiver<bool>) {
        self.worker_stop_channel = Some(channel);
    }

    /// Attach an [`ActivityRuntime`] to a context built for a local activity, so
    /// [`is_cancelled`](Self::is_cancelled) reflects a worker-requested
    /// cancellation (Go's local-activity context cancellation). Regular
    /// server-dispatched activities receive their runtime at construction; this
    /// exists for the local-activity path, whose constructor leaves it unset.
    pub fn set_runtime(&mut self, runtime: std::sync::Arc<dyn ActivityRuntime>) {
        self.runtime = Some(runtime);
    }

    /// The immutable [`ActivityInfo`] for this task — IDs, type, attempt number,
    /// timestamps, timeouts, and any heartbeat details carried over from a
    /// previous attempt.
    pub fn get_info(&self) -> &ActivityInfo {
        &self.activity_info
    }

    /// Report liveness to the Cadence server, optionally attaching opaque progress
    /// `details`.
    ///
    /// Any activity that runs longer than its heartbeat timeout **must** call this
    /// periodically or the server will consider it dead and retry it. Heartbeating
    /// serves two purposes: it proves the activity is still alive, and it is the
    /// only channel over which cancellation is delivered — the return value carries
    /// no data, but the worker observes the server's cancellation request through
    /// the heartbeat response, after which [`is_cancelled`](Self::is_cancelled)
    /// flips to `true`. The `details` you pass are persisted and handed back via
    /// [`get_heartbeat_details`](Self::get_heartbeat_details) on the next attempt,
    /// letting a retried activity resume from its last checkpoint.
    ///
    /// No-op when the context has no [`ActivityRuntime`] (local activities, test
    /// suite).
    pub fn record_heartbeat(&self, details: Option<&[u8]>) {
        if let Some(runtime) = &self.runtime {
            runtime.record_heartbeat(details.map(|d| d.to_vec()));
        }
    }

    /// Whether a previous attempt of this activity recorded heartbeat details.
    /// Check this at the top of an activity to decide whether to resume from a
    /// checkpoint (see [`get_heartbeat_details`](Self::get_heartbeat_details)).
    pub fn has_heartbeat_details(&self) -> bool {
        self.activity_info.heartbeat_details.is_some()
    }

    /// The heartbeat `details` recorded by the most recent previous attempt, if
    /// any. Decode these to resume long-running work where the last attempt left
    /// off instead of starting over.
    pub fn get_heartbeat_details(&self) -> Option<&[u8]> {
        self.activity_info.heartbeat_details.as_deref()
    }

    /// The raw worker-shutdown watch channel, if wired. Prefer
    /// [`is_worker_stopping`](Self::is_worker_stopping) for a one-shot check or
    /// [`worker_stopping`](Self::worker_stopping) to await shutdown; reach for the
    /// channel only when you need to `select!` on it alongside your own receivers.
    pub fn get_worker_stop_channel(&self) -> Option<&tokio::sync::watch::Receiver<bool>> {
        self.worker_stop_channel.as_ref()
    }

    /// Whether the worker has begun shutting down.
    ///
    /// A long-running activity can poll this to wind down early. Returns `false`
    /// when no worker-stop channel is wired (e.g. under the test suite).
    pub fn is_worker_stopping(&self) -> bool {
        self.worker_stop_channel
            .as_ref()
            .map(|rx| *rx.borrow())
            .unwrap_or(false)
    }

    /// Resolve once the worker begins shutting down — the ergonomic analogue of
    /// Go's `GetWorkerStopChannel(ctx)` closure (`internal/activity.go`).
    ///
    /// A long-running activity can `select!` on this to abandon its work and
    /// return before the worker's `worker_stop_timeout` elapses and forcibly
    /// aborts it. If no worker-stop channel is wired (e.g. a local activity or a
    /// test-suite context) this never resolves, matching Go's nil-channel receive
    /// (which blocks forever).
    pub async fn worker_stopping(&self) {
        match &self.worker_stop_channel {
            Some(rx) => {
                // `wait_for` returns immediately when the predicate already holds,
                // and resolves when it next holds. A dropped sender (the worker is
                // gone) is itself a shutdown signal, so treat the error as "stopping".
                let _ = rx.clone().wait_for(|stopping| *stopping).await;
            }
            None => std::future::pending().await,
        }
    }

    /// Whether the server has requested cancellation of this activity.
    ///
    /// Cancellation is delivered through heartbeat responses, so this only becomes
    /// `true` after the activity has [heartbeated](Self::record_heartbeat) —
    /// non-heartbeating activities never observe it. A cooperative long-running
    /// activity should poll this between units of work and return promptly (with a
    /// canceled/retryable error) once it flips. Always `false` when no
    /// [`ActivityRuntime`] is wired (local activities, test suite).
    pub fn is_cancelled(&self) -> bool {
        if let Some(runtime) = &self.runtime {
            return runtime.is_cancelled();
        }
        false
    }

    /// The instant by which this activity must complete (derived from its
    /// start-to-close / schedule-to-close timeouts), or `None` if no deadline was
    /// supplied. See [`get_remaining_time`](Self::get_remaining_time) for the
    /// time left.
    pub fn get_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// The time remaining until the [deadline](Self::get_deadline), saturating at
    /// zero once it has passed; `None` when there is no deadline. Useful to size
    /// internal timeouts so the activity gives up before the server does.
    pub fn get_remaining_time(&self) -> Option<Duration> {
        self.deadline.map(|d| {
            let now = Instant::now();
            if d > now {
                d - now
            } else {
                Duration::from_secs(0)
            }
        })
    }

    /// A [`Logger`] for emitting diagnostics from activity code. The default
    /// implementation writes to stdout/stderr.
    pub fn get_logger(&self) -> Box<dyn Logger> {
        Box::new(ConsoleLogger)
    }

    /// A [`MetricsScope`] for recording counters, timers, and gauges from activity
    /// code. The default implementation discards everything.
    pub fn get_metrics_scope(&self) -> Box<dyn MetricsScope> {
        Box::new(NoopMetricsScope)
    }

    /// Borrow a typed value of type `R` from the worker's resource set, if one was
    /// registered and its type matches. This is the manual counterpart to a
    /// [`FromResources`](crabdance_core::FromResources) guard argument on an
    /// `#[activity]` function; returns `None` when no resources are attached or the
    /// type does not match.
    pub fn resources<R: 'static>(&self) -> Option<&R> {
        self.resources
            .as_ref()
            .and_then(|resources| resources.downcast_ref::<R>())
    }

    /// Wrap this activity's resource set as a [`ResourceContext`] for use with
    /// [`FromResources`](crabdance_core::FromResources) guards; `None` when no
    /// resources are attached. The `#[activity]` macro calls this when resolving
    /// guard arguments.
    pub fn resource_context(&self) -> Option<ResourceContext<'_>> {
        self.resources
            .as_ref()
            .map(|resources| ResourceContext::Activity {
                resources: resources.as_ref(),
            })
    }
}

/// Immutable metadata describing the activity task the worker is currently
/// running, obtained via [`ActivityContext::get_info`].
#[derive(Debug, Clone)]
pub struct ActivityInfo {
    /// Unique ID of this activity within its workflow execution. Stable across
    /// retries, so it makes a good idempotency key.
    pub activity_id: String,
    /// The registered activity type name (the `name = "..."` from `#[activity]`,
    /// or the function name).
    pub activity_type: String,
    /// Opaque token identifying this task to the server. Needed to complete the
    /// activity asynchronously via the client's `complete_activity`.
    pub task_token: Vec<u8>,
    /// The workflow execution that scheduled this activity.
    pub workflow_execution: WorkflowExecution,
    /// 1-based attempt number; greater than 1 means this activity is being retried.
    pub attempt: i32,
    /// When the server scheduled this activity task.
    pub scheduled_time: chrono::DateTime<chrono::Utc>,
    /// When this worker started executing this attempt.
    pub started_time: chrono::DateTime<chrono::Utc>,
    /// Local deadline by which this attempt must finish, if a timeout was set;
    /// mirrored by [`ActivityContext::get_deadline`].
    pub deadline: Option<Instant>,
    /// Configured heartbeat timeout; the activity must
    /// [heartbeat](ActivityContext::record_heartbeat) more often than this. Zero
    /// means heartbeating is not required.
    pub heartbeat_timeout: Duration,
    /// Heartbeat details recorded by the previous attempt, if any — the raw bytes
    /// behind [`ActivityContext::get_heartbeat_details`].
    pub heartbeat_details: Option<Vec<u8>>,
}

/// Identifies a running workflow instance by its workflow ID and the server-
/// assigned run ID of the current run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowExecution {
    /// Caller-chosen workflow ID, unique among open executions in the domain.
    pub workflow_id: String,
    /// Server-assigned ID of this particular run (changes on continue-as-new/retry).
    pub run_id: String,
}

impl WorkflowExecution {
    /// Construct a [`WorkflowExecution`] from a workflow ID and run ID.
    pub fn new(workflow_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self {
            workflow_id: workflow_id.into(),
            run_id: run_id.into(),
        }
    }
}

/// Options controlling how a workflow schedules and runs an activity — its target
/// task list, the four Cadence activity timeouts, and its retry policy.
#[derive(Debug, Clone)]
pub struct ActivityOptions {
    /// Registered activity type name to invoke.
    pub name: String,
    /// Task list the activity is dispatched to (which worker pool runs it).
    pub task_list: String,
    /// Maximum total time from scheduling to completion, across all attempts.
    pub schedule_to_close_timeout: Duration,
    /// Maximum time the task may sit queued before a worker starts it.
    pub schedule_to_start_timeout: Duration,
    /// Maximum time for a single attempt, from start to completion.
    pub start_to_close_timeout: Duration,
    /// Maximum gap allowed between heartbeats before the attempt is timed out.
    pub heartbeat_timeout: Duration,
    /// Retry policy for failed attempts; `None` uses the server default.
    pub retry_policy: Option<RetryPolicy>,
    /// Disable the per-activity health/metrics (EKG) reporting.
    pub disable_ekg: bool,
}

impl Default for ActivityOptions {
    fn default() -> Self {
        Self {
            name: String::new(),
            task_list: String::new(),
            schedule_to_close_timeout: Duration::from_secs(0),
            schedule_to_start_timeout: Duration::from_secs(0),
            start_to_close_timeout: Duration::from_secs(0),
            heartbeat_timeout: Duration::from_secs(0),
            retry_policy: None,
            disable_ekg: false,
        }
    }
}

/// Error indicating activity result is pending (async completion).
///
/// An activity can return this to indicate it will complete asynchronously, then be
/// completed later via `Client::complete_activity` / `complete_activity_by_id`.
///
/// The canonical mechanism honored by the worker is
/// `crabdance_workflow::ActivityError::result_pending()` (the activity's error type);
/// this marker is retained for convenience.
#[derive(Debug, thiserror::Error)]
#[error("Activity result is pending - will be completed asynchronously")]
pub struct ErrResultPending;

/// Structured logging sink handed to activities via
/// [`ActivityContext::get_logger`]. Implement it to route activity logs into your
/// own logging stack.
pub trait Logger: Send + Sync {
    /// Log at debug level.
    fn debug(&self, msg: &str);
    /// Log at info level.
    fn info(&self, msg: &str);
    /// Log at warning level.
    fn warn(&self, msg: &str);
    /// Log at error level.
    fn error(&self, msg: &str);
}

/// Console logger implementation
struct ConsoleLogger;

impl Logger for ConsoleLogger {
    fn debug(&self, msg: &str) {
        println!("[DEBUG] {}", msg);
    }

    fn info(&self, msg: &str) {
        println!("[INFO] {}", msg);
    }

    fn warn(&self, msg: &str) {
        println!("[WARN] {}", msg);
    }

    fn error(&self, msg: &str) {
        eprintln!("[ERROR] {}", msg);
    }
}

/// Metrics sink handed to activities via [`ActivityContext::get_metrics_scope`].
/// Implement it (and [`Counter`]/[`Timer`]/[`Gauge`]) to emit activity metrics
/// into your own telemetry system.
pub trait MetricsScope: Send + Sync {
    /// Obtain a named [`Counter`].
    fn counter(&self, name: &str) -> Box<dyn Counter>;
    /// Obtain a named [`Timer`].
    fn timer(&self, name: &str) -> Box<dyn Timer>;
    /// Obtain a named [`Gauge`].
    fn gauge(&self, name: &str) -> Box<dyn Gauge>;
}

/// A monotonically increasing metric.
pub trait Counter: Send + Sync {
    /// Increment the counter by `delta`.
    fn inc(&self, delta: i64);
}

/// A metric that records durations of timed operations.
pub trait Timer: Send + Sync {
    /// Record a single observed `duration`.
    fn record(&self, duration: Duration);
}

/// A metric that tracks an instantaneous value.
pub trait Gauge: Send + Sync {
    /// Set the gauge to `value`.
    fn update(&self, value: f64);
}

/// Noop metrics scope
struct NoopMetricsScope;

impl MetricsScope for NoopMetricsScope {
    fn counter(&self, _name: &str) -> Box<dyn Counter> {
        Box::new(NoopCounter)
    }

    fn timer(&self, _name: &str) -> Box<dyn Timer> {
        Box::new(NoopTimer)
    }

    fn gauge(&self, _name: &str) -> Box<dyn Gauge> {
        Box::new(NoopGauge)
    }
}

struct NoopCounter;
impl Counter for NoopCounter {
    fn inc(&self, _delta: i64) {}
}

struct NoopTimer;
impl Timer for NoopTimer {
    fn record(&self, _duration: Duration) {}
}

struct NoopGauge;
impl Gauge for NoopGauge {
    fn update(&self, _value: f64) {}
}

/// Free-function form of [`ActivityContext::get_info`], mirroring the Go client's
/// package-level `activity.GetInfo`.
pub fn get_info(ctx: &ActivityContext) -> &ActivityInfo {
    ctx.get_info()
}

/// Free-function form of [`ActivityContext::record_heartbeat`] (details always
/// present), mirroring Go's `activity.RecordHeartbeat`.
pub fn record_heartbeat(ctx: &ActivityContext, details: &[u8]) {
    ctx.record_heartbeat(Some(details));
}

/// Free-function form of [`ActivityContext::has_heartbeat_details`].
pub fn has_heartbeat_details(ctx: &ActivityContext) -> bool {
    ctx.has_heartbeat_details()
}

/// Free-function form of [`ActivityContext::get_heartbeat_details`].
pub fn get_heartbeat_details(ctx: &ActivityContext) -> Option<&[u8]> {
    ctx.get_heartbeat_details()
}

/// Free-function form of [`ActivityContext::get_logger`].
pub fn get_logger(ctx: &ActivityContext) -> Box<dyn Logger> {
    ctx.get_logger()
}

/// Free-function form of [`ActivityContext::get_metrics_scope`].
pub fn get_metrics_scope(ctx: &ActivityContext) -> Box<dyn MetricsScope> {
    ctx.get_metrics_scope()
}

/// Free-function form of [`ActivityContext::get_worker_stop_channel`].
pub fn get_worker_stop_channel(
    ctx: &ActivityContext,
) -> Option<&tokio::sync::watch::Receiver<bool>> {
    ctx.get_worker_stop_channel()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    use super::*;

    /// A fake [`ActivityRuntime`] that records heartbeats in-memory and lets
    /// tests flip cancellation directly, mirroring the worker's real
    /// `ActivityRuntimeImpl` (`crabdance_worker::handlers::activity`) without
    /// pulling in the worker crate.
    #[derive(Default)]
    struct FakeRuntime {
        heartbeats: Mutex<Vec<Option<Vec<u8>>>>,
        cancelled: AtomicBool,
    }

    impl FakeRuntime {
        fn recorded_heartbeats(&self) -> Vec<Option<Vec<u8>>> {
            self.heartbeats.lock().unwrap().clone()
        }

        fn set_cancelled(&self, cancelled: bool) {
            self.cancelled.store(cancelled, Ordering::Relaxed);
        }
    }

    impl ActivityRuntime for FakeRuntime {
        fn record_heartbeat(&self, details: Option<Vec<u8>>) {
            self.heartbeats.lock().unwrap().push(details);
        }

        fn is_cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Relaxed)
        }
    }

    fn activity_info_with(
        attempt: i32,
        deadline: Option<Instant>,
        heartbeat_details: Option<Vec<u8>>,
    ) -> ActivityInfo {
        ActivityInfo {
            activity_id: "a".to_string(),
            activity_type: "T".to_string(),
            task_token: Vec::new(),
            workflow_execution: WorkflowExecution::new("wf", "run"),
            attempt,
            scheduled_time: chrono::Utc::now(),
            started_time: chrono::Utc::now(),
            deadline,
            heartbeat_timeout: Duration::from_secs(0),
            heartbeat_details,
        }
    }

    fn test_context() -> ActivityContext {
        ActivityContext::new(activity_info_with(1, None, None), None)
    }

    #[tokio::test]
    async fn worker_stopping_reflects_the_signal() {
        let mut ctx = test_context();
        assert!(!ctx.is_worker_stopping());

        let (tx, rx) = tokio::sync::watch::channel(false);
        ctx.set_worker_stop_channel(rx);
        assert!(!ctx.is_worker_stopping());

        tx.send(true).expect("send worker-stop signal");
        assert!(ctx.is_worker_stopping());
        // Once signalled, `worker_stopping()` resolves promptly.
        tokio::time::timeout(Duration::from_secs(1), ctx.worker_stopping())
            .await
            .expect("worker_stopping resolves after the signal");
    }

    #[tokio::test]
    async fn worker_stopping_without_channel_never_resolves() {
        let ctx = test_context();
        assert!(!ctx.is_worker_stopping());
        // With no worker-stop channel wired, the future never resolves — matching
        // Go's receive on a nil channel (blocks forever).
        assert!(
            tokio::time::timeout(Duration::from_millis(50), ctx.worker_stopping())
                .await
                .is_err(),
            "worker_stopping must not resolve when no channel is wired"
        );
    }

    #[test]
    fn record_heartbeat_forwards_details_to_the_runtime() {
        let runtime = Arc::new(FakeRuntime::default());
        let ctx = ActivityContext::new(activity_info_with(1, None, None), Some(runtime.clone()));

        ctx.record_heartbeat(Some(b"progress-1"));
        ctx.record_heartbeat(None);

        assert_eq!(
            runtime.recorded_heartbeats(),
            vec![Some(b"progress-1".to_vec()), None],
            "both the Some(details) and None forwarding branches must reach the runtime verbatim"
        );
    }

    #[test]
    fn record_heartbeat_without_runtime_is_a_silent_no_op() {
        let ctx = test_context();
        // No runtime wired (as for local activities / the test suite): this must
        // not panic, and there is nothing further to observe.
        ctx.record_heartbeat(Some(b"ignored"));
        ctx.record_heartbeat(None);
    }

    #[test]
    fn is_cancelled_without_runtime_is_always_false() {
        let ctx = test_context();
        assert!(!ctx.is_cancelled());
    }

    #[test]
    fn is_cancelled_reflects_the_runtime_flag() {
        let runtime = Arc::new(FakeRuntime::default());
        let ctx = ActivityContext::new(activity_info_with(1, None, None), Some(runtime.clone()));

        assert!(!ctx.is_cancelled());
        runtime.set_cancelled(true);
        assert!(ctx.is_cancelled());
    }

    #[test]
    fn get_remaining_time_is_none_without_a_deadline() {
        let ctx = test_context();
        assert_eq!(ctx.get_remaining_time(), None);
    }

    #[test]
    fn get_remaining_time_reports_positive_time_before_the_deadline() {
        let deadline = Instant::now() + Duration::from_secs(10);
        let ctx = ActivityContext::new(activity_info_with(1, Some(deadline), None), None);

        let remaining = ctx
            .get_remaining_time()
            .expect("deadline was set, so remaining time must be Some");
        assert!(remaining > Duration::from_secs(0));
        assert!(remaining <= Duration::from_secs(10));
    }

    #[test]
    fn get_remaining_time_saturates_at_zero_past_the_deadline() {
        let deadline = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        let ctx = ActivityContext::new(activity_info_with(1, Some(deadline), None), None);

        assert_eq!(ctx.get_remaining_time(), Some(Duration::from_secs(0)));
    }

    #[test]
    fn resources_returns_none_when_none_are_attached() {
        let ctx = test_context();
        assert!(ctx.resources::<String>().is_none());
        assert!(ctx.resource_context().is_none());
    }

    #[test]
    fn new_for_local_activity_falls_back_to_the_epoch_for_pre_epoch_scheduled_times() {
        let workflow_info = crabdance_core::WorkflowInfo {
            workflow_execution: crabdance_core::WorkflowExecution {
                workflow_id: "wf".to_string(),
                run_id: "run".to_string(),
            },
            workflow_type: crabdance_core::WorkflowType {
                name: "T".to_string(),
            },
            task_list: "tl".to_string(),
            start_time: chrono::Utc::now(),
            execution_start_to_close_timeout: Duration::from_secs(0),
            task_start_to_close_timeout: Duration::from_secs(0),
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
        };

        // A SystemTime before the Unix epoch makes `duration_since(UNIX_EPOCH)`
        // fail; the pre-epoch fallback should land on the epoch itself rather than
        // propagating the error or panicking.
        let pre_epoch = std::time::UNIX_EPOCH - Duration::from_secs(1);

        let ctx = ActivityContext::new_for_local_activity(
            workflow_info,
            "activity_type".to_string(),
            "activity_id".to_string(),
            1,
            pre_epoch,
        );

        assert_eq!(
            ctx.get_info().scheduled_time,
            chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap(),
            "pre-epoch scheduled_time should fall back to the Unix epoch"
        );
    }

    #[test]
    fn heartbeat_details_resume_across_retry_attempts() {
        // Simulate attempt 1 recording a checkpoint via heartbeat.
        let runtime = Arc::new(FakeRuntime::default());
        let attempt_1 =
            ActivityContext::new(activity_info_with(1, None, None), Some(runtime.clone()));
        assert!(!attempt_1.has_heartbeat_details());
        assert_eq!(attempt_1.get_heartbeat_details(), None);

        attempt_1.record_heartbeat(Some(b"checkpoint-1"));

        // The worker persists the most recent heartbeat details server-side and
        // hands them back on the next attempt's `ActivityInfo`.
        let last_heartbeat = runtime
            .recorded_heartbeats()
            .pop()
            .flatten()
            .expect("attempt 1 recorded a heartbeat");

        let attempt_2 = ActivityContext::new(
            activity_info_with(2, None, Some(last_heartbeat.clone())),
            None,
        );

        assert!(attempt_2.has_heartbeat_details());
        assert_eq!(
            attempt_2.get_heartbeat_details(),
            Some(last_heartbeat.as_slice())
        );
        assert_eq!(attempt_2.get_info().attempt, 2);
    }
}
