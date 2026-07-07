//! Activity task handler for processing activity tasks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use std::sync::Mutex;
use tokio::sync::{broadcast, oneshot};
use tracing::{error, info, warn};

use crabdance_core::{
    CadenceError, CanceledError, ContextPropagator, DataConverter, InterceptorChain,
    InterceptorContext, JsonDataConverter, Operation, Outcome, TransportError,
};
use crabdance_proto::workflow_service::*;

use crate::heartbeat::HeartbeatManager;
use crate::interceptor::extract_propagation;
use crate::registry::{ActivityError, Registry};

/// Activity task handler
pub struct ActivityTaskHandler {
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    registry: Arc<dyn Registry>,
    heartbeat_manager: Arc<HeartbeatManager>,
    identity: String,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    data_converter: Arc<dyn DataConverter>,
    interceptors: InterceptorChain,
    context_propagators: Vec<Arc<dyn ContextPropagator>>,
    /// Set on the session worker; handles the internal session creation/completion
    /// activities (token acquire/release).
    session_environment: Option<Arc<crate::session::SessionEnvironment>>,
    /// Worker-stop signal threaded into every `ActivityContext` this handler builds
    /// so activities can observe shutdown (Go's `WorkerStopChannel`). `false` while
    /// running, flipped to `true` when the worker begins stopping.
    worker_stop_channel: Option<tokio::sync::watch::Receiver<bool>>,
}

struct ActivityRuntimeImpl {
    heartbeat_details: Arc<Mutex<Option<Vec<u8>>>>,
    cancelled: Arc<AtomicBool>,
}

impl crabdance_activity::ActivityRuntime for ActivityRuntimeImpl {
    fn record_heartbeat(&self, details: Option<Vec<u8>>) {
        // A std mutex with a store-only critical section: this sync trait method
        // is called from *inside* async activity code, where blocking_lock on a
        // tokio mutex panics ("Cannot block the current thread from within a
        // runtime").
        let mut d = self.heartbeat_details.lock().unwrap();
        *d = details;
    }

    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

/// The terminal outcome of an activity invocation — the small interface the
/// lifecycle reports from. The server response, the terminal metric + latency,
/// and the interceptor `after`-hook are all derived from this in one place
/// ([`ActivityTaskHandler::report_disposition`]), so the started/terminal balance
/// can't drift per exit path.
#[derive(Debug)]
enum ActivityDisposition {
    /// The activity completed with this result payload.
    Completed(Vec<u8>),
    /// The activity failed; `reason`/`details` go to the server, `error` is returned.
    Failed {
        reason: String,
        details: Option<Vec<u8>>,
        error: CadenceError,
    },
    /// The activity ended cancelled; `details` go to the server via
    /// `RespondActivityTaskCanceled` so history records `ActivityTaskCanceled` (not
    /// `ActivityTaskFailed`). Mirrors Go's `convertActivityResultToRespondRequest`
    /// branch for `*CanceledError` / `context.Canceled`.
    Canceled { details: Option<Vec<u8>> },
    /// Async/external completion requested — **non-terminal on this worker**: no
    /// response, no terminal metric, no `after`-hook. The result arrives later via
    /// `Client::complete_activity[_by_id]`.
    Pending,
}

/// Map an activity error to the server-facing `(reason, details)` pair, using the
/// Go-compatible failure encoding (`cadenceInternal:*` reasons, JSON-framed
/// details) so a Go workflow on the same domain reconstructs the right typed
/// error. See [`crate::error_encoding_bridge::activity_error_to_cadence`] for the
/// per-variant mapping.
fn activity_failure_reason(err: &ActivityError) -> (String, Option<Vec<u8>>) {
    let cadence_error = crate::error_encoding_bridge::activity_error_to_cadence(err);
    let (reason, details) = crabdance_core::encode_error_details(&cadence_error)
        .expect("activity failure details must be encodable");
    // Preserve the historical "no details" shape for empty payloads so callers
    // that distinguish `None` (e.g. cancellation) keep working.
    let details = if details.is_empty() {
        None
    } else {
        Some(details)
    };
    (reason, details)
}

/// Initial backoff between session-heartbeat retries within one tick (Go's
/// `backoff.NewExponentialRetryPolicy(time.Second)` in `sessionCreationActivity`).
const SESSION_HEARTBEAT_RETRY_INITIAL: Duration = Duration::from_secs(1);

/// Cap on the session-heartbeat retry backoff within one tick (Go's
/// `SetMaximumInterval(time.Second * 2)`).
const SESSION_HEARTBEAT_RETRY_MAX: Duration = Duration::from_secs(2);

/// Resolve when the worker-stop signal fires (or its sender is gone, which also
/// means the worker is going away); never resolves when no stop channel is
/// configured. Used by the long-running session-creation activity to wind down
/// on shutdown.
async fn await_worker_stop(channel: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match channel {
        Some(rx) => loop {
            if *rx.borrow() {
                return;
            }
            if rx.changed().await.is_err() {
                return;
            }
        },
        None => std::future::pending().await,
    }
}

impl ActivityTaskHandler {
    pub fn new(
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
        registry: Arc<dyn Registry>,
        identity: String,
        resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        let heartbeat_manager = Arc::new(HeartbeatManager::new(service.clone(), identity.clone()));
        Self {
            service,
            registry,
            heartbeat_manager,
            identity,
            resources,
            data_converter: Arc::new(JsonDataConverter),
            interceptors: InterceptorChain::default(),
            context_propagators: Vec::new(),
            session_environment: None,
            worker_stop_channel: None,
        }
    }

    /// Thread the worker-stop signal into every `ActivityContext` built by this
    /// handler, so activities can observe shutdown via `worker_stopping()` /
    /// `is_worker_stopping()` (Go's `GetWorkerStopChannel`).
    pub fn with_worker_stop_channel(mut self, channel: tokio::sync::watch::Receiver<bool>) -> Self {
        self.worker_stop_channel = Some(channel);
        self
    }

    /// Attach the session environment so this handler serves the internal session
    /// creation/completion activities.
    pub fn with_session_environment(
        mut self,
        env: Arc<crate::session::SessionEnvironment>,
    ) -> Self {
        self.session_environment = Some(env);
        self
    }

    /// Serve the internal session-creation activity (Go's long-running
    /// `sessionCreationActivity`): acquire a concurrency token, **signal** the
    /// workflow with the host-specific resource task list (on a channel named by
    /// the session id), then heartbeat for the session's lifetime. The activity
    /// completes when the session's completion activity notifies the in-worker
    /// done channel; it ends early on server cancellation, heartbeat loss (the
    /// server already timed the task out), or worker stop.
    ///
    /// The token is held by an RAII guard, so it is released whichever way this
    /// handler exits — a dead or failed creation activity cannot leak its slot.
    /// Fails with "too many outstanding sessions" when the worker is full.
    async fn handle_session_creation(
        &self,
        task: &PollForActivityTaskResponse,
        env: &Arc<crate::session::SessionEnvironment>,
        activity_type: &str,
        started: Instant,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        let session_id =
            String::from_utf8(task.input.clone().unwrap_or_default()).unwrap_or_default();

        // Acquire the token and register the completion channel. The guard
        // (`_token`) releases the token on every exit path below.
        let Some(registration) = env.create_session(&session_id) else {
            let _ = self
                .service
                .respond_activity_task_failed(RespondActivityTaskFailedRequest {
                    task_token: task.task_token.clone(),
                    reason: Some("too many outstanding sessions".to_string()),
                    details: None,
                    identity: self.identity.clone(),
                })
                .await;
            self.record_terminal(activity_type, started, false);
            return Err(CadenceError::Other(
                "too many outstanding sessions".to_string(),
            ));
        };
        let crate::session::SessionRegistration {
            token: _token,
            mut done,
        } = registration;

        // Signal the workflow with the creation response (Go's
        // `SignalCreationResponse`); the workflow's `create_session` races this
        // signal against the creation activity's own future.
        let response = crabdance_workflow::session::SessionCreationResponse {
            tasklist: env.resource_tasklist.clone(),
            host_name: env.host.clone(),
            resource_id: env.resource_id.clone(),
        };
        let signal_sent = match serde_json::to_vec(&response)
            .map_err(|e| CadenceError::Other(format!("encode session response: {e}")))
        {
            Ok(payload) => self
                .service
                .signal_workflow_execution(SignalWorkflowExecutionRequest {
                    domain: task.workflow_domain.clone().unwrap_or_default(),
                    workflow_execution: task.workflow_execution.clone(),
                    signal_name: session_id.clone(),
                    input: Some(payload),
                    identity: self.identity.clone(),
                    // Deduplicate per creation attempt, not per session, so a
                    // retried creation activity's signal is not swallowed. The
                    // server persists this id as a UUID (a non-UUID string makes
                    // history's UpdateWorkflowExecution fail until the RPC
                    // deadline expires), so derive a *deterministic* v5 UUID
                    // from the session id + attempt.
                    request_id: uuid::Uuid::new_v5(
                        &uuid::Uuid::NAMESPACE_OID,
                        format!("session-creation-{session_id}-{}", task.attempt).as_bytes(),
                    )
                    .to_string(),
                    control: None,
                })
                .await
                .map(|_| ())
                .map_err(CadenceError::from),
            Err(e) => Err(e),
        };
        if let Err(e) = signal_sent {
            // The session was never confirmed to the workflow: fail the task so
            // Cadence can retry it; the guard rolls the token back.
            let _ = self
                .service
                .respond_activity_task_failed(RespondActivityTaskFailedRequest {
                    task_token: task.task_token.clone(),
                    reason: Some(format!("failed to signal session creation response: {e}")),
                    details: None,
                    identity: self.identity.clone(),
                })
                .await;
            self.record_terminal(activity_type, started, false);
            return Err(e);
        }

        // Long-running phase: heartbeat on an interval derived from the heartbeat
        // timeout until the session completes. Missing heartbeats (because this
        // worker died) is exactly what lets the server fail the session: the
        // creation activity times out with HEARTBEAT and the workflow marks the
        // session failed.
        let heartbeat_timeout =
            Duration::from_secs(task.heartbeat_timeout_seconds.unwrap_or(0) as u64);
        let interval = crate::session::session_heartbeat_interval(heartbeat_timeout);
        let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + interval, interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut worker_stop = self.worker_stop_channel.clone();

        enum SessionCreationOutcome {
            /// The session was completed (done channel fired).
            Completed,
            /// A retried creation attempt took over this session id.
            Superseded,
            /// The server requested cancellation via the heartbeat response.
            Cancelled,
            /// Heartbeating failed non-retryably: the task no longer exists
            /// server-side (e.g. it already heartbeat-timed out).
            Lost(CadenceError),
            /// The worker is shutting down.
            WorkerStopping,
        }

        let outcome = 'ticks: loop {
            tokio::select! {
                changed = done.changed() => match changed {
                    Ok(()) => {
                        if *done.borrow() {
                            break SessionCreationOutcome::Completed;
                        }
                    }
                    Err(_) => break SessionCreationOutcome::Superseded,
                },
                _ = ticker.tick() => {
                    // Retry transient failures with short exponential backoff
                    // *within* the tick (Go's `backoff.Retry` in the heartbeat
                    // op), bounded by the heartbeat interval — so a single
                    // transient transport error is not the session's only shot
                    // at heartbeating, while a persistent outage still surfaces
                    // to the server as missed heartbeats. Non-retryable errors
                    // (the task is gone server-side) exit immediately.
                    let tick_started = tokio::time::Instant::now();
                    let mut backoff = SESSION_HEARTBEAT_RETRY_INITIAL;
                    loop {
                        match self
                            .service
                            .record_activity_task_heartbeat(RecordActivityTaskHeartbeatRequest {
                                task_token: task.task_token.clone(),
                                details: None,
                                identity: self.identity.clone(),
                            })
                            .await
                        {
                            Ok(response) if response.cancel_requested => {
                                break 'ticks SessionCreationOutcome::Cancelled;
                            }
                            Ok(_) => break,
                            // Transient failure with retry budget left in this
                            // tick: back off and try again.
                            Err(e) if e.is_retryable()
                                && tick_started.elapsed() + backoff < interval =>
                            {
                                warn!(session_id = %session_id, error = %e,
                                      "session heartbeat failed (transient), retrying");
                                tokio::time::sleep(backoff).await;
                                backoff = (backoff * 2).min(SESSION_HEARTBEAT_RETRY_MAX);
                            }
                            // Transient failure, retry budget exhausted: keep the
                            // session alive and try again on the next tick.
                            Err(e) if e.is_retryable() => {
                                warn!(session_id = %session_id, error = %e,
                                      "session heartbeat failed (transient)");
                                break;
                            }
                            // Non-retryable: the activity is gone server-side.
                            Err(e) => {
                                break 'ticks SessionCreationOutcome::Lost(CadenceError::from(e));
                            }
                        }
                    }
                }
                _ = await_worker_stop(&mut worker_stop) => {
                    break SessionCreationOutcome::WorkerStopping;
                }
            }
        };

        // `_token` drops on return: the token is released on every path.
        match outcome {
            SessionCreationOutcome::Completed => {
                let send = self
                    .service
                    .respond_activity_task_completed(RespondActivityTaskCompletedRequest {
                        task_token: task.task_token.clone(),
                        result: Some(Vec::new()),
                        identity: self.identity.clone(),
                    })
                    .await
                    .map_err(CadenceError::from);
                self.record_terminal(activity_type, started, send.is_ok());
                send
            }
            SessionCreationOutcome::Superseded => {
                // The retry attempt owns the session (and its token) now; this
                // stale attempt's task token is already dead server-side.
                info!(session_id = %session_id, "session creation superseded by a newer attempt");
                self.record_terminal(activity_type, started, false);
                Err(CadenceError::Other(format!(
                    "session {session_id} creation superseded by a newer attempt"
                )))
            }
            SessionCreationOutcome::Cancelled | SessionCreationOutcome::WorkerStopping => {
                let _ = self
                    .service
                    .respond_activity_task_canceled(RespondActivityTaskCanceledRequest {
                        task_token: task.task_token.clone(),
                        details: None,
                        identity: self.identity.clone(),
                    })
                    .await;
                self.record_terminal(activity_type, started, false);
                Err(CadenceError::Canceled(CanceledError::new(Vec::new())))
            }
            SessionCreationOutcome::Lost(e) => {
                // Nothing to respond to — the server already closed the task
                // (this is the worker-death detection surfacing on a still-alive
                // worker, e.g. after a long network partition).
                warn!(session_id = %session_id, error = %e, "session creation task lost");
                self.record_terminal(activity_type, started, false);
                Err(e)
            }
        }
    }

    /// Serve the internal session-completion activity: notify the session's
    /// long-running creation activity through the in-worker done channel (Go's
    /// `sessionCompletionActivity` → `CompleteSession`); the creation activity
    /// then finishes and its guard releases the token.
    async fn handle_session_completion(
        &self,
        task: &PollForActivityTaskResponse,
        env: &Arc<crate::session::SessionEnvironment>,
        activity_type: &str,
        started: Instant,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        let session_id =
            String::from_utf8(task.input.clone().unwrap_or_default()).unwrap_or_default();
        env.complete_session(&session_id);
        // Record the terminal metric from the RPC result (not before it), matching the
        // session-creation path — a failed response is a failed task.
        let send = self
            .service
            .respond_activity_task_completed(RespondActivityTaskCompletedRequest {
                task_token: task.task_token.clone(),
                result: Some(Vec::new()),
                identity: self.identity.clone(),
            })
            .await
            .map_err(CadenceError::from);
        self.record_terminal(activity_type, started, send.is_ok());
        send
    }

    /// Inject the worker's configured payload converter, threaded into every
    /// `ActivityContext` this handler builds.
    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.data_converter = converter;
        self
    }

    /// Inject the worker's around-execution interceptors. They wrap each activity
    /// execution (before/veto + after/timing).
    pub fn with_interceptors(
        mut self,
        interceptors: Vec<Arc<dyn crabdance_core::Interceptor>>,
    ) -> Self {
        self.interceptors = InterceptorChain::new(interceptors);
        self
    }

    /// Inject the worker's context propagators, used to extract the propagation
    /// context from the activity task header for interceptors.
    pub fn with_context_propagators(
        mut self,
        propagators: Vec<Arc<dyn ContextPropagator>>,
    ) -> Self {
        self.context_propagators = propagators;
        self
    }

    /// Handle an activity task. Owns the lifecycle: emit `started`, run the activity
    /// to an `ActivityDisposition`, then report that disposition once.
    pub async fn handle(
        &self,
        task: PollForActivityTaskResponse,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        info!(
            activity_id = ?task.activity_id,
            "received activity task"
        );

        // Malformed-poll guards: not a real activity invocation, so no lifecycle metrics.
        if task.task_token.is_empty() {
            warn!("empty task token, skipping activity task");
            return Err(CadenceError::Other("Empty task token received".to_string()));
        }
        let activity_type = task
            .activity_type
            .as_ref()
            .ok_or_else(|| CadenceError::Other("Activity type missing from task".to_string()))?
            .name
            .clone();

        info!(activity_type = %activity_type, "handling activity task");
        let started = std::time::Instant::now();
        crate::metrics::incr(
            crate::metrics::ACTIVITY_TASK_STARTED,
            crate::metrics::TAG_ACTIVITY_TYPE,
            &activity_type,
        );

        // Internal session activities have a distinct lifecycle (no interceptors /
        // registry); they report their own terminal metric via `record_terminal`.
        if let Some(env) = self.session_environment.clone() {
            if activity_type == crabdance_workflow::SESSION_CREATION_ACTIVITY {
                return self
                    .handle_session_creation(&task, &env, &activity_type, started)
                    .await;
            }
            if activity_type == crabdance_workflow::SESSION_COMPLETION_ACTIVITY {
                return self
                    .handle_session_completion(&task, &env, &activity_type, started)
                    .await;
            }
        }

        // Build the interceptor context once (only when interceptors are configured).
        let interceptor_ctx = if self.interceptors.is_empty() {
            None
        } else {
            let (workflow_id, run_id) = task
                .workflow_execution
                .as_ref()
                .map(|we| (we.workflow_id.clone(), we.run_id.clone()))
                .unwrap_or_default();
            Some(InterceptorContext {
                operation: Operation::Activity,
                name: activity_type.clone(),
                workflow_id,
                run_id,
                is_replaying: false,
                propagation: extract_propagation(&task.header, &self.context_propagators),
            })
        };

        let disposition = self
            .run_activity(&task, &activity_type, interceptor_ctx.as_ref())
            .await;
        self.report_disposition(
            &task,
            &activity_type,
            interceptor_ctx.as_ref(),
            started,
            disposition,
        )
        .await
    }

    /// Run the activity to a terminal [`ActivityDisposition`] — interceptor veto,
    /// registry lookup, and execution. Performs **no** server I/O and emits **no**
    /// terminal metric, so it can be exercised through its return value.
    async fn run_activity(
        &self,
        task: &PollForActivityTaskResponse,
        activity_type: &str,
        interceptor_ctx: Option<&InterceptorContext>,
    ) -> ActivityDisposition {
        // before-hook: a veto fails the activity without executing it (policy gate /
        // fault injection).
        if let Some(ictx) = interceptor_ctx {
            if let Err(veto) = self.interceptors.before(ictx) {
                warn!(activity_type, error = %veto, "activity vetoed by interceptor");
                return ActivityDisposition::Failed {
                    reason: "InterceptorVeto".to_string(),
                    details: Some(format!("Activity vetoed by interceptor: {veto}").into_bytes()),
                    error: veto,
                };
            }
        }

        // Look up activity in registry
        let activity = match self.registry.get_activity(activity_type) {
            Some(a) => a,
            None => {
                tracing::warn!("Activity '{activity_type}' not registered in registry");
                return ActivityDisposition::Failed {
                    reason: format!("Activity '{activity_type}' not registered"),
                    details: None,
                    error: CadenceError::Other(format!(
                        "Activity '{activity_type}' not registered"
                    )),
                };
            }
        };

        // Create synchronization primitives
        let heartbeat_details = Arc::new(Mutex::new(None));
        // Kept so a cancelled outcome can echo the activity's last-reported heartbeat
        // details as the cancel details (the `heartbeat_details` handle itself is moved
        // into the heartbeat manager below).
        let cancel_details = heartbeat_details.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (server_cancel_tx, mut server_cancel_rx) = broadcast::channel(1);

        // Handle server cancellation signal
        let cancelled_clone = cancelled.clone();
        tokio::spawn(async move {
            if server_cancel_rx.recv().await.is_ok() {
                cancelled_clone.store(true, Ordering::Relaxed);
            }
        });

        // Create runtime
        let runtime = Arc::new(ActivityRuntimeImpl {
            heartbeat_details: heartbeat_details.clone(),
            cancelled: cancelled.clone(),
        });

        // Create activity info
        let activity_info = crabdance_activity::ActivityInfo {
            activity_id: task.activity_id.clone(),
            activity_type: activity_type.to_string(),
            task_token: task.task_token.clone(),
            workflow_execution: crabdance_activity::WorkflowExecution {
                workflow_id: task
                    .workflow_execution
                    .as_ref()
                    .map(|we| we.workflow_id.clone())
                    .unwrap_or_default(),
                run_id: task
                    .workflow_execution
                    .as_ref()
                    .map(|we| we.run_id.clone())
                    .unwrap_or_default(),
            },
            attempt: task.attempt,
            // Populate the schedule/start times from the poll response's
            // nanosecond timestamps, matching Go's `WithActivityTask`
            // (internal/activity.go): scheduledTimestamp is derived from the
            // task's ScheduledTimestampOfThisAttempt, and startedTimestamp from
            // StartedTimestamp. Activities reading `get_info().scheduled_time`
            // (e.g. for schedule-to-close budgeting) rely on these being the
            // task's real timestamps rather than the local wall clock. A task
            // missing a timestamp falls back to the local clock rather than a
            // misleading Unix epoch.
            scheduled_time: task
                .scheduled_timestamp_of_this_attempt
                .map(chrono::DateTime::from_timestamp_nanos)
                .unwrap_or_else(chrono::Utc::now),
            started_time: task
                .started_timestamp
                .map(chrono::DateTime::from_timestamp_nanos)
                .unwrap_or_else(chrono::Utc::now),
            deadline: self.calculate_deadline(task),
            heartbeat_timeout: Duration::from_secs(
                task.heartbeat_timeout_seconds.unwrap_or(0) as u64
            ),
            heartbeat_details: task.heartbeat_details.clone(),
        };

        // Create activity context
        let mut context = match &self.resources {
            Some(resources) => crabdance_activity::ActivityContext::with_resources(
                activity_info,
                Some(runtime),
                resources.clone(),
            ),
            None => crabdance_activity::ActivityContext::new(activity_info, Some(runtime)),
        }
        .with_converter(self.data_converter.clone());

        // Thread the worker-stop signal into the context so the activity can
        // observe shutdown and wind down early (Go's `GetWorkerStopChannel`).
        if let Some(channel) = &self.worker_stop_channel {
            context.set_worker_stop_channel(channel.clone());
        }

        // Expose the propagated trace context / baggage from the task header to
        // activity code (Go extracts the header into the activity's
        // `context.Context` through the worker's contextPropagators).
        if !self.context_propagators.is_empty() {
            context.set_propagation_context(extract_propagation(
                &task.header,
                &self.context_propagators,
            ));
        }

        // Start heartbeat if needed
        let heartbeat_timeout =
            Duration::from_secs(task.heartbeat_timeout_seconds.unwrap_or(0) as u64);
        let (cancel_heartbeat_tx, cancel_heartbeat_rx) = oneshot::channel();

        let _heartbeat_handle = if heartbeat_timeout > Duration::from_secs(0) {
            Some(self.heartbeat_manager.start_heartbeat(
                task.task_token.clone(),
                heartbeat_timeout,
                cancel_heartbeat_rx,
                Some(server_cancel_tx),
                heartbeat_details,
            ))
        } else {
            None
        };

        // Execute activity with panic recovery
        let input = task.input.clone();
        info!(activity_type = %activity_type, "executing activity");
        let context_ref = &context;
        let future = activity.execute(context_ref, input);

        // Span for the activity execution. Under the `otel` feature it is parented to
        // the remote trace carried in the task header, so the activity span joins the
        // workflow's trace (W3C `traceparent`).
        let exec_span = tracing::info_span!("activity.execute", activity_type = %activity_type);
        #[cfg(feature = "otel")]
        crate::otel::set_remote_parent(&exec_span, task.header.as_ref());

        // Execute with panic recovery via `catch_unwind`. A process-wide panic hook
        // (installed once) records the backtrace of the panicking activity into a
        // thread-local slot so we can thread it into the encoded `PanicError`,
        // mirroring Go's `getStackTraceRaw` + `newPanicError(value, stackTrace)` at
        // the activity recover site. Catching inline (rather than via
        // `tokio::spawn`) keeps the panic and the capture on the same thread, which
        // is what lets `take_captured_backtrace` recover the right stack.
        crate::panic_capture::install_panic_backtrace_hook();
        let instrumented = tracing::Instrument::instrument(future, exec_span);
        let result = std::panic::AssertUnwindSafe(instrumented)
            .catch_unwind()
            .await;

        // Stop heartbeat
        let _ = cancel_heartbeat_tx.send(());

        let execution_result = match result {
            Ok(Ok(output)) => {
                info!(activity_type = %activity_type, "activity execution succeeded");
                Ok(output)
            }
            Ok(Err(e)) => {
                error!(
                    activity_type = %activity_type,
                    error = %e,
                    "activity execution failed"
                );
                Err(e)
            }
            Err(panic_payload) => {
                let panic_msg = crate::panic_capture::panic_message(panic_payload.as_ref());
                // The panic hook stashed the backtrace on this thread during
                // unwinding; recover it now (empty if unavailable).
                let stack_trace =
                    crate::panic_capture::take_captured_backtrace().unwrap_or_default();
                error!(
                    activity_type = %activity_type,
                    panic_msg = %panic_msg,
                    "activity panicked"
                );
                Err(ActivityError::panicked(
                    format!("Activity panicked: {panic_msg}"),
                    stack_trace,
                ))
            }
        };

        // Map the execution result to a terminal disposition.
        match execution_result {
            Ok(output) => ActivityDisposition::Completed(output),
            // Async completion: the activity asked not to be auto-responded.
            Err(err) if err.is_result_pending() => ActivityDisposition::Pending,
            // Cancellation is reported to the server as canceled (not failed), so history
            // records `ActivityTaskCanceled`. Preserve the activity's last-reported
            // heartbeat details as the cancel details — this also covers cancels
            // delivered via the heartbeat response (which flip `is_cancelled`).
            Err(ActivityError::Cancelled { details }) => {
                tracing::info!(activity_type, "activity cancelled");
                // An activity that returned explicit cancel details (Go's
                // `NewCanceledError(details)`) wins; otherwise fall back to the
                // last-reported heartbeat details (covers cancels delivered via the
                // heartbeat response, which flip `is_cancelled`).
                let details = match details {
                    Some(d) => Some(d),
                    None => cancel_details.lock().unwrap().clone(),
                };
                ActivityDisposition::Canceled { details }
            }
            Err(err) => {
                tracing::error!(activity_type, ?err, "activity failed");
                let (reason, details) = activity_failure_reason(&err);
                ActivityDisposition::Failed {
                    reason,
                    details,
                    error: CadenceError::Other(err.to_string()),
                }
            }
        }
    }

    /// Report a terminal [`ActivityDisposition`] once: fire the interceptor
    /// `after`-hook, emit the terminal metric + latency, and send the server
    /// response. [`ActivityDisposition::Pending`] is non-terminal — it does none of
    /// these (the result is delivered out of band).
    async fn report_disposition(
        &self,
        task: &PollForActivityTaskResponse,
        activity_type: &str,
        interceptor_ctx: Option<&InterceptorContext>,
        started: Instant,
        disposition: ActivityDisposition,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        if let ActivityDisposition::Pending = disposition {
            info!(
                activity_type,
                "activity result pending; not auto-responding (async completion)"
            );
            // Non-terminal: no completed/failed, no after-hook. Counted distinctly so
            // the started/terminal tallies still reconcile.
            crate::metrics::incr(
                crate::metrics::ACTIVITY_TASK_ASYNC_PENDING,
                crate::metrics::TAG_ACTIVITY_TYPE,
                activity_type,
            );
            return Ok(RespondActivityTaskCompletedResponse {});
        }

        let success = matches!(disposition, ActivityDisposition::Completed(_));

        // after-hook: every terminal outcome the before-hook saw gets an after.
        if let Some(ictx) = interceptor_ctx {
            self.interceptors.after(
                ictx,
                &Outcome {
                    duration: started.elapsed(),
                    success,
                },
            );
        }
        self.record_terminal(activity_type, started, success);

        match disposition {
            ActivityDisposition::Completed(output) => {
                info!(activity_type, "sending activity complete response");
                self.service
                    .respond_activity_task_completed(RespondActivityTaskCompletedRequest {
                        task_token: task.task_token.clone(),
                        result: Some(output),
                        identity: self.identity.clone(),
                    })
                    .await
                    .map_err(CadenceError::from)
            }
            ActivityDisposition::Failed {
                reason,
                details,
                error,
            } => {
                self.service
                    .respond_activity_task_failed(RespondActivityTaskFailedRequest {
                        task_token: task.task_token.clone(),
                        reason: Some(reason),
                        details,
                        identity: self.identity.clone(),
                    })
                    .await?;
                Err(error)
            }
            ActivityDisposition::Canceled { details } => {
                info!(activity_type, "sending activity canceled response");
                self.service
                    .respond_activity_task_canceled(RespondActivityTaskCanceledRequest {
                        task_token: task.task_token.clone(),
                        details: details.clone(),
                        identity: self.identity.clone(),
                    })
                    .await?;
                Err(CadenceError::Canceled(CanceledError::new(
                    details.unwrap_or_default(),
                )))
            }
            ActivityDisposition::Pending => unreachable!("pending handled above"),
        }
    }

    /// Emit the terminal counter (`completed`/`failed`) + latency for an activity
    /// type. The one place the started/terminal balance is kept.
    fn record_terminal(&self, activity_type: &str, started: Instant, success: bool) {
        let counter = if success {
            crate::metrics::ACTIVITY_TASK_COMPLETED
        } else {
            crate::metrics::ACTIVITY_TASK_FAILED
        };
        crate::metrics::incr(counter, crate::metrics::TAG_ACTIVITY_TYPE, activity_type);
        crate::metrics::record_latency(
            crate::metrics::ACTIVITY_TASK_LATENCY,
            crate::metrics::TAG_ACTIVITY_TYPE,
            activity_type,
            started.elapsed(),
        );
    }

    /// Calculate activity deadline from task timeouts
    fn calculate_deadline(&self, task: &PollForActivityTaskResponse) -> Option<Instant> {
        // Use schedule_to_close_timeout as the overall deadline
        let timeout_seconds = task.schedule_to_close_timeout_seconds.unwrap_or(0);
        if timeout_seconds > 0 {
            Some(Instant::now() + Duration::from_secs(timeout_seconds as u64))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabdance_workflow::future::boxed_error;

    use crate::test_support::{Stubbed, WorkflowServiceStub};

    fn details_string(details: Option<Vec<u8>>) -> String {
        String::from_utf8(details.expect("expected details")).unwrap()
    }

    #[test]
    fn failure_reason_maps_each_variant_to_go_scheme() {
        use crabdance_core::{ERR_REASON_CANCELED, ERR_REASON_GENERIC, ERR_REASON_PANIC};
        use crabdance_proto::shared::TimeoutType;

        // Non-custom, non-panic error variants collapse to a generic failure whose
        // details carry the display string (Go's `default`/GenericError branch).
        for (err, msg) in [
            (ActivityError::ExecutionFailed(boxed_error("boom")), "boom"),
            (ActivityError::Retryable(boxed_error("again")), "again"),
            (ActivityError::NonRetryable(boxed_error("nope")), "nope"),
            (ActivityError::Application(boxed_error("app")), "app"),
            (
                ActivityError::RetryableWithDelay(boxed_error("later"), 5),
                "later",
            ),
        ] {
            let (got_reason, details) = activity_failure_reason(&err);
            assert_eq!(got_reason, ERR_REASON_GENERIC);
            assert!(details_string(details).contains(msg));
        }

        // Panic: reason is cadenceInternal:Panic; details are two JSON values
        // (message, stack trace). The captured stack trace propagates through the
        // encoding rather than being replaced with an empty string.
        let (reason, details) =
            activity_failure_reason(&ActivityError::panicked("kaboom", "frame_a\nframe_b"));
        assert_eq!(reason, ERR_REASON_PANIC);
        let (msg, stack) =
            crabdance_core::decode_panic_details(&details.expect("panic carries details"));
        assert!(msg.contains("kaboom"));
        assert_eq!(stack, "frame_a\nframe_b");

        // Cancellation: cadenceInternal:Canceled, no details.
        let (reason, details) = activity_failure_reason(&ActivityError::cancelled());
        assert_eq!(reason, ERR_REASON_CANCELED);
        assert!(details.is_none());

        // Timeout: cadenceInternal:Timeout <TYPE>, type preserved in the reason.
        let (reason, details) =
            activity_failure_reason(&ActivityError::Timeout(TimeoutType::Heartbeat));
        assert_eq!(reason, "cadenceInternal:Timeout HEARTBEAT");
        assert!(details.is_none());

        // Custom error: reason and typed details survive to the wire.
        let (reason, details) = activity_failure_reason(&ActivityError::custom(
            "BizError",
            &serde_json::json!({"code": 7}),
        ));
        assert_eq!(reason, "BizError");
        let details = details.expect("custom carries details");
        let value: serde_json::Value = serde_json::Deserializer::from_slice(&details)
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(value, serde_json::json!({"code": 7}));
    }

    /// The activity terminal response the worker sent to the server, captured by
    /// [`RecordingService`] so tests can assert the *kind* (completed / failed /
    /// canceled) rather than just the payload.
    #[derive(Debug, Clone, PartialEq)]
    enum RecordedResponse {
        Completed { result: Option<Vec<u8>> },
        Failed { details: Option<Vec<u8>> },
        Canceled { details: Option<Vec<u8>> },
    }

    /// A [`WorkflowService`] test double that records the activity terminal responses
    /// (and, for the session tests, workflow signals and heartbeats). Only those RPCs
    /// are stubbed; every other method panics via [`WorkflowServiceStub`] because the
    /// activity handler never calls them here.
    #[derive(Default)]
    struct RecordingService {
        responses: std::sync::Mutex<Vec<RecordedResponse>>,
        /// Workflow signals sent through the service (session-creation responses).
        signals: std::sync::Mutex<Vec<SignalWorkflowExecutionRequest>>,
        /// When set, `signal_workflow_execution` fails (transportedly).
        fail_signals: AtomicBool,
        /// When set, heartbeat responses request cancellation.
        heartbeat_cancel: AtomicBool,
        /// When set, heartbeats fail non-retryably (entity-not-exists), as after
        /// the server already timed the task out.
        heartbeat_not_found: AtomicBool,
        /// Number of leading heartbeat attempts to fail with a *retryable*
        /// transport error (a transient timeout) before succeeding.
        heartbeat_transient_failures: std::sync::atomic::AtomicUsize,
        heartbeat_count: std::sync::atomic::AtomicUsize,
    }

    impl RecordingService {
        /// The most recent terminal response, if any.
        fn recorded(&self) -> Option<RecordedResponse> {
            self.responses.lock().unwrap().last().cloned()
        }

        /// All terminal responses, in order.
        fn recorded_all(&self) -> Vec<RecordedResponse> {
            self.responses.lock().unwrap().clone()
        }

        fn recorded_signals(&self) -> Vec<SignalWorkflowExecutionRequest> {
            self.signals.lock().unwrap().clone()
        }

        fn heartbeats(&self) -> usize {
            self.heartbeat_count.load(Ordering::Relaxed)
        }
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for RecordingService {
        async fn respond_activity_task_completed(
            &self,
            request: RespondActivityTaskCompletedRequest,
        ) -> Result<RespondActivityTaskCompletedResponse, TransportError> {
            self.responses
                .lock()
                .unwrap()
                .push(RecordedResponse::Completed {
                    result: request.result,
                });
            Ok(RespondActivityTaskCompletedResponse {})
        }

        async fn respond_activity_task_failed(
            &self,
            request: RespondActivityTaskFailedRequest,
        ) -> Result<RespondActivityTaskFailedResponse, TransportError> {
            self.responses
                .lock()
                .unwrap()
                .push(RecordedResponse::Failed {
                    details: request.details,
                });
            Ok(RespondActivityTaskFailedResponse {})
        }

        async fn respond_activity_task_canceled(
            &self,
            request: RespondActivityTaskCanceledRequest,
        ) -> Result<RespondActivityTaskCanceledResponse, TransportError> {
            self.responses
                .lock()
                .unwrap()
                .push(RecordedResponse::Canceled {
                    details: request.details,
                });
            Ok(RespondActivityTaskCanceledResponse {})
        }

        async fn signal_workflow_execution(
            &self,
            request: SignalWorkflowExecutionRequest,
        ) -> Result<SignalWorkflowExecutionResponse, TransportError> {
            if self.fail_signals.load(Ordering::Relaxed) {
                return Err(TransportError::Timeout(Duration::from_secs(1)));
            }
            self.signals.lock().unwrap().push(request);
            Ok(SignalWorkflowExecutionResponse {})
        }

        async fn record_activity_task_heartbeat(
            &self,
            _r: RecordActivityTaskHeartbeatRequest,
        ) -> Result<RecordActivityTaskHeartbeatResponse, TransportError> {
            self.heartbeat_count.fetch_add(1, Ordering::Relaxed);
            if self.heartbeat_not_found.load(Ordering::Relaxed) {
                return Err(TransportError::Server(
                    crabdance_core::ServerError::EntityNotExists {
                        message: "activity task not found".to_string(),
                    },
                ));
            }
            if self
                .heartbeat_transient_failures
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(TransportError::Timeout(Duration::from_secs(1)));
            }
            Ok(RecordActivityTaskHeartbeatResponse {
                cancel_requested: self.heartbeat_cancel.load(Ordering::Relaxed),
            })
        }
    }

    fn handler_with(service: Arc<Stubbed<RecordingService>>) -> ActivityTaskHandler {
        ActivityTaskHandler::new(
            service,
            Arc::new(crate::registry::WorkflowRegistry::new()),
            "test-identity".to_string(),
            None,
        )
    }

    fn task_with_token(token: &[u8]) -> PollForActivityTaskResponse {
        PollForActivityTaskResponse {
            task_token: token.to_vec(),
            workflow_execution: None,
            activity_id: "act-1".to_string(),
            activity_type: Some(crabdance_proto::shared::ActivityType {
                name: "TestActivity".to_string(),
            }),
            input: None,
            scheduled_timestamp: None,
            started_timestamp: None,
            schedule_to_close_timeout_seconds: None,
            start_to_close_timeout_seconds: None,
            heartbeat_timeout_seconds: None,
            attempt: 0,
            scheduled_timestamp_of_this_attempt: None,
            heartbeat_details: None,
            workflow_type: None,
            workflow_domain: None,
            header: None,
        }
    }

    /// A cancelled outcome is reported via `RespondActivityTaskCanceled` (not failed),
    /// preserving the cancel details — so history records `ActivityTaskCanceled`.
    #[tokio::test]
    async fn canceled_disposition_responds_canceled_with_details() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        let handler = handler_with(service.clone());
        let task = task_with_token(b"tok-cancel");

        let result = handler
            .report_disposition(
                &task,
                "TestActivity",
                None,
                Instant::now(),
                ActivityDisposition::Canceled {
                    details: Some(b"cancel-progress".to_vec()),
                },
            )
            .await;

        // The lifecycle surfaces the cancellation to the caller as a CanceledError...
        assert!(matches!(result, Err(CadenceError::Canceled(_))));
        // ...and the server saw a canceled response carrying the details, not a failure.
        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Canceled {
                details: Some(b"cancel-progress".to_vec())
            })
        );
    }

    /// An activity that ends in `ActivityError::Cancelled` (however triggered —
    /// including a cancel delivered via the heartbeat response, which flips
    /// `is_cancelled` and makes the activity return `Cancelled`) maps to a `Canceled`
    /// disposition — not a `Failed` one — so it is later reported as canceled.
    #[tokio::test]
    async fn cancelled_error_maps_to_canceled_disposition() {
        #[derive(Clone)]
        struct CancelActivity;

        impl crate::registry::Activity for CancelActivity {
            fn execute(
                &self,
                _ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                Box::pin(async { Err(ActivityError::cancelled()) })
            }
        }

        let service = Arc::new(Stubbed(RecordingService::default()));
        let registry = crate::registry::WorkflowRegistry::new();
        registry.register_activity("TestActivity", Box::new(CancelActivity));
        let handler = ActivityTaskHandler::new(
            service,
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        );
        let task = task_with_token(b"tok-cancel-2");

        let disposition = handler.run_activity(&task, "TestActivity", None).await;
        assert!(
            matches!(disposition, ActivityDisposition::Canceled { .. }),
            "expected Canceled disposition, got {disposition:?}"
        );
    }

    /// The propagated trace context carried on the activity task's `header` is
    /// exposed to activity code via `ActivityContext::propagation_context()`
    /// when the worker has context propagators configured (issue #39). This is
    /// the receiving end of the start → workflow → activity header chain.
    #[tokio::test]
    async fn activity_context_exposes_propagated_header_value() {
        #[derive(Clone)]
        struct EchoTraceparentActivity;

        impl crate::registry::Activity for EchoTraceparentActivity {
            fn execute(
                &self,
                ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                let traceparent = ctx
                    .propagation_context()
                    .get(crabdance_core::TRACEPARENT_HEADER)
                    .map(|v| v.to_vec())
                    .unwrap_or_default();
                Box::pin(async move { Ok(traceparent) })
            }
        }

        let service = Arc::new(Stubbed(RecordingService::default()));
        let registry = crate::registry::WorkflowRegistry::new();
        registry.register_activity("TestActivity", Box::new(EchoTraceparentActivity));
        let handler = ActivityTaskHandler::new(
            service,
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        )
        .with_context_propagators(vec![Arc::new(crabdance_core::W3CTraceContextPropagator)]);

        let mut task = task_with_token(b"tok-propagation");
        let mut fields = std::collections::HashMap::new();
        fields.insert(
            crabdance_core::TRACEPARENT_HEADER.to_string(),
            b"00-activity-trace-01".to_vec(),
        );
        task.header = Some(crabdance_proto::shared::Header { fields });

        let disposition = handler.run_activity(&task, "TestActivity", None).await;
        match disposition {
            ActivityDisposition::Completed(result) => assert_eq!(
                result,
                b"00-activity-trace-01".to_vec(),
                "the activity must observe the propagated traceparent"
            ),
            other => panic!("expected Completed disposition, got {other:?}"),
        }
    }

    /// A long-running activity can observe the worker-stop signal through its
    /// context (`worker_stopping()`), wind down early, and have its result reported
    /// through the transport (issue #59). This is the Go `GetWorkerStopChannel`
    /// parity: the activity parks until the worker begins stopping, then returns.
    #[tokio::test]
    async fn activity_observes_worker_stop_signal_and_reports_result() {
        #[derive(Clone)]
        struct WindDownActivity;

        impl crate::registry::Activity for WindDownActivity {
            fn execute(
                &self,
                ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                // The returned future is `'static`, so capture what we need from the
                // borrowed context by cloning it.
                let ctx = ctx.clone();
                Box::pin(async move {
                    // Block until the worker signals shutdown, then wind down early.
                    ctx.worker_stopping().await;
                    Ok(b"wound-down".to_vec())
                })
            }
        }

        let service = Arc::new(Stubbed(RecordingService::default()));
        let registry = crate::registry::WorkflowRegistry::new();
        registry.register_activity("TestActivity", Box::new(WindDownActivity));
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handler = ActivityTaskHandler::new(
            service.clone(),
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        )
        .with_worker_stop_channel(stop_rx);
        let task = task_with_token(b"tok-winddown");

        let handle = tokio::spawn(async move { handler.handle(task).await });

        // The activity is parked on the stop signal: nothing reported yet.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            service.recorded().is_none(),
            "activity must wait for the worker-stop signal before finishing"
        );

        // Signal shutdown; the activity observes it via its context and completes.
        stop_tx.send(true).expect("send worker-stop signal");

        handle
            .await
            .expect("join activity task")
            .expect("activity completes after observing shutdown");

        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Completed {
                result: Some(b"wound-down".to_vec())
            }),
            "the wound-down result must be reported through the transport"
        );
    }

    /// The activity context's `scheduled_time`/`started_time` are populated from
    /// the poll response's nanosecond timestamps (Go's `WithActivityTask`), not
    /// the local wall clock — so activities budgeting against
    /// `get_info().scheduled_time` see the task's real schedule time.
    #[tokio::test]
    async fn activity_info_carries_task_scheduled_and_started_timestamps() {
        type Captured = Arc<
            std::sync::Mutex<
                Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
            >,
        >;

        #[derive(Clone)]
        struct CapturingActivity {
            captured: Captured,
        }

        impl crate::registry::Activity for CapturingActivity {
            fn execute(
                &self,
                ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                let info = ctx.get_info();
                *self.captured.lock().unwrap() = Some((info.scheduled_time, info.started_time));
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        // Distinct, non-zero nanosecond timestamps so the assertion cannot pass
        // by coincidence with the wall clock or the epoch.
        let scheduled_nanos: i64 = 1_700_000_000_123_456_789;
        let started_nanos: i64 = 1_700_000_005_987_654_321;

        let captured: Captured = Arc::new(std::sync::Mutex::new(None));
        let registry = crate::registry::WorkflowRegistry::new();
        registry.register_activity(
            "TestActivity",
            Box::new(CapturingActivity {
                captured: captured.clone(),
            }),
        );
        let service = Arc::new(Stubbed(RecordingService::default()));
        let handler = ActivityTaskHandler::new(
            service,
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        );

        let mut task = task_with_token(b"tok-timestamps");
        task.scheduled_timestamp_of_this_attempt = Some(scheduled_nanos);
        task.started_timestamp = Some(started_nanos);

        let disposition = handler.run_activity(&task, "TestActivity", None).await;
        assert!(
            matches!(disposition, ActivityDisposition::Completed(_)),
            "expected Completed disposition, got {disposition:?}"
        );

        let (scheduled, started) = captured.lock().unwrap().expect("activity ran and captured");
        assert_eq!(
            scheduled,
            chrono::DateTime::from_timestamp_nanos(scheduled_nanos)
        );
        assert_eq!(
            started,
            chrono::DateTime::from_timestamp_nanos(started_nanos)
        );
    }

    #[tokio::test]
    async fn activity_info_falls_back_to_now_when_task_timestamps_missing() {
        type Captured = Arc<
            std::sync::Mutex<
                Option<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
            >,
        >;

        #[derive(Clone)]
        struct CapturingActivity {
            captured: Captured,
        }

        impl crate::registry::Activity for CapturingActivity {
            fn execute(
                &self,
                ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                let info = ctx.get_info();
                *self.captured.lock().unwrap() = Some((info.scheduled_time, info.started_time));
                Box::pin(async { Ok(Vec::new()) })
            }
        }

        let captured: Captured = Arc::new(std::sync::Mutex::new(None));
        let registry = crate::registry::WorkflowRegistry::new();
        registry.register_activity(
            "TestActivity",
            Box::new(CapturingActivity {
                captured: captured.clone(),
            }),
        );
        let service = Arc::new(Stubbed(RecordingService::default()));
        let handler = ActivityTaskHandler::new(
            service,
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        );

        // No timestamps on the task: the info must fall back to the local
        // clock, never the Unix epoch.
        let before = chrono::Utc::now();
        let mut task = task_with_token(b"tok-missing-timestamps");
        task.scheduled_timestamp_of_this_attempt = None;
        task.started_timestamp = None;

        let disposition = handler.run_activity(&task, "TestActivity", None).await;
        assert!(
            matches!(disposition, ActivityDisposition::Completed(_)),
            "expected Completed disposition, got {disposition:?}"
        );
        let after = chrono::Utc::now();

        let (scheduled, started) = captured.lock().unwrap().expect("activity ran and captured");
        assert!(
            scheduled >= before && scheduled <= after,
            "scheduled_time {scheduled} not within [{before}, {after}]"
        );
        assert!(
            started >= before && started <= after,
            "started_time {started} not within [{before}, {after}]"
        );
    }

    // ------------------------------------------------------------------------------
    // Session-creation activity (issue #43): long-running + heartbeating, with an
    // RAII token guard so worker death / cancellation / failure reclaims the slot.
    // ------------------------------------------------------------------------------

    /// A poll task for the internal session-creation activity of `session_id`,
    /// with a 1s heartbeat timeout (heartbeat interval ~333ms).
    fn session_creation_task(token: &[u8], session_id: &str) -> PollForActivityTaskResponse {
        let mut task = task_with_token(token);
        task.activity_type = Some(crabdance_proto::shared::ActivityType {
            name: crabdance_workflow::SESSION_CREATION_ACTIVITY.to_string(),
        });
        task.input = Some(session_id.as_bytes().to_vec());
        task.heartbeat_timeout_seconds = Some(1);
        task.workflow_domain = Some("test-domain".to_string());
        task.workflow_execution = Some(crabdance_proto::shared::WorkflowExecution {
            workflow_id: "wf-session".to_string(),
            run_id: "run-session".to_string(),
        });
        task
    }

    fn session_completion_task(token: &[u8], session_id: &str) -> PollForActivityTaskResponse {
        let mut task = task_with_token(token);
        task.activity_type = Some(crabdance_proto::shared::ActivityType {
            name: crabdance_workflow::SESSION_COMPLETION_ACTIVITY.to_string(),
        });
        task.input = Some(session_id.as_bytes().to_vec());
        task
    }

    fn session_handler(
        service: Arc<Stubbed<RecordingService>>,
        env: Arc<crate::session::SessionEnvironment>,
    ) -> Arc<ActivityTaskHandler> {
        Arc::new(handler_with(service).with_session_environment(env))
    }

    /// Wait (bounded) until `condition` holds.
    async fn wait_until(condition: impl Fn() -> bool) {
        for _ in 0..500 {
            if condition() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not reached within 5s");
    }

    /// The full worker-side session lifecycle: the creation activity acquires a
    /// token, signals the workflow with the resource task list, stays running
    /// (heartbeating) instead of completing, and only completes — releasing the
    /// token — once the completion activity notifies it.
    #[tokio::test]
    async fn session_creation_signals_response_and_completes_via_completion_activity() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        let env = crate::session::SessionEnvironment::new("res-1", 2);
        let handler = session_handler(service.clone(), env.clone());

        let creation = {
            let handler = handler.clone();
            let task = session_creation_task(b"tok-sess-create", "sess-1");
            tokio::spawn(async move { handler.handle(task).await })
        };

        // Establishment: the workflow is signalled on the session-id channel with
        // the creation response, while the activity itself keeps running.
        let svc = service.clone();
        wait_until(move || !svc.recorded_signals().is_empty()).await;
        let signal = service.recorded_signals().remove(0);
        assert_eq!(signal.signal_name, "sess-1");
        assert_eq!(signal.domain, "test-domain");
        // The server persists the request id as a UUID; a non-UUID string makes
        // history's UpdateWorkflowExecution fail until the RPC deadline expires.
        // It must also be deterministic per (session, attempt) for dedup.
        let request_uuid = uuid::Uuid::parse_str(&signal.request_id)
            .expect("request id must be a wire-valid UUID");
        assert_eq!(
            request_uuid,
            uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, b"session-creation-sess-1-0"),
            "request id is the deterministic v5 UUID of session id + attempt"
        );
        let response: crabdance_workflow::session::SessionCreationResponse =
            serde_json::from_slice(&signal.input.expect("signal carries the response")).unwrap();
        assert_eq!(response.tasklist, env.resource_tasklist);
        assert_eq!(response.resource_id, "res-1");
        assert_eq!(env.available_tokens(), 1, "session holds a token");
        assert!(
            service.recorded().is_none(),
            "long-running creation activity must not respond before completion"
        );

        // Completion: the completion activity notifies the in-worker channel; the
        // creation activity then responds completed and releases the token.
        handler
            .handle(session_completion_task(b"tok-sess-complete", "sess-1"))
            .await
            .expect("completion activity succeeds");

        tokio::time::timeout(Duration::from_secs(5), creation)
            .await
            .expect("creation activity completes after session completion")
            .expect("join")
            .expect("creation activity reports success");

        assert_eq!(env.available_tokens(), 2, "token released on completion");
        let kinds = service.recorded_all();
        assert!(
            kinds
                .iter()
                .all(|r| matches!(r, RecordedResponse::Completed { .. })),
            "both internal activities complete, got {kinds:?}"
        );
    }

    /// Server-side cancellation delivered through the heartbeat response ends the
    /// creation activity as canceled and reclaims the token (the activity slot is
    /// what the server frees when a session worker dies).
    #[tokio::test]
    async fn session_creation_cancelled_via_heartbeat_releases_token() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        service.heartbeat_cancel.store(true, Ordering::Relaxed);
        let env = crate::session::SessionEnvironment::new("res-1", 1);
        let handler = session_handler(service.clone(), env.clone());

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            handler.handle(session_creation_task(b"tok-sess-cancel", "sess-2")),
        )
        .await
        .expect("cancellation observed on the first heartbeat");

        assert!(matches!(result, Err(CadenceError::Canceled(_))));
        assert!(service.heartbeats() >= 1, "the activity heartbeated");
        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Canceled { details: None })
        );
        assert_eq!(env.available_tokens(), 1, "token reclaimed on cancellation");
    }

    /// A non-retryable heartbeat failure (the server already timed the task out —
    /// the worker-death detection surfacing on a still-alive worker) ends the
    /// creation activity and reclaims the token without a terminal response.
    #[tokio::test]
    async fn session_creation_heartbeat_loss_releases_token() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        service.heartbeat_not_found.store(true, Ordering::Relaxed);
        let env = crate::session::SessionEnvironment::new("res-1", 1);
        let handler = session_handler(service.clone(), env.clone());

        let result = tokio::time::timeout(
            Duration::from_secs(5),
            handler.handle(session_creation_task(b"tok-sess-lost", "sess-3")),
        )
        .await
        .expect("heartbeat loss observed on the first heartbeat");

        assert!(result.is_err(), "the lost task surfaces as an error");
        assert_eq!(
            service.recorded(),
            None,
            "no terminal response is sent for a task the server already closed"
        );
        assert_eq!(
            env.available_tokens(),
            1,
            "token reclaimed on heartbeat loss"
        );
    }

    /// A full token bucket fails the creation activity immediately with the Go
    /// error text.
    #[tokio::test]
    async fn session_creation_fails_when_bucket_is_full() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        let env = crate::session::SessionEnvironment::new("res-1", 0);
        let handler = session_handler(service.clone(), env.clone());

        let result = handler
            .handle(session_creation_task(b"tok-sess-full", "sess-4"))
            .await;

        assert!(matches!(
            result,
            Err(CadenceError::Other(ref m)) if m == "too many outstanding sessions"
        ));
        assert!(matches!(
            service.recorded(),
            Some(RecordedResponse::Failed { .. })
        ));
        assert!(service.recorded_signals().is_empty());
    }

    /// A failed creation-response signal rolls the token back (the session was
    /// never confirmed to the workflow) and fails the task so Cadence can retry.
    #[tokio::test]
    async fn session_creation_signal_failure_rolls_back_token() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        service.fail_signals.store(true, Ordering::Relaxed);
        let env = crate::session::SessionEnvironment::new("res-1", 1);
        let handler = session_handler(service.clone(), env.clone());

        let result = handler
            .handle(session_creation_task(b"tok-sess-sigfail", "sess-5"))
            .await;

        assert!(result.is_err());
        assert!(matches!(
            service.recorded(),
            Some(RecordedResponse::Failed { .. })
        ));
        assert_eq!(env.available_tokens(), 1, "token rolled back");
    }

    /// Transient heartbeat failures are retried with short backoff *within* the
    /// tick (Go's `backoff.Retry` inside `sessionCreationActivity`), bounded by
    /// the heartbeat interval — a single transient transport error is neither
    /// heartbeat loss nor the tick's only shot. Uses a paused clock: with a 9s
    /// heartbeat timeout the interval is 3s, so in-tick retries (1s, then capped
    /// 2s backoff) are observable in virtual time.
    ///
    /// Timeline: tick@3s → attempt 1 fails, retry@4s fails (budget for another
    /// retry exhausted: 1s elapsed + 2s backoff ≥ 3s interval → wait for the
    /// next tick); tick@6s → attempt 3 fails, retry@7s succeeds and observes the
    /// cancel request. Without in-tick retry the fourth attempt would land on
    /// the fourth tick at 12s.
    #[tokio::test(start_paused = true)]
    async fn session_creation_heartbeat_transient_error_retries_within_tick() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        service
            .heartbeat_transient_failures
            .store(3, Ordering::Relaxed);
        service.heartbeat_cancel.store(true, Ordering::Relaxed);
        let env = crate::session::SessionEnvironment::new("res-1", 1);
        let handler = session_handler(service.clone(), env.clone());

        let mut task = session_creation_task(b"tok-sess-retry", "sess-7");
        task.heartbeat_timeout_seconds = Some(9); // heartbeat interval: 3s

        let virtual_start = tokio::time::Instant::now();
        let result = handler.handle(task).await;
        let virtual_elapsed = virtual_start.elapsed();

        // The successful retry observed the cancel request: transient failures
        // never surfaced as heartbeat loss or failed the session.
        assert!(matches!(result, Err(CadenceError::Canceled(_))));
        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Canceled { details: None })
        );
        assert_eq!(
            service.heartbeats(),
            4,
            "two ticks, each with one in-tick retry"
        );
        assert!(
            virtual_elapsed < Duration::from_secs(9),
            "the retried attempts must run inside the ticks (got {virtual_elapsed:?}); \
             without in-tick retry the fourth attempt lands at 12s"
        );
        assert_eq!(env.available_tokens(), 1, "token reclaimed on cancellation");
    }

    /// The worker-stop signal winds the long-running creation activity down
    /// (canceled) and reclaims the token, so shutdown does not strand the slot.
    #[tokio::test]
    async fn session_creation_winds_down_on_worker_stop() {
        let service = Arc::new(Stubbed(RecordingService::default()));
        let env = crate::session::SessionEnvironment::new("res-1", 1);
        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let handler = Arc::new(
            handler_with(service.clone())
                .with_session_environment(env.clone())
                .with_worker_stop_channel(stop_rx),
        );

        let creation = {
            let handler = handler.clone();
            let task = session_creation_task(b"tok-sess-stop", "sess-6");
            tokio::spawn(async move { handler.handle(task).await })
        };

        let svc = service.clone();
        wait_until(move || !svc.recorded_signals().is_empty()).await;
        stop_tx.send(true).expect("send worker stop");

        let result = tokio::time::timeout(Duration::from_secs(5), creation)
            .await
            .expect("creation activity winds down on worker stop")
            .expect("join");
        assert!(matches!(result, Err(CadenceError::Canceled(_))));
        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Canceled { details: None })
        );
        assert_eq!(env.available_tokens(), 1, "token reclaimed on worker stop");
    }

    /// Regression: `record_heartbeat` is a sync trait method invoked from inside
    /// async activity code. With a tokio mutex it called `blocking_lock`, which
    /// panics inside the runtime ("Cannot block the current thread from within a
    /// runtime"); the std-mutex critical section must not.
    #[tokio::test]
    async fn test_record_heartbeat_does_not_panic_inside_async_runtime() {
        let heartbeat_details = Arc::new(Mutex::new(None));
        let runtime = ActivityRuntimeImpl {
            heartbeat_details: heartbeat_details.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
        };

        use crabdance_activity::ActivityRuntime as _;
        runtime.record_heartbeat(Some(b"progress".to_vec()));

        assert_eq!(
            heartbeat_details.lock().unwrap().as_deref(),
            Some(b"progress".as_slice()),
            "the recorded details are visible to the heartbeat loop"
        );
    }

    /// End-to-end (worker-level) coverage of server-requested cancellation of a
    /// plain, non-session activity: a long-running heartbeating activity polls
    /// `ctx.is_cancelled()` and must observe it flip false -> true once the mock
    /// service returns `cancel_requested: true` on a heartbeat, then report a
    /// canceled disposition (Go's `TestHeartBeat_*` family). This is the only
    /// path that turns a heartbeat response into the `is_cancelled` view.
    #[tokio::test]
    async fn plain_activity_observes_server_requested_cancellation() {
        use std::sync::atomic::AtomicBool;

        #[derive(Clone)]
        struct CancelObservingActivity {
            observed: Arc<AtomicBool>,
        }

        impl crate::registry::Activity for CancelObservingActivity {
            fn execute(
                &self,
                ctx: &crabdance_activity::ActivityContext,
                _input: Option<Vec<u8>>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<Vec<u8>, crate::registry::ActivityErrorDefault>,
                        > + Send,
                >,
            > {
                // The context is cheap to clone (Arc-backed) and the clone shares
                // the same server-cancel latch, so the activity can poll it across
                // await points (the trait's future is `'static`).
                let ctx = ctx.clone();
                let observed = self.observed.clone();
                Box::pin(async move {
                    for _ in 0..1000 {
                        if ctx.is_cancelled() {
                            observed.store(true, Ordering::SeqCst);
                            return Err(ActivityError::cancelled());
                        }
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                    Ok(Vec::new())
                })
            }
        }

        // The mock service requests cancellation on every heartbeat.
        let recording = RecordingService::default();
        recording.heartbeat_cancel.store(true, Ordering::Relaxed);
        let service = Arc::new(Stubbed(recording));

        let registry = crate::registry::WorkflowRegistry::new();
        let observed = Arc::new(AtomicBool::new(false));
        registry.register_activity(
            "TestActivity",
            Box::new(CancelObservingActivity {
                observed: observed.clone(),
            }),
        );
        let handler = ActivityTaskHandler::new(
            service.clone(),
            Arc::new(registry),
            "test-identity".to_string(),
            None,
        );

        // A heartbeat timeout makes the worker heartbeat the activity (first tick
        // is immediate), delivering the server's cancel request promptly.
        let mut task = task_with_token(b"tok-cancel-obs");
        task.heartbeat_timeout_seconds = Some(1);

        let result = handler.handle(task).await;

        assert!(
            observed.load(Ordering::SeqCst),
            "the activity must observe ctx.is_cancelled() flip to true"
        );
        assert!(
            matches!(result, Err(CadenceError::Canceled(_))),
            "a server-cancelled activity surfaces as a CanceledError"
        );
        assert_eq!(
            service.recorded(),
            Some(RecordedResponse::Canceled { details: None }),
            "the worker must report the cancellation to the server"
        );
        assert!(service.heartbeats() >= 1, "at least one heartbeat was sent");
    }
}
