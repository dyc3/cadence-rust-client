//! Activity task handler for processing activity tasks.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::FutureExt;
use tokio::sync::{broadcast, oneshot, Mutex};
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
        let mut d = self.heartbeat_details.blocking_lock();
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

    /// Serve the internal session-creation activity: acquire a concurrency token
    /// (idempotently, keyed by session id) and return the host-specific resource task
    /// list. Fails with "too many outstanding sessions" when the worker is full, and
    /// rolls the token back if the response could not be encoded/sent — so a Cadence
    /// retry neither double-acquires nor leaks the slot.
    async fn handle_session_creation(
        &self,
        task: &PollForActivityTaskResponse,
        env: &Arc<crate::session::SessionEnvironment>,
        activity_type: &str,
        started: Instant,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        let session_id =
            String::from_utf8(task.input.clone().unwrap_or_default()).unwrap_or_default();

        if !env.acquire(&session_id) {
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
        }

        let response = crabdance_workflow::session::SessionCreationResponse {
            tasklist: env.resource_tasklist.clone(),
            host_name: env.host.clone(),
            resource_id: env.resource_id.clone(),
        };

        let send = serde_json::to_vec(&response)
            .map_err(|e| CadenceError::Other(format!("encode session response: {e}")));
        let send = match send {
            Ok(result) => self
                .service
                .respond_activity_task_completed(RespondActivityTaskCompletedRequest {
                    task_token: task.task_token.clone(),
                    result: Some(result),
                    identity: self.identity.clone(),
                })
                .await
                .map_err(CadenceError::from),
            Err(e) => Err(e),
        };

        match send {
            Ok(response) => {
                self.record_terminal(activity_type, started, true);
                Ok(response)
            }
            Err(e) => {
                // The session was never confirmed to the workflow; roll the token back
                // so the retry can re-acquire cleanly.
                env.release(&session_id);
                self.record_terminal(activity_type, started, false);
                Err(e)
            }
        }
    }

    /// Serve the internal session-completion activity: release the session's token
    /// (idempotently, keyed by session id).
    async fn handle_session_completion(
        &self,
        task: &PollForActivityTaskResponse,
        env: &Arc<crate::session::SessionEnvironment>,
        activity_type: &str,
        started: Instant,
    ) -> Result<RespondActivityTaskCompletedResponse, CadenceError> {
        let session_id =
            String::from_utf8(task.input.clone().unwrap_or_default()).unwrap_or_default();
        env.release(&session_id);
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
                    None => cancel_details.lock().await.clone(),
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

    /// A [`WorkflowService`] test double that records the activity terminal response.
    /// Only the activity-response RPCs are meaningful; every other method is
    /// `unimplemented!` because the activity handler never calls them here.
    #[derive(Default)]
    struct RecordingService {
        last: std::sync::Mutex<Option<RecordedResponse>>,
    }

    impl RecordingService {
        fn recorded(&self) -> Option<RecordedResponse> {
            self.last.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl WorkflowService for RecordingService {
        type Error = TransportError;

        async fn respond_activity_task_completed(
            &self,
            request: RespondActivityTaskCompletedRequest,
        ) -> Result<RespondActivityTaskCompletedResponse, Self::Error> {
            *self.last.lock().unwrap() = Some(RecordedResponse::Completed {
                result: request.result,
            });
            Ok(RespondActivityTaskCompletedResponse {})
        }

        async fn respond_activity_task_failed(
            &self,
            request: RespondActivityTaskFailedRequest,
        ) -> Result<RespondActivityTaskFailedResponse, Self::Error> {
            *self.last.lock().unwrap() = Some(RecordedResponse::Failed {
                details: request.details,
            });
            Ok(RespondActivityTaskFailedResponse {})
        }

        async fn respond_activity_task_canceled(
            &self,
            request: RespondActivityTaskCanceledRequest,
        ) -> Result<RespondActivityTaskCanceledResponse, Self::Error> {
            *self.last.lock().unwrap() = Some(RecordedResponse::Canceled {
                details: request.details,
            });
            Ok(RespondActivityTaskCanceledResponse {})
        }

        // Everything below is unused by the activity handler; `unimplemented!` keeps the
        // mock focused on the activity terminal responses under test.
        async fn start_workflow_execution(
            &self,
            _r: StartWorkflowExecutionRequest,
        ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn signal_workflow_execution(
            &self,
            _r: SignalWorkflowExecutionRequest,
        ) -> Result<SignalWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn signal_with_start_workflow_execution(
            &self,
            _r: SignalWithStartWorkflowExecutionRequest,
        ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn request_cancel_workflow_execution(
            &self,
            _r: RequestCancelWorkflowExecutionRequest,
        ) -> Result<RequestCancelWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn terminate_workflow_execution(
            &self,
            _r: TerminateWorkflowExecutionRequest,
        ) -> Result<TerminateWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn query_workflow(
            &self,
            _r: QueryWorkflowRequest,
        ) -> Result<QueryWorkflowResponse, Self::Error> {
            unimplemented!()
        }
        async fn poll_for_decision_task(
            &self,
            _r: PollForDecisionTaskRequest,
        ) -> Result<PollForDecisionTaskResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_decision_task_completed(
            &self,
            _r: RespondDecisionTaskCompletedRequest,
        ) -> Result<RespondDecisionTaskCompletedResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_decision_task_failed(
            &self,
            _r: RespondDecisionTaskFailedRequest,
        ) -> Result<RespondDecisionTaskFailedResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_query_task_completed(
            &self,
            _r: RespondQueryTaskCompletedRequest,
        ) -> Result<RespondQueryTaskCompletedResponse, Self::Error> {
            unimplemented!()
        }
        async fn poll_for_activity_task(
            &self,
            _r: PollForActivityTaskRequest,
        ) -> Result<PollForActivityTaskResponse, Self::Error> {
            unimplemented!()
        }
        async fn record_activity_task_heartbeat(
            &self,
            _r: RecordActivityTaskHeartbeatRequest,
        ) -> Result<RecordActivityTaskHeartbeatResponse, Self::Error> {
            unimplemented!()
        }
        async fn get_workflow_execution_history(
            &self,
            _r: GetWorkflowExecutionHistoryRequest,
        ) -> Result<GetWorkflowExecutionHistoryResponse, Self::Error> {
            unimplemented!()
        }
        async fn describe_workflow_execution(
            &self,
            _r: DescribeWorkflowExecutionRequest,
        ) -> Result<DescribeWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn list_open_workflow_executions(
            &self,
            _r: ListOpenWorkflowExecutionsRequest,
        ) -> Result<ListOpenWorkflowExecutionsResponse, Self::Error> {
            unimplemented!()
        }
        async fn list_closed_workflow_executions(
            &self,
            _r: ListClosedWorkflowExecutionsRequest,
        ) -> Result<ListClosedWorkflowExecutionsResponse, Self::Error> {
            unimplemented!()
        }
        async fn register_domain(&self, _r: RegisterDomainRequest) -> Result<(), Self::Error> {
            unimplemented!()
        }
        async fn describe_domain(
            &self,
            _r: DescribeDomainRequest,
        ) -> Result<DescribeDomainResponse, Self::Error> {
            unimplemented!()
        }
        async fn update_domain(
            &self,
            _r: UpdateDomainRequest,
        ) -> Result<UpdateDomainResponse, Self::Error> {
            unimplemented!()
        }
        async fn failover_domain(
            &self,
            _r: FailoverDomainRequest,
        ) -> Result<FailoverDomainResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_activity_task_completed_by_id(
            &self,
            _r: RespondActivityTaskCompletedByIdRequest,
        ) -> Result<RespondActivityTaskCompletedByIdResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_activity_task_failed_by_id(
            &self,
            _r: RespondActivityTaskFailedByIdRequest,
        ) -> Result<RespondActivityTaskFailedByIdResponse, Self::Error> {
            unimplemented!()
        }
        async fn respond_activity_task_canceled_by_id(
            &self,
            _r: RespondActivityTaskCanceledByIdRequest,
        ) -> Result<RespondActivityTaskCanceledByIdResponse, Self::Error> {
            unimplemented!()
        }
        async fn record_activity_task_heartbeat_by_id(
            &self,
            _r: RecordActivityTaskHeartbeatByIdRequest,
        ) -> Result<RecordActivityTaskHeartbeatByIdResponse, Self::Error> {
            unimplemented!()
        }
        async fn scan_workflow_executions(
            &self,
            _r: ScanWorkflowExecutionsRequest,
        ) -> Result<ScanWorkflowExecutionsResponse, Self::Error> {
            unimplemented!()
        }
        async fn count_workflow_executions(
            &self,
            _r: CountWorkflowExecutionsRequest,
        ) -> Result<CountWorkflowExecutionsResponse, Self::Error> {
            unimplemented!()
        }
        async fn get_search_attributes(
            &self,
            _r: GetSearchAttributesRequest,
        ) -> Result<GetSearchAttributesResponse, Self::Error> {
            unimplemented!()
        }
        async fn reset_workflow_execution(
            &self,
            _r: ResetWorkflowExecutionRequest,
        ) -> Result<ResetWorkflowExecutionResponse, Self::Error> {
            unimplemented!()
        }
        async fn describe_task_list(
            &self,
            _r: DescribeTaskListRequest,
        ) -> Result<DescribeTaskListResponse, Self::Error> {
            unimplemented!()
        }
        async fn refresh_workflow_tasks(
            &self,
            _r: RefreshWorkflowTasksRequest,
        ) -> Result<RefreshWorkflowTasksResponse, Self::Error> {
            unimplemented!()
        }
    }

    fn handler_with(service: Arc<RecordingService>) -> ActivityTaskHandler {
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
        let service = Arc::new(RecordingService::default());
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

        let service = Arc::new(RecordingService::default());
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

        let service = Arc::new(RecordingService::default());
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
        let service = Arc::new(RecordingService::default());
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
        let service = Arc::new(RecordingService::default());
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
}
