//! Sessions: bind a sequence of activities to a single worker.
//!
//! A session pins all of its activities to one worker host so they can share
//! host-local resources (a GPU, a scratch directory, an open connection). This is
//! the Rust analogue of the Go client's session API.
//!
//! Mechanism (matching the Go client):
//!
//! 1. [`create_session`](crate::context::WorkflowContext::create_session) schedules
//!    an internal **creation activity** on a creation task list
//!    (`{base}__internal_session_creation`). A session worker picks it up, acquires
//!    a concurrency token, and **signals** the workflow (on a channel named by the
//!    session id) with the host-specific *resource task list*
//!    (`{resourceID}@{host}`). The creation activity then stays running,
//!    heartbeating for the session's lifetime; it only completes once the session
//!    is completed (Go's long-running `sessionCreationActivity`).
//! 2. Activities run with [`execute_activity_in_session`](crate::context::WorkflowContext::execute_activity_in_session)
//!    are scheduled on that resource task list, so only the session's worker picks
//!    them up — they all run on the same host.
//! 3. [`complete_session`](crate::context::WorkflowContext::complete_session) runs an
//!    internal **completion activity** on the resource task list; on the worker it
//!    notifies the running creation activity to finish, which releases the token.
//!
//! **Worker-death detection:** because the creation activity heartbeats, a session
//! worker dying mid-session makes the server fail the creation activity with a
//! heartbeat timeout. The workflow observes that failure through the still-pending
//! creation-activity future and marks the session **failed** (Go's creation-future
//! watcher); [`execute_activity_in_session`](crate::context::WorkflowContext::execute_activity_in_session)
//! on a failed session then returns [`SessionFailedError`] without scheduling
//! anything (Go's `ErrSessionFailed`). The dead worker's concurrency token is
//! released in-worker by an RAII guard when the creation activity ends for any
//! reason, and server-side by the activity slot freeing.
//!
//! Concurrency is bounded by the session worker's token bucket
//! (`max_concurrent_session_execution_size`): `create_session` fails with
//! "too many outstanding sessions" once the worker is full.
//!
//! The in-memory test environment resolves the creation activity immediately with
//! the [`SessionCreationResponse`] as its *result* (like Go's
//! `sessionCreationActivityForTest`, which is short-running so it does not block
//! auto-fired timers); session establishment accepts either the signal or the
//! result form.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crabdance_core::RetryPolicy;

use crate::future::{DefaultWorkflowError, WorkflowError};

/// Name of the internal activity that establishes a session on a worker.
pub const SESSION_CREATION_ACTIVITY: &str = "internalSessionCreationActivity";
/// Name of the internal activity that tears a session down.
pub const SESSION_COMPLETION_ACTIVITY: &str = "internalSessionCompletionActivity";

/// The task list suffix a session's creation activity is scheduled on.
pub const SESSION_CREATION_TASKLIST_SUFFIX: &str = "__internal_session_creation";

/// The creation task list derived from a base task list.
pub fn session_creation_tasklist(base: &str) -> String {
    format!("{base}{SESSION_CREATION_TASKLIST_SUFFIX}")
}

/// The host-specific resource task list a session's activities are pinned to.
pub fn resource_specific_tasklist(resource_id: &str, host: &str) -> String {
    format!("{resource_id}@{host}")
}

/// The retry policy applied to the session-creation activity, mirroring Go's
/// `createSession` retry policy: a full session worker fails the creation
/// activity with "too many outstanding sessions", and the server retries it
/// with gentle backoff until a token frees up or `creation_timeout` expires.
/// Genuine failures — panics, generic failures, start-to-close and heartbeat
/// timeouts (worker death) — are non-retryable so they surface immediately.
pub fn session_creation_retry_policy(creation_timeout: Duration) -> RetryPolicy {
    RetryPolicy {
        initial_interval: Duration::from_secs(1),
        backoff_coefficient: 1.1,
        maximum_interval: Duration::from_secs(10),
        maximum_attempts: 0, // bounded by the expiration interval, not a count
        non_retryable_error_types: vec![
            "cadenceInternal:Panic".to_string(),
            "cadenceInternal:Generic".to_string(),
            "cadenceInternal:Timeout START_TO_CLOSE".to_string(),
            "cadenceInternal:Timeout HEARTBEAT".to_string(),
        ],
        expiration_interval: creation_timeout,
    }
}

/// The error returned when executing an activity in a session that has failed
/// (its worker died and the creation activity heartbeat-timed out) — Go's
/// `ErrSessionFailed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("session has failed")]
pub struct SessionFailedError;

/// Build the [`DefaultWorkflowError`] carrying a [`SessionFailedError`], as
/// returned by
/// [`execute_activity_in_session`](crate::context::WorkflowContext::execute_activity_in_session)
/// on a failed session.
pub fn session_failed_error() -> DefaultWorkflowError {
    WorkflowError::Generic(Arc::new(SessionFailedError))
}

/// Whether `err` is the session-failed error (Go's `err == ErrSessionFailed`).
pub fn is_session_failed_error(err: &DefaultWorkflowError) -> bool {
    matches!(
        err,
        WorkflowError::Generic(e) if e.downcast_ref::<SessionFailedError>().is_some()
    )
}

/// Options for creating a session (Go's `SessionOptions`).
#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// Maximum time the whole session may run.
    pub execution_timeout: Duration,
    /// Maximum time session creation may take before failing.
    pub creation_timeout: Duration,
    /// Heartbeat timeout for the creation activity (default 20s). If the session
    /// worker misses heartbeats for this long (e.g. it died), the server fails the
    /// creation activity and the session is marked failed.
    pub heartbeat_timeout: Duration,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            execution_timeout: Duration::from_secs(60),
            creation_timeout: Duration::from_secs(60),
            heartbeat_timeout: Duration::from_secs(20),
        }
    }
}

/// Lifecycle state of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Open,
    Failed,
    Closed,
}

/// The still-pending creation-activity future retained after session
/// establishment, watched for a later failure (worker death → heartbeat
/// timeout).
pub(crate) type CreationFuture =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>>;

/// How an established session watches its long-running creation activity for a
/// later failure (worker death → heartbeat timeout).
pub(crate) enum CreationWatch {
    /// A retained still-pending creation-activity future, polled with a no-op
    /// waker (test environments, where resolution is injected directly via
    /// [`SessionInfo::attach_creation_future`]).
    Future(CreationFuture),
    /// Out-of-band observation through the worker's command sink
    /// ([`crate::context::CommandSink::watch_activity`]), which gates outcome
    /// visibility by the workflow's deterministic clock so a re-execution
    /// observes the failure at the same virtual time as the original run.
    /// (Polling the raw activity future instead would consume the recorded
    /// result at whatever point the probe happens to run first — earlier on
    /// re-execution than in the original — and diverge.)
    Sink {
        sink: Arc<dyn crate::context::CommandSink>,
        activity_id: String,
    },
}

/// State shared between every clone of a [`SessionInfo`]: the lifecycle state and
/// the creation-activity watch whose resolution drives Open → Failed.
struct SessionShared {
    state: Mutex<SessionState>,
    /// `Some` while the (long-running) creation activity is still in flight;
    /// `None` once it resolved, was cleared by `complete_session`, or when the
    /// session was established from a short-running creation activity's result
    /// (the in-memory test environment).
    creation: Mutex<Option<CreationWatch>>,
    /// The session's internal cancellation scope (ADR 0004): the creation
    /// activity and every in-session activity root here, so session failure and
    /// `complete_session` cancel whatever is still in flight (Go cancels them
    /// through `sessionCtx`'s cancellation tree). `None` only for sessions
    /// built directly in tests without establishment.
    scope: Mutex<Option<Arc<crate::cancel_scope::ScopeNode>>>,
}

impl fmt::Debug for SessionShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionShared")
            .field("state", &*self.state.lock().unwrap())
            .field("creation_pending", &self.creation.lock().unwrap().is_some())
            .finish()
    }
}

/// Information about a created session.
///
/// Clones share lifecycle state: once the session fails (its worker died) or is
/// completed, every clone observes the transition through [`state`](Self::state).
#[derive(Debug, Clone)]
pub struct SessionInfo {
    /// Unique session id (a `SideEffect`-stable uuid).
    pub session_id: String,
    /// The worker host running the session.
    pub host_name: String,
    /// The resource the session is bound to.
    pub resource_id: String,
    /// The host-specific task list the session's activities are pinned to.
    pub tasklist: String,
    shared: Arc<SessionShared>,
}

impl SessionInfo {
    /// A newly-established (open) session.
    pub(crate) fn open(
        session_id: String,
        host_name: String,
        resource_id: String,
        tasklist: String,
    ) -> Self {
        Self {
            session_id,
            host_name,
            resource_id,
            tasklist,
            shared: Arc::new(SessionShared {
                state: Mutex::new(SessionState::Open),
                creation: Mutex::new(None),
                scope: Mutex::new(None),
            }),
        }
    }

    /// Attach the session's internal cancellation scope node (set at
    /// establishment; see `WorkflowContext::create_session`).
    pub(crate) fn attach_scope_node(&self, node: Arc<crate::cancel_scope::ScopeNode>) {
        *self.shared.scope.lock().unwrap() = Some(node);
    }

    /// The session's internal cancellation scope node, if established with one.
    pub(crate) fn scope_node(&self) -> Option<Arc<crate::cancel_scope::ScopeNode>> {
        self.shared.scope.lock().unwrap().clone()
    }

    /// Cancel the session's internal scope: emits cancel decisions for the
    /// still-running creation activity and every in-flight in-session activity
    /// (Go cancels them through the session context's cancellation tree).
    /// Idempotent; a no-op for sessions without a scope.
    pub(crate) fn cancel_scope(&self) {
        if let Some(node) = self.scope_node() {
            node.cancel();
        }
    }

    /// Current lifecycle state.
    ///
    /// Observing the state also checks the still-pending creation activity: if it
    /// has failed with a non-cancellation error (e.g. a heartbeat timeout because
    /// the session worker died), the session transitions to
    /// [`SessionState::Failed`] — the Rust analogue of Go's coroutine watching the
    /// creation future.
    pub fn state(&self) -> SessionState {
        self.check_creation_activity();
        *self.shared.state.lock().unwrap()
    }

    /// Retain a still-pending creation-activity future so a later failure
    /// (worker death → heartbeat timeout) marks the session failed. Test seam:
    /// production establishment watches through the sink instead
    /// ([`attach_creation_watch`](Self::attach_creation_watch)).
    #[cfg_attr(not(test), expect(dead_code))]
    pub(crate) fn attach_creation_future(&self, future: CreationFuture) {
        *self.shared.creation.lock().unwrap() = Some(CreationWatch::Future(future));
    }

    /// Watch the still-running creation activity through the command sink's
    /// replay-gated [`watch_activity`](crate::context::CommandSink::watch_activity)
    /// seam (the worker path). Falls back to nothing on sinks that do not
    /// support out-of-band observation.
    pub(crate) fn attach_creation_watch(
        &self,
        sink: Arc<dyn crate::context::CommandSink>,
        activity_id: String,
    ) {
        *self.shared.creation.lock().unwrap() = Some(CreationWatch::Sink { sink, activity_id });
    }

    /// Mark the session closed and stop watching the creation activity (it
    /// completes on its own once the worker observes the completion activity).
    pub(crate) fn mark_closed(&self) {
        *self.shared.creation.lock().unwrap() = None;
        *self.shared.state.lock().unwrap() = SessionState::Closed;
    }

    /// Check the creation-activity watch (without blocking): a resolved failure
    /// that is not a cancellation means the session worker is gone (heartbeat
    /// timeout / execution timeout), so the session is marked failed. Mirrors
    /// Go's `createSession` watcher, which ignores `CanceledError` (the
    /// creation activity is cancelled as part of normal completion).
    fn check_creation_activity(&self) {
        let mut slot = self.shared.creation.lock().unwrap();
        let result = match slot.as_mut() {
            None => return,
            Some(CreationWatch::Future(future)) => {
                let waker = futures::task::noop_waker();
                let mut cx = std::task::Context::from_waker(&waker);
                match future.as_mut().poll(&mut cx) {
                    Poll::Pending => return,
                    Poll::Ready(result) => result,
                }
            }
            Some(CreationWatch::Sink { sink, activity_id }) => {
                match sink.watch_activity(activity_id) {
                    crate::context::ActivityWatchState::Unsupported
                    | crate::context::ActivityWatchState::Pending => return,
                    crate::context::ActivityWatchState::Ready(result) => result,
                }
            }
        };
        *slot = None;
        drop(slot);
        match result {
            // Completed normally: the session ended through
            // complete_session, which owns the Closed transition.
            Ok(_) => {}
            // Cancelled: normal teardown, not a failure.
            Err(err) if err.is_cancelled() => {}
            // Any other failure — heartbeat timeout on worker death,
            // execution timeout — fails the session.
            Err(_) => {
                let failed_now = {
                    let mut state = self.shared.state.lock().unwrap();
                    if *state == SessionState::Open {
                        *state = SessionState::Failed;
                        true
                    } else {
                        false
                    }
                };
                // Session failure cancels the in-flight in-session activities
                // (ADR 0004 / #150 item 2; Go: the creation-future watcher's
                // `sessionCancelFunc()`). The state is flipped first so
                // `execute_activity_in_session` surfaces `SessionFailedError`
                // rather than a bare cancelled error.
                if failed_now {
                    self.cancel_scope();
                }
            }
        }
    }

    /// A token that [`recreate_session`](crate::context::WorkflowContext::recreate_session)
    /// can use to re-establish a session on the same worker (carries the resource
    /// task list, as in Go's `GetRecreateToken`).
    pub fn recreate_token(&self) -> Vec<u8> {
        serde_json::to_vec(&RecreateToken {
            tasklist: self.tasklist.clone(),
        })
        .unwrap_or_default()
    }
}

/// The payload the creation activity signals back to the workflow.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionCreationResponse {
    pub tasklist: String,
    pub host_name: String,
    pub resource_id: String,
}

/// The wire form of one open session, as answered by the built-in
/// `__open_sessions` query. Field names match Go, which JSON-encodes
/// `SessionInfo`'s exported fields (`SessionID`, `HostName`), so a Go client
/// querying a Rust worker (or vice versa) decodes the same shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenSessionInfo {
    #[serde(rename = "SessionID")]
    pub session_id: String,
    #[serde(rename = "HostName")]
    pub host_name: String,
}

impl From<&SessionInfo> for OpenSessionInfo {
    fn from(info: &SessionInfo) -> Self {
        Self {
            session_id: info.session_id.clone(),
            host_name: info.host_name.clone(),
        }
    }
}

/// The serialized form of a recreate token.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RecreateToken {
    pub tasklist: String,
}

#[cfg(test)]
mod tests {
    use crate::future::{ActivityFailureInfo, ActivityFailureType};

    use super::*;

    fn open_session() -> SessionInfo {
        SessionInfo::open(
            "session-1".to_string(),
            "host-a".to_string(),
            "res-7".to_string(),
            "res-7@host-a".to_string(),
        )
    }

    fn heartbeat_timeout_failure() -> DefaultWorkflowError {
        WorkflowError::ActivityFailed(ActivityFailureInfo {
            failure_type: ActivityFailureType::Timeout(crate::future::TimeoutType::Heartbeat),
            message: "activity heartbeat timed out".to_string(),
            details: None,
            retryable: false,
        })
    }

    /// Worker death: the long-running creation activity fails with a heartbeat
    /// timeout, and the session transitions Open → Failed the next time its state
    /// is observed (Go: the creation-future watcher setting sessionStateFailed).
    #[test]
    fn test_creation_activity_heartbeat_timeout_marks_session_failed() {
        let session = open_session();
        assert_eq!(session.state(), SessionState::Open);

        session.attach_creation_future(Box::pin(async { Err(heartbeat_timeout_failure()) }));

        assert_eq!(session.state(), SessionState::Failed);
        // Clones share the state: a copy the workflow kept sees the failure too.
        assert_eq!(session.clone().state(), SessionState::Failed);
    }

    /// A cancelled creation activity is normal teardown, not a failure (Go
    /// ignores `CanceledError` in the watcher).
    #[test]
    fn test_cancelled_creation_activity_does_not_fail_session() {
        let session = open_session();
        session.attach_creation_future(Box::pin(async { Err(WorkflowError::cancelled()) }));
        assert_eq!(session.state(), SessionState::Open);
    }

    /// A creation activity that completes normally (the session was completed)
    /// leaves the state to `complete_session`'s Closed transition.
    #[test]
    fn test_completed_creation_activity_leaves_state_untouched() {
        let session = open_session();
        session.attach_creation_future(Box::pin(async { Ok(Vec::new()) }));
        assert_eq!(session.state(), SessionState::Open);

        session.mark_closed();
        assert_eq!(session.state(), SessionState::Closed);
    }

    /// A still-pending creation activity keeps the session open.
    #[test]
    fn test_pending_creation_activity_keeps_session_open() {
        let session = open_session();
        session.attach_creation_future(Box::pin(std::future::pending()));
        assert_eq!(session.state(), SessionState::Open);
        assert_eq!(session.state(), SessionState::Open, "repeat polls are safe");
    }

    /// The `__open_sessions` answer uses Go's exported field names, so Go and
    /// Rust clients decode each other's answers.
    #[test]
    fn test_open_session_info_serializes_go_field_names() {
        let info = OpenSessionInfo {
            session_id: "sess-1".to_string(),
            host_name: "host-a".to_string(),
        };
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            serde_json::json!({"SessionID": "sess-1", "HostName": "host-a"})
        );
    }

    #[test]
    fn test_session_failed_error_predicate() {
        let err = session_failed_error();
        assert!(is_session_failed_error(&err));
        assert_eq!(err.to_string(), "Generic error: session has failed");

        assert!(!is_session_failed_error(&WorkflowError::message(
            "session has failed" // same text, but not the typed error
        )));
        assert!(!is_session_failed_error(&WorkflowError::cancelled()));
    }

    // ------------------------------------------------------------------------------
    // Driver-level tests: session establishment via the worker's signal, and the
    // failed-session contract of execute_activity_in_session.
    // ------------------------------------------------------------------------------

    use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};

    use crate::commands::WorkflowCommand;
    use crate::context::WorkflowContext;
    use crate::driver::{
        CommandRecord, CommandResolver, DriverOutcome, Resolution, WorkflowDriver,
    };

    fn test_workflow_info() -> WorkflowInfo {
        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: "wf-1".to_string(),
                run_id: "run-1".to_string(),
            },
            workflow_type: WorkflowType {
                name: "SessionTestWorkflow".to_string(),
            },
            task_list: "session-tl".to_string(),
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

    /// Emulates the real (long-running) session worker: the creation activity
    /// never resolves as a result; instead the "worker" signals the workflow on
    /// the session-id channel with the creation response. Every other activity
    /// echoes its type.
    struct FakeSessionWorker {
        ctx: Arc<Mutex<Option<WorkflowContext>>>,
        response: SessionCreationResponse,
    }

    impl CommandResolver for FakeSessionWorker {
        fn resolve(&self, command: &WorkflowCommand) -> Resolution {
            match command {
                WorkflowCommand::ScheduleActivity(c)
                    if c.activity_type == SESSION_CREATION_ACTIVITY =>
                {
                    let session_id = String::from_utf8(c.args.clone().unwrap_or_default()).unwrap();
                    let payload = serde_json::to_vec(&self.response).unwrap();
                    self.ctx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .expect("context slot filled before run")
                        .add_signal(&session_id, payload);
                    // Long-running: the creation activity stays in flight for the
                    // session's lifetime.
                    Resolution::Blocked
                }
                WorkflowCommand::ScheduleActivity(c) => {
                    Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
                }
                _ => Resolution::Blocked,
            }
        }
    }

    /// End-to-end (in-memory) establishment against a long-running creation
    /// activity: the session is established from the worker's *signal* (not the
    /// activity result), in-session activities pin to the signalled resource task
    /// list, and complete_session closes the session without waiting for the
    /// still-pending creation activity.
    #[test]
    fn test_create_session_establishes_via_worker_signal() {
        let ctx_slot: Arc<Mutex<Option<WorkflowContext>>> = Arc::new(Mutex::new(None));
        let resolver = Arc::new(FakeSessionWorker {
            ctx: ctx_slot.clone(),
            response: SessionCreationResponse {
                tasklist: "res-9@host-b".to_string(),
                host_name: "host-b".to_string(),
                resource_id: "res-9".to_string(),
            },
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();
        *ctx_slot.lock().unwrap() = Some(ctx.clone());

        let outcome = driver.run(async move {
            let session = ctx.create_session("", SessionOptions::default()).await?;
            assert_eq!(session.tasklist, "res-9@host-b");
            assert_eq!(session.host_name, "host-b");
            assert_eq!(session.state(), SessionState::Open);

            let out = ctx
                .execute_activity_in_session(&session, "work", None, Default::default())
                .await?;

            ctx.complete_session(&session).await;
            assert_eq!(session.state(), SessionState::Closed);
            assert!(ctx.get_session_info().is_none());
            Ok(out)
        });

        match outcome {
            DriverOutcome::Completed(Ok(out)) => assert_eq!(out, b"work".to_vec()),
            other => panic!("expected completion, got {other:?}"),
        }
    }

    /// A creation activity that fails before establishment (e.g. schedule-to-start
    /// / heartbeat timeout because no session worker is alive) surfaces as a
    /// create_session error.
    #[test]
    fn test_create_session_fails_when_creation_activity_fails() {
        let resolver = Arc::new(|command: &WorkflowCommand| match command {
            WorkflowCommand::ScheduleActivity(c)
                if c.activity_type == SESSION_CREATION_ACTIVITY =>
            {
                Resolution::Done(Err(heartbeat_timeout_failure()))
            }
            _ => Resolution::Blocked,
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            match ctx.create_session("", SessionOptions::default()).await {
                Ok(_) => panic!("session creation must fail"),
                Err(e) => {
                    assert!(matches!(e, WorkflowError::ActivityFailed(_)));
                    Ok(Vec::new())
                }
            }
        });
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
    }

    /// The failed-session contract (issue #43 acceptance): after the creation
    /// activity fails with a heartbeat timeout (worker death), the session is
    /// Failed and execute_activity_in_session returns the session-failed error
    /// without scheduling anything or consuming a sequence number.
    #[test]
    fn test_execute_activity_in_failed_session_returns_session_failed() {
        let resolver = Arc::new(|command: &WorkflowCommand| match command {
            WorkflowCommand::ScheduleActivity(c) => {
                Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
            }
            _ => Resolution::Blocked,
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            // An established session whose worker has died: the retained creation
            // future resolves with a heartbeat-timeout failure.
            let session = SessionInfo::open(
                "sess-dead".to_string(),
                "host-a".to_string(),
                "res-7".to_string(),
                "res-7@host-a".to_string(),
            );
            session.attach_creation_future(Box::pin(async { Err(heartbeat_timeout_failure()) }));

            let err = ctx
                .execute_activity_in_session(&session, "pinned", None, Default::default())
                .await
                .expect_err("failed session must not schedule the activity");
            assert!(is_session_failed_error(&err), "got {err:?}");
            assert_eq!(session.state(), SessionState::Failed);

            // complete_session on a failed session is a no-op (Go semantics).
            ctx.complete_session(&session).await;
            assert_eq!(session.state(), SessionState::Failed);

            ctx.execute_activity("after", None, Default::default())
                .await?;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        // The failed in-session call consumed no sequence number and scheduled
        // nothing: the only command is the follow-up activity at id "0".
        assert_eq!(
            driver.recorded_commands(),
            vec![CommandRecord::ScheduleActivity {
                activity_id: "0".to_string(),
                activity_type: "after".to_string(),
            }]
        );
    }

    /// The creation activity is scheduled with Go's retry policy: resource
    /// exhaustion ("too many outstanding sessions") is retried with backoff
    /// bounded by the session's creation timeout, while panics, generic
    /// failures, and start-to-close/heartbeat timeouts are non-retryable.
    #[test]
    fn test_creation_activity_carries_retry_policy_bounded_by_creation_timeout() {
        let captured: Arc<Mutex<Option<crabdance_core::ActivityOptions>>> =
            Arc::new(Mutex::new(None));
        let captured_in = captured.clone();
        let resolver = Arc::new(move |command: &WorkflowCommand| match command {
            WorkflowCommand::ScheduleActivity(c)
                if c.activity_type == SESSION_CREATION_ACTIVITY =>
            {
                *captured_in.lock().unwrap() = Some(c.options.clone());
                Resolution::Done(Err(heartbeat_timeout_failure()))
            }
            _ => Resolution::Blocked,
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let _ = ctx
                .create_session(
                    "",
                    SessionOptions {
                        creation_timeout: Duration::from_secs(45),
                        ..Default::default()
                    },
                )
                .await;
            Ok(Vec::new())
        });
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));

        let options = captured
            .lock()
            .unwrap()
            .clone()
            .expect("creation activity scheduled");
        let policy = options
            .retry_policy
            .expect("creation activity carries a retry policy");
        assert_eq!(policy.initial_interval, Duration::from_secs(1));
        assert!((policy.backoff_coefficient - 1.1).abs() < f64::EPSILON);
        assert_eq!(policy.maximum_interval, Duration::from_secs(10));
        assert_eq!(policy.maximum_attempts, 0);
        assert_eq!(
            policy.expiration_interval,
            Duration::from_secs(45),
            "retry is bounded by the session's creation timeout"
        );
        // Genuine failures must not be retried — in particular the heartbeat
        // timeout that signals worker death.
        for reason in [
            "cadenceInternal:Panic",
            "cadenceInternal:Generic",
            "cadenceInternal:Timeout START_TO_CLOSE",
            "cadenceInternal:Timeout HEARTBEAT",
        ] {
            assert!(
                policy
                    .non_retryable_error_types
                    .contains(&reason.to_string()),
                "{reason} must be non-retryable"
            );
        }
    }

    /// The built-in `__open_sessions` query (Go's `QueryTypeOpenSessions` served
    /// from the environment's `AddSession`/`RemoveSession` registry): empty
    /// before creation, lists the session while open, empty again after
    /// completion.
    #[test]
    fn test_open_sessions_query_tracks_session_lifecycle() {
        use crabdance_core::QUERY_TYPE_OPEN_SESSIONS;

        let ctx_slot: Arc<Mutex<Option<WorkflowContext>>> = Arc::new(Mutex::new(None));
        let resolver = Arc::new(FakeSessionWorker {
            ctx: ctx_slot.clone(),
            response: SessionCreationResponse {
                tasklist: "res-9@host-b".to_string(),
                host_name: "host-b".to_string(),
                resource_id: "res-9".to_string(),
            },
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();
        *ctx_slot.lock().unwrap() = Some(ctx.clone());

        fn open_sessions(ctx: &WorkflowContext) -> Vec<OpenSessionInfo> {
            let bytes = ctx
                .query(crabdance_core::QUERY_TYPE_OPEN_SESSIONS, Vec::new())
                .expect("__open_sessions is a built-in query");
            serde_json::from_slice(&bytes).expect("decode open sessions")
        }

        // The built-in is always registered (and listed among known types).
        assert!(ctx
            .known_query_types()
            .contains(&QUERY_TYPE_OPEN_SESSIONS.to_string()));

        let outcome = driver.run(async move {
            assert!(open_sessions(&ctx).is_empty(), "no session yet");

            let session = ctx.create_session("", SessionOptions::default()).await?;
            assert_eq!(
                open_sessions(&ctx),
                vec![OpenSessionInfo {
                    session_id: session.session_id.clone(),
                    host_name: "host-b".to_string(),
                }],
                "the open session is listed"
            );

            ctx.complete_session(&session).await;
            assert!(
                open_sessions(&ctx).is_empty(),
                "completion removes the session (Go's RemoveSession)"
            );
            Ok(Vec::new())
        });
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
    }

    /// Emulates a session worker whose in-session activities never complete:
    /// the creation activity signals establishment then stays running, the
    /// completion activity succeeds, and everything else blocks in flight.
    struct BlockingSessionWorker {
        ctx: Arc<Mutex<Option<WorkflowContext>>>,
        response: SessionCreationResponse,
    }

    impl CommandResolver for BlockingSessionWorker {
        fn resolve(&self, command: &WorkflowCommand) -> Resolution {
            match command {
                WorkflowCommand::ScheduleActivity(c)
                    if c.activity_type == SESSION_CREATION_ACTIVITY =>
                {
                    let session_id = String::from_utf8(c.args.clone().unwrap_or_default()).unwrap();
                    let payload = serde_json::to_vec(&self.response).unwrap();
                    self.ctx
                        .lock()
                        .unwrap()
                        .as_ref()
                        .expect("context slot filled before run")
                        .add_signal(&session_id, payload);
                    Resolution::Blocked
                }
                WorkflowCommand::ScheduleActivity(c)
                    if c.activity_type == SESSION_COMPLETION_ACTIVITY =>
                {
                    Resolution::Done(Ok(Vec::new()))
                }
                _ => Resolution::Blocked,
            }
        }
    }

    fn establishment_response() -> SessionCreationResponse {
        SessionCreationResponse {
            tasklist: "res-9@host-b".to_string(),
            host_name: "host-b".to_string(),
            resource_id: "res-9".to_string(),
        }
    }

    /// ADR 0004 (closes the #150 item-2 deferral): `complete_session` cancels
    /// still-in-flight session activities — and the long-running creation
    /// activity — through the session's internal scope, *before* scheduling the
    /// completion activity, which roots outside the scope (Go: `CompleteSession`
    /// calls `sessionCancelFunc()` then runs the completion activity on the
    /// uncancelled `completionCtx`).
    #[test]
    fn test_complete_session_cancels_in_flight_session_activities() {
        let ctx_slot: Arc<Mutex<Option<WorkflowContext>>> = Arc::new(Mutex::new(None));
        let resolver = Arc::new(BlockingSessionWorker {
            ctx: ctx_slot.clone(),
            response: establishment_response(),
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();
        *ctx_slot.lock().unwrap() = Some(ctx.clone());

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let session = ctx.create_session("", SessionOptions::default()).await?;

            // A session activity that never completes on its own.
            let pinned =
                ctx.execute_activity_in_session(&session, "pinned", None, Default::default());
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                *obs.lock().unwrap() = Some(matches!(pinned.await, Err(ref e) if e.is_cancelled()));
            });
            // Let the spawned task poll (and schedule) the activity first.
            ctx.sleep(Duration::from_secs(1)).await;

            ctx.complete_session(&session).await;
            let _ = join.join().await;
            assert_eq!(session.state(), SessionState::Closed);
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the in-flight session activity must resolve as cancelled"
        );

        // The session-scope cancels (creation activity + pinned activity) are
        // emitted before the completion activity is scheduled.
        let commands = driver.recorded_commands();
        let cancel_count = commands
            .iter()
            .filter(|c| matches!(c, CommandRecord::RequestCancelActivity { .. }))
            .count();
        assert_eq!(
            cancel_count, 2,
            "both the creation activity and the in-flight session activity are cancelled: {commands:?}"
        );
        let first_cancel = commands
            .iter()
            .position(|c| matches!(c, CommandRecord::RequestCancelActivity { .. }))
            .unwrap();
        let completion_schedule = commands
            .iter()
            .position(|c| {
                matches!(c, CommandRecord::ScheduleActivity { activity_type, .. }
                    if activity_type == SESSION_COMPLETION_ACTIVITY)
            })
            .expect("completion activity scheduled");
        assert!(
            first_cancel < completion_schedule,
            "scope cancellation precedes the completion activity (Go's decision order): {commands:?}"
        );
    }

    /// ADR 0004 (closes the #150 item-2 deferral): a session failure (worker
    /// death observed through the creation watch) cancels still-in-flight
    /// session activities through the session's internal scope, and the
    /// `SessionFailedError` fast-path still precedes the scope's fail-fast.
    #[test]
    fn test_session_failure_cancels_in_flight_session_activities() {
        let ctx_slot: Arc<Mutex<Option<WorkflowContext>>> = Arc::new(Mutex::new(None));
        let resolver = Arc::new(BlockingSessionWorker {
            ctx: ctx_slot.clone(),
            response: establishment_response(),
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();
        *ctx_slot.lock().unwrap() = Some(ctx.clone());

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let session = ctx.create_session("", SessionOptions::default()).await?;

            let pinned =
                ctx.execute_activity_in_session(&session, "pinned", None, Default::default());
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                *obs.lock().unwrap() = Some(matches!(pinned.await, Err(ref e) if e.is_cancelled()));
            });
            ctx.sleep(Duration::from_secs(1)).await;

            // Worker death: the creation watch resolves with a heartbeat-timeout
            // failure; observing the state flips Open → Failed and cancels the
            // session scope.
            session.attach_creation_future(Box::pin(async { Err(heartbeat_timeout_failure()) }));
            assert_eq!(session.state(), SessionState::Failed);

            let _ = join.join().await;

            // SessionFailedError precedes the scope's cancelled fail-fast.
            let err = ctx
                .execute_activity_in_session(&session, "late", None, Default::default())
                .await
                .expect_err("failed session must not schedule");
            assert!(is_session_failed_error(&err), "got {err:?}");
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the in-flight session activity must resolve as cancelled"
        );
        assert!(
            driver
                .recorded_commands()
                .iter()
                .any(|c| matches!(c, CommandRecord::RequestCancelActivity { .. })),
            "session failure emits cancel requests for in-flight session activities"
        );
    }

    /// A session whose worker died (creation future fails with a heartbeat
    /// timeout) is pruned from the `__open_sessions` answer — the query
    /// observes the Open → Failed transition, matching Go's `RemoveSession`
    /// in the creation-future watcher.
    #[test]
    fn test_open_sessions_query_prunes_failed_session() {
        let ctx_slot: Arc<Mutex<Option<WorkflowContext>>> = Arc::new(Mutex::new(None));
        let resolver = Arc::new(FakeSessionWorker {
            ctx: ctx_slot.clone(),
            response: SessionCreationResponse {
                tasklist: "res-9@host-b".to_string(),
                host_name: "host-b".to_string(),
                resource_id: "res-9".to_string(),
            },
        });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();
        *ctx_slot.lock().unwrap() = Some(ctx.clone());

        let outcome = driver.run(async move {
            let session = ctx.create_session("", SessionOptions::default()).await?;

            // Worker death: the retained creation future resolves with a
            // heartbeat-timeout failure.
            session.attach_creation_future(Box::pin(async { Err(heartbeat_timeout_failure()) }));

            let bytes = ctx
                .query(crabdance_core::QUERY_TYPE_OPEN_SESSIONS, Vec::new())
                .expect("query answers");
            let open: Vec<OpenSessionInfo> = serde_json::from_slice(&bytes).unwrap();
            assert!(open.is_empty(), "failed session must be pruned");
            assert_eq!(session.state(), SessionState::Failed);
            Ok(Vec::new())
        });
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
    }
}
