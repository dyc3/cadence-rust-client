//! Local activity executor for running local activities in-process.
//!
//! This module provides the executor for local activities, which runs
//! activities synchronously in the workflow worker process without
//! scheduling through the Cadence server.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crabdance_activity::{ActivityContext, ActivityRuntime};
use crabdance_core::{ContextPropagator, DataConverter, JsonDataConverter, RetryPolicy};

use crate::autoscaler::{RateLimiter, UNLIMITED_RPS};
use crate::local_activity_queue::{
    LocalActivityCancellation, LocalActivityQueue, LocalActivityResult, LocalActivityTask,
};
use crate::registry::{ActivityError, Registry};
use crate::shutdown::TaskTracker;

/// Default ceiling on concurrently-executing local activities, matching the
/// worker option default (`max_concurrent_local_activity_execution_size`).
const DEFAULT_MAX_CONCURRENT_LOCAL_ACTIVITIES: usize = 1000;

/// Minimal [`ActivityRuntime`] for a local activity, backing its
/// `ActivityContext::is_cancelled()` from the task's cancellation latch (Go
/// cancels the local activity's `context.Context`). Local activities don't
/// heartbeat, so [`record_heartbeat`](ActivityRuntime::record_heartbeat) is a
/// no-op.
struct LocalActivityRuntime {
    cancel: LocalActivityCancellation,
}

impl ActivityRuntime for LocalActivityRuntime {
    fn record_heartbeat(&self, _details: Option<Vec<u8>>) {}

    fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// Shared, `'static` execution state cloned into every spawned local-activity
/// task. Splitting this out of [`LocalActivityExecutor`] lets each task run
/// independently (and concurrently) without borrowing the executor.
struct ExecutionContext {
    registry: Arc<dyn Registry>,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    data_converter: Arc<dyn DataConverter>,
    /// Worker-stop signal threaded into each local `ActivityContext` so a
    /// long-running local activity can observe shutdown (Go's `WorkerStopChannel`).
    worker_stop_channel: Option<tokio::sync::watch::Receiver<bool>>,
    /// The worker's configured context propagators, used to extract the
    /// propagation context from the task's workflow-supplied `header` into each
    /// local `ActivityContext` (Go runs `contextPropagators` over
    /// `localActivityTask.header` in `executeLocalActivity`).
    context_propagators: Vec<Arc<dyn ContextPropagator>>,
}

/// Local activity executor
///
/// Polls local activity tasks from the queue and executes them using
/// the activity registry. Results are sent back to the workflow via
/// the task's result channel.
///
/// Tasks execute concurrently, bounded by a semaphore sized to
/// `max_concurrent_local_activity_execution_size`, and paced by a rate limiter
/// wired to `worker_local_activities_per_second`. Each task — including its
/// retry backoff — runs on its own spawned tokio task, so a slow activity or a
/// task sitting in retry backoff never stalls unrelated local activities.
/// Mirrors Go's `LocalActivityWorker` `baseWorker` (task permit + `taskLimiter`,
/// one goroutine per `processTask`).
pub struct LocalActivityExecutor {
    ctx: Arc<ExecutionContext>,
    queue: LocalActivityQueue,
    /// Bounds the number of concurrently-executing local activities.
    concurrency: Arc<Semaphore>,
    /// Paces task dispatch to `worker_local_activities_per_second`.
    rate_limiter: Arc<RateLimiter>,
    /// When set, spawned local-activity executions are registered here so worker
    /// stop can drain them alongside the decision/activity executions (issue #59).
    task_tracker: Option<TaskTracker>,
}

impl LocalActivityExecutor {
    /// Create a new local activity executor
    pub fn new(
        registry: Arc<dyn Registry>,
        queue: LocalActivityQueue,
        resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        Self {
            ctx: Arc::new(ExecutionContext {
                registry,
                resources,
                data_converter: Arc::new(JsonDataConverter),
                worker_stop_channel: None,
                context_propagators: Vec::new(),
            }),
            queue,
            concurrency: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_LOCAL_ACTIVITIES)),
            rate_limiter: Arc::new(RateLimiter::new(UNLIMITED_RPS)),
            task_tracker: None,
        }
    }

    /// Register spawned local-activity executions on the shared [`TaskTracker`] so
    /// worker stop drains them within `worker_stop_timeout` (issue #59). Without a
    /// tracker set, executions are spawned detached (unchanged behaviour).
    pub fn with_task_tracker(mut self, tracker: TaskTracker) -> Self {
        self.task_tracker = Some(tracker);
        self
    }

    /// Thread the worker-stop signal into every local `ActivityContext` this
    /// executor builds, so a long-running local activity can observe shutdown.
    pub fn with_worker_stop_channel(mut self, channel: tokio::sync::watch::Receiver<bool>) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("worker stop channel must be set before the executor is shared")
            .worker_stop_channel = Some(channel);
        self
    }

    /// Configure the worker's context propagators, used to extract the
    /// propagation context carried on each task's workflow-supplied `header`
    /// into the local `ActivityContext` — so `ctx.propagation_context()` works
    /// inside local activities the same way it does for regular ones.
    pub fn with_context_propagators(
        mut self,
        propagators: Vec<Arc<dyn ContextPropagator>>,
    ) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("context propagators must be set before the executor is shared")
            .context_propagators = propagators;
        self
    }

    /// Inject the worker's configured payload converter, threaded into every
    /// local `ActivityContext` this executor builds.
    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        Arc::get_mut(&mut self.ctx)
            .expect("data converter must be set before the executor is shared")
            .data_converter = converter;
        self
    }

    /// Cap the number of local activities that may execute concurrently
    /// (`max_concurrent_local_activity_execution_size`). A value of zero is
    /// treated as one, since a semaphore with no permits would deadlock.
    pub fn with_concurrency_limit(mut self, max_concurrent: usize) -> Self {
        self.concurrency = Arc::new(Semaphore::new(max_concurrent.max(1)));
        self
    }

    /// Pace local-activity dispatch to `worker_local_activities_per_second`.
    /// Rates at or above [`UNLIMITED_RPS`] disable pacing.
    pub fn with_rate_limit(mut self, per_second: f64) -> Self {
        self.rate_limiter = Arc::new(RateLimiter::new(per_second));
        self
    }

    /// Run the executor loop
    ///
    /// This method continuously polls for local activity tasks and dispatches
    /// them onto spawned tasks that execute concurrently up to the configured
    /// ceiling. It runs until the queue is closed (all senders dropped).
    ///
    /// Dispatch acquires a concurrency permit (bounding parallelism) and then
    /// waits on the rate limiter before spawning, mirroring Go's baseWorker
    /// (task permit held across the `taskLimiter.Wait`). The permit is held for
    /// the whole task lifetime — including retry backoff — and released when the
    /// spawned task finishes, so at most `max_concurrent_...` activities run at
    /// once.
    pub async fn run(&self) {
        info!("starting local activity executor loop");

        while let Some(task) = self.queue.recv().await {
            info!(
                activity_id = %task.activity_id,
                activity_type = %task.activity_type,
                attempt = task.attempt,
                "received local activity task"
            );

            // Acquire a concurrency permit before dispatching. This blocks the
            // loop only when the ceiling is saturated, bounding parallelism.
            // The permit is moved into the spawned task and released on drop.
            let permit = match Arc::clone(&self.concurrency).acquire_owned().await {
                Ok(permit) => permit,
                // The semaphore is never closed, so this is unreachable in
                // practice; bail out of the loop defensively if it ever is.
                Err(_) => break,
            };

            // Pace dispatch to the configured per-second limit (no-op when
            // unlimited). Held permit during the wait matches Go's ordering.
            self.rate_limiter.acquire().await;

            let ctx = Arc::clone(&self.ctx);
            // Each task — including its retry backoff — runs independently, so a
            // task sitting in backoff cannot delay unrelated local activities. A
            // panic is isolated to its own attempt: `execute_once` wraps the
            // activity in `catch_unwind` (capturing its backtrace, issue #100), so a
            // panicking activity never takes down the executor or its peers.
            let execution = async move {
                // Result is sent directly to the workflow via task.result_sender.
                let _ = ctx.execute_with_retry(task).await;
                // Permit released here, freeing a concurrency slot.
                drop(permit);
            };
            // Register on the shared tracker (if any) so worker stop can drain the
            // in-flight local activity; otherwise spawn detached (issue #59).
            match &self.task_tracker {
                Some(tracker) => tracker.spawn(execution),
                None => {
                    tokio::spawn(execution);
                }
            }
        }

        info!("local activity executor loop ended");
    }
}

impl ExecutionContext {
    /// Execute a local activity with retry logic
    async fn execute_with_retry(
        &self,
        mut task: LocalActivityTask,
    ) -> Result<Vec<u8>, ActivityError> {
        let mut attempt = task.attempt;
        let retry_policy = task.options.retry_policy.clone();
        // Anchor every deadline for this retry sequence on the tokio clock so the
        // schedule-to-close check and the retry backoff `sleep`s share one clock
        // domain (under `start_paused` tests both advance together; under a real
        // runtime this matches wall time). `started` mirrors Go's execution-start
        // anchor for the schedule-to-close deadline and the `expireTime` window.
        // The task's wall-clock `scheduled_time` is kept only for the wire-visible
        // `ActivityContext` (Go's `ScheduledTimestamp`) — never for timing here.
        let started = Instant::now();
        let deadline = started + task.options.schedule_to_close_timeout;

        loop {
            // Cancellation requested (Go's `task.cancel()`): complete the local
            // activity with a `CanceledError` through the normal result path so
            // the decision loop records a cancelled marker. A cancelled attempt is
            // never retried (see `should_retry`).
            if task.cancel.is_cancelled() {
                let error = ActivityError::cancelled();
                let _ = task.result_sender.send(LocalActivityResult {
                    result: Err(error.clone()),
                    attempt,
                    backoff: None,
                });
                return Err(error);
            }

            // Check timeout before attempting execution
            if Instant::now() >= deadline {
                warn!(
                    activity_type = %task.activity_type,
                    activity_id = %task.activity_id,
                    attempt,
                    "local activity timed out"
                );
                let error =
                    ActivityError::Timeout(crabdance_proto::shared::TimeoutType::ScheduleToClose);
                let _ = task.result_sender.send(LocalActivityResult {
                    result: Err(error.clone()),
                    attempt,
                    backoff: None,
                });
                return Err(error);
            }

            // Execute the activity, bounded by the shared schedule-to-close deadline.
            let result = self.execute_once(&task, attempt, deadline).await;

            match result {
                Ok(output) => {
                    info!(
                        activity_type = %task.activity_type,
                        activity_id = %task.activity_id,
                        attempt,
                        "local activity succeeded"
                    );
                    let _ = task.result_sender.send(LocalActivityResult {
                        result: Ok(output.clone()),
                        attempt,
                        backoff: None,
                    });
                    return Ok(output);
                }
                Err(err) => {
                    // Decide whether another attempt is warranted and, if so, the
                    // backoff before it, mirroring Go's `getRetryBackoffWithNowTime`
                    // (honors `maximum_attempts`, `expiration_interval`, and
                    // non-retryable error reasons).
                    let now = Instant::now();
                    let backoff =
                        match get_retry_backoff(&err, &retry_policy, attempt, now, started) {
                            None => {
                                error!(
                                    activity_type = %task.activity_type,
                                    activity_id = %task.activity_id,
                                    error = %err,
                                    "local activity failed permanently"
                                );
                                let _ = task.result_sender.send(LocalActivityResult {
                                    result: Err(err.clone()),
                                    attempt,
                                    backoff: None,
                                });
                                return Err(err);
                            }
                            Some(backoff) => backoff,
                        };

                    warn!(
                        activity_type = %task.activity_type,
                        activity_id = %task.activity_id,
                        attempt,
                        error = %err,
                        "local activity failed, may retry"
                    );

                    // The schedule-to-close deadline still bounds the retry: if the
                    // backoff would push the next attempt past it, surface a timeout.
                    let backoff_deadline = now + backoff;
                    if backoff_deadline >= deadline {
                        warn!(
                            backoff_ms = backoff.as_millis(),
                            "no time for backoff, failing activity"
                        );
                        let timeout_error = ActivityError::Timeout(
                            crabdance_proto::shared::TimeoutType::ScheduleToClose,
                        );
                        // The activity ended with a retry backoff still pending, so
                        // carry it back for the marker (Go records the outstanding
                        // backoff on the result wrapper).
                        let _ = task.result_sender.send(LocalActivityResult {
                            result: Err(timeout_error.clone()),
                            attempt,
                            backoff: Some(backoff),
                        });
                        return Err(timeout_error);
                    }

                    info!(
                        activity_type = %task.activity_type,
                        backoff_ms = backoff.as_millis(),
                        "retrying local activity after backoff"
                    );

                    // Wait for backoff, but abandon the wait if cancellation is
                    // requested mid-backoff — the top-of-loop check then completes
                    // the activity as cancelled without a further attempt.
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {}
                        _ = task.cancel.cancelled() => {}
                    }
                    attempt += 1;
                    task.attempt = attempt;
                }
            }
        }
    }

    /// Execute a single attempt of a local activity task
    async fn execute_once(
        &self,
        task: &LocalActivityTask,
        attempt: i32,
        deadline: Instant,
    ) -> Result<Vec<u8>, ActivityError> {
        // Get activity from registry
        let activity = self
            .registry
            .get_activity(&task.activity_type)
            .ok_or_else(|| {
                ActivityError::execution_failed(format!(
                    "Activity '{}' not registered",
                    task.activity_type
                ))
            })?;

        // Create activity context for local activity
        let mut ctx = match &self.resources {
            Some(resources) => ActivityContext::new_for_local_activity_with_resources(
                task.workflow_info.clone(),
                task.activity_type.clone(),
                task.activity_id.clone(),
                attempt,
                task.scheduled_time,
                resources.clone(),
            ),
            None => ActivityContext::new_for_local_activity(
                task.workflow_info.clone(),
                task.activity_type.clone(),
                task.activity_id.clone(),
                attempt,
                task.scheduled_time,
            ),
        }
        .with_converter(self.data_converter.clone());

        // Thread the worker-stop signal so a long-running local activity can
        // observe shutdown (Go's `WorkerStopChannel`).
        if let Some(channel) = &self.worker_stop_channel {
            ctx.set_worker_stop_channel(channel.clone());
        }

        // Expose the cancellation latch through the context so cooperative
        // activity code can observe `ctx.is_cancelled()` (Go's cancelled
        // `context.Context`). The runner below also interrupts the attempt.
        ctx.set_runtime(Arc::new(LocalActivityRuntime {
            cancel: task.cancel.clone(),
        }));

        // Extract the workflow's propagation context from the task's header
        // through the configured propagators, so the local activity observes the
        // same trace context / baggage a regular activity would (Go extracts
        // `localActivityTask.header` via `contextPropagators` in
        // `executeLocalActivity`). Empty when no propagators are configured or
        // the workflow carried nothing.
        ctx.set_propagation_context(crate::interceptor::extract_propagation(
            &task.header,
            &self.context_propagators,
        ));

        info!(
            activity_type = %task.activity_type,
            activity_id = %task.activity_id,
            attempt,
            "executing local activity"
        );

        // Clone args before moving into spawn
        let args = task.args.clone();
        let ctx_ref = &ctx;
        let future = activity.execute(ctx_ref, args);

        // Install the process-wide panic backtrace hook so a panic inside the
        // activity records its stack into a thread-local slot on the *task's*
        // thread. Idempotent — the regular-activity path installs the same hook.
        crate::panic_capture::install_panic_backtrace_hook();

        // Execute with timeout. The activity runs on its own spawned task, and the
        // `catch_unwind` is applied *inside* that task: this keeps the panic and the
        // `take_captured_backtrace` on the same thread, so the captured stack can be
        // threaded into the encoded `PanicError` — matching the regular-activity path
        // (see `panic_capture`). Previously the panic surfaced as a `JoinError` on the
        // awaiting thread, which could not be correlated with the capture, leaving the
        // stack empty (issue #100).
        let handle = tokio::spawn(async move {
            match std::panic::AssertUnwindSafe(future).catch_unwind().await {
                Ok(activity_result) => activity_result,
                Err(panic_payload) => {
                    let panic_msg = crate::panic_capture::panic_message(panic_payload.as_ref());
                    // The hook stashed the backtrace on this task's thread during
                    // unwinding; recover it now (empty only if unavailable).
                    let stack_trace =
                        crate::panic_capture::take_captured_backtrace().unwrap_or_default();
                    Err(ActivityError::panicked(
                        format!("Activity panicked: {panic_msg}"),
                        stack_trace,
                    ))
                }
            }
        });

        // Retain an abort handle so a schedule-to-close timeout can *stop* the
        // still-running activity rather than detaching it. Dropping the timed-out
        // `JoinHandle` alone leaves the spawned task running to completion in the
        // background, with its side effects; Go cancels the activity's context on
        // schedule-to-close timeout, and aborting the tokio task is the equivalent —
        // the activity is halted at its next await point (issue #110).
        let abort_handle = handle.abort_handle();
        // Race the attempt against a cancellation request: when the workflow
        // cancels the local activity (Go's `task.cancel()`), abandon the running
        // function (its context is done) and surface a `CanceledError`
        // immediately, matching Go's abandon-on-cancel semantics. Biased so a
        // pending cancel wins over a not-yet-observed completion.
        let attempt_or_cancel = async {
            tokio::select! {
                biased;
                _ = task.cancel.cancelled() => None,
                joined = handle => Some(joined),
            }
        };
        // Bound the attempt by the shared schedule-to-close deadline on the tokio
        // clock (`timeout_at`), so a virtual-time test drives the timeout the same
        // way real time does — no wall-clock `SystemTime` mixed in.
        match tokio::time::timeout_at(deadline, attempt_or_cancel).await {
            Ok(Some(Ok(result))) => result,
            // A `JoinError` here is not a panic (those are caught above) but a task
            // abort/cancel; surface it as a panic error with no stack.
            Ok(Some(Err(join_err))) => Err(ActivityError::panicked(
                format!("Activity task failed: {join_err}"),
                String::new(),
            )),
            // Cancellation observed before completion: abandon the attempt.
            Ok(None) => {
                abort_handle.abort();
                Err(ActivityError::cancelled())
            }
            Err(_) => {
                abort_handle.abort();
                Err(ActivityError::Timeout(
                    crabdance_proto::shared::TimeoutType::ScheduleToClose,
                ))
            }
        }
    }
}

/// Check if an activity error should be retried
fn should_retry(error: &ActivityError, retry_policy: &Option<RetryPolicy>, attempt: i32) -> bool {
    let Some(policy) = retry_policy else {
        return false;
    };

    // Check max attempts (0 means unlimited)
    if policy.maximum_attempts > 0 && attempt >= policy.maximum_attempts - 1 {
        warn!(
            attempt = attempt + 1,
            max_attempts = policy.maximum_attempts,
            "max attempts reached, not retrying"
        );
        return false;
    }

    // An error whose Go-scheme reason is declared non-retryable by the policy is
    // never retried, regardless of variant. Mirrors the Go client's
    // `getRetryBackoffWithNowTime` `NonRetriableErrorReasons` check, where the
    // reason is derived from `getErrorDetails`.
    if !policy.non_retryable_error_types.is_empty() {
        let reason = error_reason(error);
        if policy.non_retryable_error_types.contains(&reason) {
            debug!(%reason, "error reason listed as non-retryable in policy");
            return false;
        }
    }

    // Check error type - non-retryable errors should not be retried
    match error {
        ActivityError::NonRetryable(_) => {
            debug!("error is explicitly non-retryable");
            false
        }
        ActivityError::Cancelled { .. } => {
            debug!("activity was cancelled, not retrying");
            false
        }
        ActivityError::Timeout(_) => {
            debug!("timeout error, not retrying");
            false
        }
        ActivityError::ResultPending => {
            // Async completion is not a failure; never retry.
            false
        }
        ActivityError::Retryable(_) | ActivityError::RetryableWithDelay(_, _) => {
            debug!("error is retryable");
            true
        }
        ActivityError::ExecutionFailed(_)
        | ActivityError::Panic { .. }
        | ActivityError::Application(_)
        | ActivityError::Custom { .. } => {
            debug!("execution error, will retry");
            true
        }
    }
}

/// Compute the Go-scheme failure reason for an activity error, used to match
/// against the retry policy's `non_retryable_error_types`.
///
/// Mirrors the Go client's `getErrorDetails`: a custom error yields its
/// caller-chosen reason, while every other variant collapses to an
/// SDK-internal reason (`cadenceInternal:Generic`, `:Panic`, `:Canceled`, or a
/// `:Timeout <type>`). The mapping is delegated to the single canonical bridge
/// so this stays in lockstep with the wire encoding.
fn error_reason(error: &ActivityError) -> String {
    let cadence_error = crate::error_encoding_bridge::activity_error_to_cadence(error);
    crabdance_core::encode_error_details(&cadence_error)
        .map(|(reason, _)| reason)
        .unwrap_or_else(|_| crabdance_core::ERR_REASON_GENERIC.to_string())
}

/// Calculate backoff duration for a retry attempt
fn calculate_backoff(retry_policy: &Option<RetryPolicy>, attempt: i32) -> Duration {
    let Some(policy) = retry_policy else {
        return Duration::from_secs(1);
    };

    // Calculate exponential backoff: initial_interval * (backoff_coefficient ^ attempt)
    let backoff_millis =
        policy.initial_interval.as_millis() as f64 * policy.backoff_coefficient.powi(attempt);

    let backoff = Duration::from_millis(backoff_millis as u64);

    // Cap at maximum interval
    if backoff > policy.maximum_interval {
        debug!(
            max_interval_ms = policy.maximum_interval.as_millis(),
            "backoff capped at maximum"
        );
        policy.maximum_interval
    } else {
        backoff
    }
}

/// Decide whether a failed local activity should be retried and, if so, the
/// backoff to wait before the next attempt. Returns `None` to stop retrying.
///
/// Mirrors Go's `getRetryBackoffWithNowTime`
/// (`cadence-go-client/internal/internal_task_handlers.go`):
///
/// - A policy with both `maximum_attempts == 0` and `expiration_interval == 0`
///   never retries (Go's `MaximumAttempts == 0 && ExpirationInterval == 0`).
/// - The maximum-attempts cap and the non-retryable variant/reason checks are
///   delegated to [`should_retry`].
/// - When the policy sets an `expiration_interval`, the next backoff'd attempt
///   must still start before `expireTime` (`started + expiration_interval`);
///   otherwise no further attempt is made. This is Go's `expireTime` check.
///
/// `now` and `started` are both [`tokio::time::Instant`]s so this check shares a
/// single clock domain with the retry backoff `sleep`s (Go anchors `expireTime`
/// on the scheduled time; here `started` is the execution-start anchor, which for
/// a promptly-dispatched local activity coincides with it).
fn get_retry_backoff(
    error: &ActivityError,
    retry_policy: &Option<RetryPolicy>,
    attempt: i32,
    now: Instant,
    started: Instant,
) -> Option<Duration> {
    let policy = retry_policy.as_ref()?;

    // Go: a policy with neither a maximum-attempts cap nor an expiration window
    // means "do not retry", rather than "retry forever".
    if policy.maximum_attempts == 0 && policy.expiration_interval.is_zero() {
        debug!("retry policy has no maximum_attempts and no expiration_interval; not retrying");
        return None;
    }

    // Maximum-attempts cap plus non-retryable variant/reason checks.
    if !should_retry(error, retry_policy, attempt) {
        return None;
    }

    let backoff = calculate_backoff(retry_policy, attempt);

    // Go: the next attempt must still begin before the policy's expiration. When
    // `expiration_interval` is unset (zero) Go leaves `expireTime` zero and skips
    // this check entirely.
    if !policy.expiration_interval.is_zero() {
        let expire_time = started + policy.expiration_interval;
        let next_schedule_time = now.checked_add(backoff);
        if next_schedule_time.is_none_or(|next| next > expire_time) {
            debug!(
                backoff_ms = backoff.as_millis(),
                "next attempt would start after expiration_interval; not retrying"
            );
            return None;
        }
    }

    Some(backoff)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Activity, WorkflowRegistry};
    use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};
    use crabdance_workflow::LocalActivityOptions;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::time::{Duration, SystemTime};
    use tokio::sync::oneshot;

    // Test activity that returns success
    #[derive(Clone)]
    struct SuccessActivity;
    impl Activity for SuccessActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            Box::pin(async move { Ok(input.unwrap_or_else(|| b"success".to_vec())) })
        }
    }

    // Test activity that returns an error
    #[derive(Clone)]
    struct FailActivity;
    impl Activity for FailActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            Box::pin(async move { Err(ActivityError::execution_failed("test error")) })
        }
    }

    fn create_test_workflow_info() -> WorkflowInfo {
        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: "test-workflow".to_string(),
                run_id: "test-run".to_string(),
            },
            workflow_type: WorkflowType {
                name: "TestWorkflow".to_string(),
            },
            task_list: "test-task-list".to_string(),
            start_time: chrono::Utc::now(),
            execution_start_to_close_timeout: Duration::from_secs(3600),
            task_start_to_close_timeout: Duration::from_secs(10),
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
    async fn test_execute_success() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("SuccessActivity", Box::new(SuccessActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-1".to_string(),
            activity_type: "SuccessActivity".to_string(),
            args: Some(b"test input".to_vec()),
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            // Run executor but limit how long it runs
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result").result;
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"test input");

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_failure() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("FailActivity", Box::new(FailActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-2".to_string(),
            activity_type: "FailActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result").result;
        assert!(result.is_err());

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_not_registered() {
        let registry = Arc::new(WorkflowRegistry::new());
        // Don't register any activity

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-3".to_string(),
            activity_type: "UnknownActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result").result;
        assert!(result.is_err());
        if let Err(ActivityError::ExecutionFailed(msg)) = result {
            assert!(msg.to_string().contains("not registered"));
        }

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    // Test activity that fails twice then succeeds
    #[derive(Clone)]
    struct RetryableActivity {
        attempts: Arc<AtomicI32>,
    }
    impl Activity for RetryableActivity {
        fn execute(
            &self,
            ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempt = ctx.get_info().attempt;
            let attempts = self.attempts.clone();

            Box::pin(async move {
                let prev_attempts = attempts.fetch_add(1, Ordering::SeqCst);

                if prev_attempts < 2 {
                    Err(ActivityError::retryable(format!(
                        "Temporary failure on attempt {}",
                        attempt
                    )))
                } else {
                    Ok(b"success after retries".to_vec())
                }
            })
        }
    }

    fn retry_policy_with_non_retryable(non_retryable: Vec<String>) -> RetryPolicy {
        RetryPolicy {
            initial_interval: Duration::from_millis(10),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(1),
            maximum_attempts: 5,
            non_retryable_error_types: non_retryable,
            expiration_interval: Duration::from_secs(0),
        }
    }

    #[test]
    fn test_should_retry_custom_error_reason_not_in_list_is_retried() {
        let policy = Some(retry_policy_with_non_retryable(vec![
            "OtherReason".to_string()
        ]));
        let err = ActivityError::custom_with_details("BizFailure", Vec::new());
        assert!(
            should_retry(&err, &policy, 0),
            "custom error whose reason is not listed should be retried"
        );
    }

    #[test]
    fn test_should_retry_custom_error_reason_in_list_is_not_retried() {
        let policy = Some(retry_policy_with_non_retryable(vec![
            "BizFailure".to_string()
        ]));
        let err = ActivityError::custom_with_details("BizFailure", Vec::new());
        assert!(
            !should_retry(&err, &policy, 0),
            "custom error whose reason is listed as non-retryable must not be retried"
        );
    }

    #[test]
    fn test_should_retry_generic_error_matches_internal_generic_reason() {
        // Non-custom variants collapse to `cadenceInternal:Generic`, so listing
        // that reason makes an execution failure non-retryable (Go parity).
        let policy = Some(retry_policy_with_non_retryable(vec![
            crabdance_core::ERR_REASON_GENERIC.to_string(),
        ]));
        let err = ActivityError::execution_failed("boom");
        assert!(
            !should_retry(&err, &policy, 0),
            "generic failure should not be retried when its internal reason is listed"
        );

        // Without the reason listed, the same error is retryable.
        let policy = Some(retry_policy_with_non_retryable(vec![]));
        assert!(should_retry(&err, &policy, 0));
    }

    // Test activity that always fails with a custom error, counting attempts.
    #[derive(Clone)]
    struct CustomFailActivity {
        attempts: Arc<AtomicI32>,
        reason: String,
    }
    impl Activity for CustomFailActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempts = self.attempts.clone();
            let reason = self.reason.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ActivityError::custom_with_details(reason, Vec::new()))
            })
        }
    }

    #[tokio::test]
    async fn test_non_retryable_custom_error_runs_once() {
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "CustomFailActivity",
            Box::new(CustomFailActivity {
                attempts: attempts.clone(),
                reason: "BizFailure".to_string(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-nonretry".to_string(),
            activity_type: "CustomFailActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: Some(retry_policy_with_non_retryable(vec![
                    "BizFailure".to_string()
                ])),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        let result = result_rx.await.expect("Failed to receive result").result;
        assert!(
            result.is_err(),
            "non-retryable error should surface as failure"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "activity with non-retryable reason must run exactly once"
        );

        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_with_retry() {
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "RetryableActivity",
            Box::new(RetryableActivity {
                attempts: attempts.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-4".to_string(),
            activity_type: "RetryableActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: Some(crabdance_core::RetryPolicy {
                    initial_interval: Duration::from_millis(10),
                    backoff_coefficient: 2.0,
                    maximum_interval: Duration::from_secs(1),
                    maximum_attempts: 5,
                    non_retryable_error_types: vec![],
                    expiration_interval: Duration::from_secs(0),
                }),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result").result;
        assert!(result.is_ok(), "Expected success after retries");
        assert_eq!(result.unwrap(), b"success after retries");

        // Verify it actually retried
        let total_attempts = attempts.load(Ordering::SeqCst);
        assert_eq!(total_attempts, 3, "Should have made 3 attempts total");

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_reports_attempt_count_on_success() {
        // Regression for issue #115: the executor must report the real (zero-based)
        // attempt the activity finished on, so the decision loop can record it in the
        // local-activity marker instead of a hardcoded 0. RetryableActivity fails on
        // attempts 0 and 1 and succeeds on attempt 2.
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "RetryableActivity",
            Box::new(RetryableActivity {
                attempts: attempts.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (task, result_rx) = make_task(
            "attempt-count",
            "RetryableActivity",
            Some(RetryPolicy {
                initial_interval: Duration::from_millis(10),
                backoff_coefficient: 2.0,
                maximum_interval: Duration::from_secs(1),
                maximum_attempts: 5,
                non_retryable_error_types: vec![],
                expiration_interval: Duration::from_secs(0),
            }),
        );
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });

        let outcome = result_rx.await.expect("receive result");
        assert!(outcome.result.is_ok(), "expected success after retries");
        assert_eq!(
            outcome.attempt, 2,
            "activity that succeeds on the third try must report attempt 2"
        );

        handle.abort();
    }

    fn retry_policy_with_expiration(
        maximum_attempts: i32,
        expiration_interval: Duration,
    ) -> RetryPolicy {
        RetryPolicy {
            initial_interval: Duration::from_secs(10),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(100),
            maximum_attempts,
            non_retryable_error_types: vec![],
            expiration_interval,
        }
    }

    // These pure-function tests exercise `get_retry_backoff` on the tokio clock
    // (`tokio::time::Instant`), the same clock the retry backoff `sleep`s use.
    // `start_paused` freezes the clock so `Instant` arithmetic is deterministic.

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_none_policy_never_retries() {
        let err = ActivityError::retryable("boom");
        let now = Instant::now();
        assert!(
            get_retry_backoff(&err, &None, 0, now, now).is_none(),
            "absent retry policy must not retry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_zero_max_and_zero_expiration_no_retry() {
        // Go: `MaximumAttempts == 0 && ExpirationInterval == 0` => no retry, even
        // for an otherwise-retryable error. (Previously this was treated as
        // "retry forever".)
        let err = ActivityError::retryable("boom");
        let now = Instant::now();
        let policy = Some(retry_policy_with_expiration(0, Duration::from_secs(0)));
        assert!(
            get_retry_backoff(&err, &policy, 0, now, now).is_none(),
            "maximum_attempts == 0 && expiration_interval == 0 must not retry"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_zero_max_with_expiration_retries_within_window() {
        // maximum_attempts == 0 but a non-zero expiration window means "retry
        // until the window is exhausted".
        let err = ActivityError::retryable("boom");
        let scheduled = Instant::now();
        // 60s window, first backoff is 10s starting now == scheduled -> fits.
        let policy = Some(retry_policy_with_expiration(0, Duration::from_secs(60)));
        let backoff = get_retry_backoff(&err, &policy, 0, scheduled, scheduled)
            .expect("first attempt should retry within the expiration window");
        assert_eq!(backoff, Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_stops_when_expiration_exhausted() {
        // The next attempt's backoff pushes it past `started + expiration`, so
        // Go's expireTime check stops the retry.
        let err = ActivityError::retryable("boom");
        let scheduled = Instant::now();
        // 5s window; first backoff is 10s -> now(=scheduled) + 10s > scheduled + 5s.
        let policy = Some(retry_policy_with_expiration(0, Duration::from_secs(5)));
        assert!(
            get_retry_backoff(&err, &policy, 0, scheduled, scheduled).is_none(),
            "retry must stop once the next attempt would start after expiration"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_expiration_measured_from_scheduled_time() {
        // With time already elapsed since scheduling, less of the window remains.
        let err = ActivityError::retryable("boom");
        let scheduled = Instant::now();
        // 30s window, but 25s already elapsed -> only 5s left, 10s backoff won't fit.
        let now = scheduled + Duration::from_secs(25);
        let policy = Some(retry_policy_with_expiration(0, Duration::from_secs(30)));
        assert!(
            get_retry_backoff(&err, &policy, 0, now, scheduled).is_none(),
            "elapsed time since scheduling counts against the expiration window"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_max_attempts_without_expiration_still_retries() {
        // Regression: a bounded maximum_attempts with no expiration keeps retrying
        // until the attempt cap is reached.
        let err = ActivityError::retryable("boom");
        let now = Instant::now();
        let policy = Some(retry_policy_with_expiration(5, Duration::from_secs(0)));
        assert!(
            get_retry_backoff(&err, &policy, 0, now, now).is_some(),
            "first attempt should retry when attempts remain"
        );
        // attempt index 4 is the 5th (last) attempt: no further retry.
        assert!(
            get_retry_backoff(&err, &policy, 4, now, now).is_none(),
            "no retry once the maximum-attempts cap is reached"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_get_retry_backoff_non_retryable_reason_stops() {
        // A custom error whose reason is listed as non-retryable is not retried,
        // even with an open expiration window.
        let err = ActivityError::custom_with_details("BizFailure", Vec::new());
        let now = Instant::now();
        let mut policy = retry_policy_with_expiration(0, Duration::from_secs(60));
        policy.non_retryable_error_types = vec!["BizFailure".to_string()];
        assert!(
            get_retry_backoff(&err, &Some(policy), 0, now, now).is_none(),
            "non-retryable error reason must stop retries regardless of expiration"
        );
    }

    #[tokio::test]
    async fn test_execute_retry_stops_at_expiration_interval() {
        // An always-failing retryable activity with `maximum_attempts == 0` (no
        // count cap) but a short `expiration_interval` must stop retrying once the
        // window is exhausted and surface the original error (not a synthetic
        // timeout). Without honoring `expiration_interval` this would retry until
        // the schedule-to-close deadline.
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "CustomFailActivity",
            Box::new(CustomFailActivity {
                attempts: attempts.clone(),
                reason: "Transient".to_string(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-expire".to_string(),
            activity_type: "CustomFailActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: Some(RetryPolicy {
                    initial_interval: Duration::from_millis(50),
                    backoff_coefficient: 2.0,
                    maximum_interval: Duration::from_secs(1),
                    maximum_attempts: 0, // unlimited by count; bounded by expiration
                    non_retryable_error_types: vec![],
                    expiration_interval: Duration::from_millis(120),
                }),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        let result = result_rx.await.expect("Failed to receive result").result;
        // The original error is surfaced, not a schedule-to-close timeout.
        assert!(
            matches!(result, Err(ActivityError::Custom { .. })),
            "expiration cutoff must surface the original error, got {result:?}"
        );

        // Retries were bounded by the ~120ms expiration window, not the 10s
        // schedule-to-close deadline. A handful of attempts at most.
        let total_attempts = attempts.load(Ordering::SeqCst);
        assert!(
            (1..=4).contains(&total_attempts),
            "expected retries bounded by expiration_interval, got {total_attempts}"
        );

        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    /// Build a local-activity task for the given activity type with a generous
    /// schedule-to-close deadline and no retries, returning the result receiver.
    fn make_task(
        activity_id: &str,
        activity_type: &str,
        retry_policy: Option<RetryPolicy>,
    ) -> (LocalActivityTask, oneshot::Receiver<LocalActivityResult>) {
        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: activity_id.to_string(),
            activity_type: activity_type.to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(3600),
                retry_policy,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };
        (task, result_rx)
    }

    /// Activity that tracks how many instances run concurrently (via a live
    /// counter and a high-water mark) while holding for a fixed duration.
    #[derive(Clone)]
    struct ConcurrencyProbeActivity {
        live: Arc<AtomicI32>,
        high_water: Arc<AtomicI32>,
        hold: Duration,
    }
    impl Activity for ConcurrencyProbeActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let live = self.live.clone();
            let high_water = self.high_water.clone();
            let hold = self.hold;
            Box::pin(async move {
                let now = live.fetch_add(1, Ordering::SeqCst) + 1;
                high_water.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(hold).await;
                live.fetch_sub(1, Ordering::SeqCst);
                Ok(b"ok".to_vec())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_local_activities_run_concurrently_up_to_ceiling() {
        // N slow local activities with a concurrency ceiling of M must run M at a
        // time: the high-water mark of concurrently-live activities reaches M and
        // (bounded by the semaphore) never exceeds it. Under the old sequential
        // loop the high-water mark would be 1.
        const LIMIT: usize = 3;
        const TOTAL: usize = 9;

        let registry = Arc::new(WorkflowRegistry::new());
        let live = Arc::new(AtomicI32::new(0));
        let high_water = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "Probe",
            Box::new(ConcurrencyProbeActivity {
                live: live.clone(),
                high_water: high_water.clone(),
                hold: Duration::from_secs(1),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor =
            LocalActivityExecutor::new(registry, queue.clone(), None).with_concurrency_limit(LIMIT);

        let mut receivers = Vec::new();
        for i in 0..TOTAL {
            let (task, rx) = make_task(&format!("probe-{i}"), "Probe", None);
            queue.send(task).expect("send task");
            receivers.push(rx);
        }

        let handle = tokio::spawn(async move { executor.run().await });

        for rx in receivers {
            let result = rx.await.expect("receive result").result;
            assert!(result.is_ok());
        }

        assert_eq!(
            high_water.load(Ordering::SeqCst),
            LIMIT as i32,
            "concurrency high-water mark must equal the configured ceiling"
        );
        assert_eq!(live.load(Ordering::SeqCst), 0, "all activities completed");

        handle.abort();
    }

    // Activity that fails retryably a fixed number of times, counting attempts.
    #[derive(Clone)]
    struct CountingRetryableActivity {
        attempts: Arc<AtomicI32>,
    }
    impl Activity for CountingRetryableActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempts = self.attempts.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ActivityError::retryable("transient"))
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_backoff_of_one_task_does_not_stall_another() {
        // A local activity sitting in retry backoff must not delay an unrelated
        // local activity. The retrying task uses a long initial backoff; the fast
        // task must complete before any virtual time advances (i.e. before the
        // retrying task ever gets a second attempt).
        let registry = Arc::new(WorkflowRegistry::new());
        let retry_attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "Retrying",
            Box::new(CountingRetryableActivity {
                attempts: retry_attempts.clone(),
            }),
        );
        registry.register_activity("Fast", Box::new(SuccessActivity));

        let queue = LocalActivityQueue::new();
        let executor =
            LocalActivityExecutor::new(registry, queue.clone(), None).with_concurrency_limit(4);

        // Retrying task: fails then sleeps on a 100s backoff between attempts.
        let (retry_task, _retry_rx) = make_task(
            "retrying",
            "Retrying",
            Some(RetryPolicy {
                initial_interval: Duration::from_secs(100),
                backoff_coefficient: 2.0,
                maximum_interval: Duration::from_secs(1000),
                maximum_attempts: 5,
                non_retryable_error_types: vec![],
                expiration_interval: Duration::from_secs(0),
            }),
        );
        let (fast_task, fast_rx) = make_task("fast", "Fast", None);

        queue.send(retry_task).expect("send retry task");
        queue.send(fast_task).expect("send fast task");

        let handle = tokio::spawn(async move { executor.run().await });

        // The fast task returns without waiting for the retrying task's backoff.
        let result = fast_rx.await.expect("receive fast result").result;
        assert!(result.is_ok(), "fast task must not be blocked by backoff");

        // No virtual time elapsed, so the retrying task is still in its first
        // backoff and has attempted at most once. If the fast task had been
        // serialized behind the backoff, this would be >= 2.
        assert!(
            retry_attempts.load(Ordering::SeqCst) <= 1,
            "fast task must not wait through the other task's retry backoff"
        );

        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn test_local_activity_rate_limit_is_enforced() {
        // With a 10/s rate limit and a burst of 10, dispatching 20 fast local
        // activities must take ~1s of (virtual) time: the first 10 go through on
        // the initial burst, the remaining 10 are paced at one per 100ms. Without
        // the limiter this completes in ~0.
        const RATE: f64 = 10.0;
        const TOTAL: usize = 20;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("Fast", Box::new(SuccessActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None)
            .with_concurrency_limit(1000)
            .with_rate_limit(RATE);

        let mut receivers = Vec::new();
        for i in 0..TOTAL {
            let (task, rx) = make_task(&format!("fast-{i}"), "Fast", None);
            queue.send(task).expect("send task");
            receivers.push(rx);
        }

        let start = tokio::time::Instant::now();
        let handle = tokio::spawn(async move { executor.run().await });
        for rx in receivers {
            rx.await
                .expect("receive result")
                .result
                .expect("activity ok");
        }
        let elapsed = start.elapsed();

        assert!(
            elapsed >= Duration::from_millis(900),
            "rate limiting must pace dispatch (elapsed {elapsed:?}), expected ~1s"
        );

        handle.abort();
    }

    // Activity that panics with a distinctive message, counting invocations.
    #[derive(Clone)]
    struct PanicActivity {
        attempts: Arc<AtomicI32>,
    }
    impl Activity for PanicActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempts = self.attempts.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                panic!("boom in local activity");
            })
        }
    }

    #[tokio::test]
    async fn test_local_activity_panic_captures_backtrace() {
        // A panicking local activity must surface an `ActivityError::Panic` whose
        // stack trace is non-empty and carries a recognizable frame, and that stack
        // must survive the `cadenceInternal:Panic` wire encoding — matching the
        // regular-activity path (issue #100). Previously the panic surfaced as a
        // `JoinError` on the awaiting thread and the stack was always empty.
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "Panic",
            Box::new(PanicActivity {
                attempts: attempts.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        // No retry policy: the panic fails the attempt exactly once.
        let (task, result_rx) = make_task("panic-1", "Panic", None);
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });

        let result = result_rx.await.expect("receive result").result;
        let ActivityError::Panic { error, stack_trace } = result.expect_err("panic must fail")
        else {
            panic!("expected ActivityError::Panic");
        };
        assert!(
            error.to_string().contains("boom in local activity"),
            "panic message must be preserved, got {error}"
        );
        assert!(
            !stack_trace.is_empty(),
            "local-activity panic must carry a non-empty backtrace"
        );
        assert!(
            stack_trace.contains("local_activity"),
            "backtrace must contain a recognizable frame, got:\n{stack_trace}"
        );

        // The stack survives to the `cadenceInternal:Panic` wire encoding.
        let cadence = crate::error_encoding_bridge::activity_error_to_cadence(
            &ActivityError::panicked(error.to_string(), stack_trace.clone()),
        );
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_PANIC);
        let (_msg, decoded_stack) = crabdance_core::decode_panic_details(&details);
        assert!(
            !decoded_stack.is_empty(),
            "encoded PanicError must carry the captured stack"
        );

        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "panic with no retry policy runs exactly once"
        );

        handle.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn test_schedule_to_close_deadline_expires_on_virtual_clock() {
        // Regression for issue #111: the schedule-to-close deadline must live on the
        // tokio clock so a purely virtual-time test can drive it. An always-failing
        // retryable activity whose growing backoff would push the next attempt past
        // the schedule-to-close deadline must surface a schedule-to-close timeout,
        // carrying the still-pending backoff for the marker — and it must do so by
        // *advancing virtual time via the backoff `sleep`s alone* (the activity
        // itself returns instantly), which only works if the deadline and the
        // backoff share the tokio clock domain.
        //
        // Timeline (virtual, frozen except for backoff sleeps):
        //   started=0s, deadline=5s
        //   attempt 0 fails instantly -> backoff 2s (0+2 < 5) -> sleep -> now=2s
        //   attempt 1 fails instantly -> backoff 4s (2+4 = 6 >= 5) -> timeout
        const SCHEDULE_TO_CLOSE: Duration = Duration::from_secs(5);

        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "AlwaysRetry",
            Box::new(CountingRetryableActivity {
                attempts: attempts.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "sched-to-close".to_string(),
            activity_type: "AlwaysRetry".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: SCHEDULE_TO_CLOSE,
                retry_policy: Some(RetryPolicy {
                    initial_interval: Duration::from_secs(2),
                    backoff_coefficient: 2.0,
                    maximum_interval: Duration::from_secs(100),
                    // Bounded only by the schedule-to-close deadline, not a count
                    // cap or an expiration window.
                    maximum_attempts: 100,
                    non_retryable_error_types: vec![],
                    expiration_interval: Duration::from_secs(0),
                }),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };
        queue.send(task).expect("send task");

        let start = Instant::now();
        let handle = tokio::spawn(async move { executor.run().await });

        let outcome = result_rx.await.expect("receive result");
        let elapsed = start.elapsed();

        assert!(
            matches!(outcome.result, Err(ActivityError::Timeout(_))),
            "growing backoff past the schedule-to-close deadline must surface a timeout, got {:?}",
            outcome.result
        );
        assert_eq!(
            outcome.backoff,
            Some(Duration::from_secs(4)),
            "the outstanding backoff must be carried back for the marker"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            2,
            "two attempts run before the backoff would overrun the deadline"
        );
        // The deadline was reached purely by advancing virtual time through the
        // first backoff sleep (2s), never wall-clock time.
        assert!(
            (Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
            "deadline must be driven by the virtual clock (elapsed {elapsed:?})"
        );

        handle.abort();
    }

    // Activity that sleeps far longer than any reasonable timeout.
    #[derive(Clone)]
    struct SlowActivity;
    impl Activity for SlowActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok(b"never".to_vec())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_local_activity_timeout_fires_at_configured_duration() {
        // Regression for the restructured spawn/timeout path: an activity that runs
        // longer than its schedule-to-close deadline must be timed out at the
        // configured duration, not run forever.
        const TIMEOUT: Duration = Duration::from_secs(2);

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("Slow", Box::new(SlowActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "slow-1".to_string(),
            activity_type: "Slow".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: TIMEOUT,
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };
        queue.send(task).expect("send task");

        let start = tokio::time::Instant::now();
        let handle = tokio::spawn(async move { executor.run().await });

        let result = result_rx.await.expect("receive result").result;
        let elapsed = start.elapsed();

        assert!(
            matches!(result, Err(ActivityError::Timeout(_))),
            "slow activity must time out, got {result:?}"
        );
        assert!(
            elapsed >= TIMEOUT && elapsed < TIMEOUT + Duration::from_secs(1),
            "timeout must fire at the configured duration (elapsed {elapsed:?})"
        );

        handle.abort();
    }

    // Activity that sleeps far past any reasonable timeout and, only if it is
    // ever allowed to finish, records a side effect via a shared flag. A correctly
    // aborted (not merely detached) timed-out activity never sets the flag.
    #[derive(Clone)]
    struct SlowSideEffectActivity {
        completed: Arc<AtomicBool>,
    }
    impl Activity for SlowSideEffectActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let completed = self.completed.clone();
            Box::pin(async move {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                // Side effect: only runs if the activity was allowed to complete.
                completed.store(true, Ordering::SeqCst);
                Ok(b"done".to_vec())
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_timed_out_local_activity_is_aborted_not_detached() {
        // Regression for issue #110: on schedule-to-close timeout the spawned
        // activity task must be aborted, not detached. A detached task would keep
        // running to completion in the background and fire its side effect; an
        // aborted one never does.
        const TIMEOUT: Duration = Duration::from_secs(2);

        let registry = Arc::new(WorkflowRegistry::new());
        let completed = Arc::new(AtomicBool::new(false));
        registry.register_activity(
            "SlowSideEffect",
            Box::new(SlowSideEffectActivity {
                completed: completed.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "slow-side-effect".to_string(),
            activity_type: "SlowSideEffect".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: TIMEOUT,
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel: LocalActivityCancellation::new(),
            result_sender: result_tx,
        };
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });

        // The activity times out at the configured deadline.
        let result = result_rx.await.expect("receive result").result;
        assert!(
            matches!(result, Err(ActivityError::Timeout(_))),
            "slow activity must time out, got {result:?}"
        );

        // Advance virtual time well past the activity's 3600s sleep. Had the
        // timed-out task been merely detached, it would now have completed and set
        // the flag; an aborted task stays stopped.
        tokio::time::sleep(Duration::from_secs(7200)).await;
        tokio::task::yield_now().await;
        assert!(
            !completed.load(Ordering::SeqCst),
            "timed-out local activity must be aborted, not left running to completion"
        );

        handle.abort();
    }

    #[tokio::test]
    async fn test_local_activity_panic_does_not_affect_concurrent_tasks() {
        // A panicking local activity must not take down the executor or its
        // concurrently-running peers: the panic task fails while every concurrent
        // success task still completes normally.
        const SUCCESS_TASKS: usize = 5;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity(
            "Panic",
            Box::new(PanicActivity {
                attempts: Arc::new(AtomicI32::new(0)),
            }),
        );
        registry.register_activity("Fast", Box::new(SuccessActivity));

        let queue = LocalActivityQueue::new();
        let executor =
            LocalActivityExecutor::new(registry, queue.clone(), None).with_concurrency_limit(8);

        let (panic_task, panic_rx) = make_task("panic", "Panic", None);
        queue.send(panic_task).expect("send panic task");

        let mut success_receivers = Vec::new();
        for i in 0..SUCCESS_TASKS {
            let (task, rx) = make_task(&format!("fast-{i}"), "Fast", None);
            queue.send(task).expect("send success task");
            success_receivers.push(rx);
        }

        let handle = tokio::spawn(async move { executor.run().await });

        // The panic task fails...
        assert!(
            matches!(
                panic_rx.await.expect("receive panic result").result,
                Err(ActivityError::Panic { .. })
            ),
            "panic task must surface a panic error"
        );
        // ...and every concurrent success task still completes.
        for rx in success_receivers {
            let result = rx.await.expect("receive success result").result;
            assert!(
                result.is_ok(),
                "concurrent task must be unaffected by panic"
            );
        }

        handle.abort();
    }

    // ---- Local-activity cancellation paths (issue #177) ------------------------

    /// Records whether it ran and blocks forever, so a test can cancel it
    /// mid-attempt and assert the attempt was abandoned.
    #[derive(Clone)]
    struct BlockingActivity {
        started: Arc<AtomicBool>,
    }
    impl Activity for BlockingActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let started = self.started.clone();
            Box::pin(async move {
                started.store(true, Ordering::SeqCst);
                // Never completes on its own; only cancellation ends it.
                std::future::pending::<()>().await;
                unreachable!("blocking activity is only ended by cancellation")
            })
        }
    }

    /// Counts executions and always fails retryably, so a test can drive the
    /// retry-backoff path and assert no further attempt runs after a cancel.
    #[derive(Clone)]
    struct CountingFailActivity {
        runs: Arc<AtomicI32>,
    }
    impl Activity for CountingFailActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let runs = self.runs.clone();
            Box::pin(async move {
                runs.fetch_add(1, Ordering::SeqCst);
                Err(ActivityError::execution_failed("boom"))
            })
        }
    }

    /// Build a task wired to `cancel`, sending its result to `result_tx`.
    fn task_with_cancel(
        activity_type: &str,
        cancel: LocalActivityCancellation,
        options: LocalActivityOptions,
        result_tx: oneshot::Sender<LocalActivityResult>,
    ) -> LocalActivityTask {
        LocalActivityTask {
            activity_id: "la-cancel".to_string(),
            activity_type: activity_type.to_string(),
            args: None,
            options,
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            cancel,
            result_sender: result_tx,
        }
    }

    fn is_cancelled(result: &LocalActivityResult) -> bool {
        matches!(result.result, Err(ActivityError::Cancelled { .. }))
    }

    #[tokio::test]
    async fn test_cancel_before_execution_skips_the_attempt() {
        // The pre-execution cancel check (top of the retry loop) must complete the
        // activity as cancelled without ever invoking it.
        let ran = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity(
            "Blocking",
            Box::new(BlockingActivity {
                started: ran.clone(),
            }),
        );
        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let cancel = LocalActivityCancellation::new();
        cancel.cancel(); // pre-cancelled before the task is ever picked up

        let (result_tx, result_rx) = oneshot::channel();
        let task = task_with_cancel(
            "Blocking",
            cancel,
            LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(30),
                retry_policy: None,
            },
            result_tx,
        );
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });
        let result = result_rx.await.expect("receive result");

        assert!(
            is_cancelled(&result),
            "pre-cancelled activity reports cancelled"
        );
        assert!(
            !ran.load(Ordering::SeqCst),
            "a pre-cancelled activity must never execute"
        );
        drop(queue);
        handle.abort();
    }

    #[tokio::test]
    async fn test_cancel_mid_attempt_aborts_and_reports_cancelled() {
        // A blocking attempt in flight must be abandoned the moment cancellation
        // is requested, surfacing a cancelled result (the race-against-cancel).
        let started = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity(
            "Blocking",
            Box::new(BlockingActivity {
                started: started.clone(),
            }),
        );
        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let cancel = LocalActivityCancellation::new();
        let (result_tx, result_rx) = oneshot::channel();
        let task = task_with_cancel(
            "Blocking",
            cancel.clone(),
            LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(30),
                retry_policy: None,
            },
            result_tx,
        );
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });

        // Wait until the attempt is actually running, then cancel it mid-flight.
        for _ in 0..1000 {
            if started.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(started.load(Ordering::SeqCst), "attempt must have started");
        cancel.cancel();

        let result = tokio::time::timeout(Duration::from_secs(5), result_rx)
            .await
            .expect("a cancelled attempt must not run to the schedule-to-close deadline")
            .expect("receive result");
        assert!(
            is_cancelled(&result),
            "a mid-attempt cancel reports cancelled"
        );
        drop(queue);
        handle.abort();
    }

    #[tokio::test]
    async fn test_cancel_during_backoff_abandons_the_wait() {
        // A failed attempt enters a long retry backoff; cancelling during the
        // backoff must abandon the wait (not sleep it out) and complete cancelled
        // without running a further attempt.
        let runs = Arc::new(AtomicI32::new(0));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity(
            "CountingFail",
            Box::new(CountingFailActivity { runs: runs.clone() }),
        );
        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let cancel = LocalActivityCancellation::new();
        let (result_tx, result_rx) = oneshot::channel();
        // A 60s initial backoff well within a 1h schedule-to-close, so the first
        // failure enters the backoff wait rather than timing out.
        let retry_policy = crabdance_core::RetryPolicy {
            initial_interval: Duration::from_secs(60),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(300),
            maximum_attempts: 5,
            non_retryable_error_types: Vec::new(),
            expiration_interval: Duration::from_secs(3600),
        };
        let task = task_with_cancel(
            "CountingFail",
            cancel.clone(),
            LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(3600),
                retry_policy: Some(retry_policy),
            },
            result_tx,
        );
        queue.send(task).expect("send task");

        let handle = tokio::spawn(async move { executor.run().await });

        // Wait for the first attempt to fail and enter the backoff.
        for _ in 0..1000 {
            if runs.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "first attempt must have run"
        );
        cancel.cancel();

        // The 60s backoff must be abandoned, so the result arrives promptly.
        let result = tokio::time::timeout(Duration::from_secs(5), result_rx)
            .await
            .expect("cancellation must abandon the backoff wait, not sleep it out")
            .expect("receive result");
        assert!(
            is_cancelled(&result),
            "cancel during backoff reports cancelled"
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "no further attempt runs after cancellation during backoff"
        );
        drop(queue);
        handle.abort();
    }
}
