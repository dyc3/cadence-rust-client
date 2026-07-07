//! Error types for the Cadence client.
//!
//! This module defines all error types that can occur when working with
//! Cadence workflows and activities.

use std::fmt;
use std::time::Duration;
use thiserror::Error;
use tonic::Code;

use crate::ReplayContext;

/// Transport-layer errors for gRPC communication with Cadence server.
///
/// These errors represent network-level failures, connection issues,
/// and gRPC protocol errors. They preserve the original gRPC status
/// codes to enable precise error matching and retry logic.
#[derive(Debug, Error)]
pub enum TransportError {
    /// Failed to establish connection to Cadence server
    #[error("Connection failed to {endpoint}: {source}")]
    ConnectionFailed {
        endpoint: String,
        #[source]
        source: tonic::transport::Error,
    },

    /// Invalid endpoint URL provided
    #[error("Invalid endpoint: {0}")]
    InvalidEndpoint(String),

    /// gRPC status error from server
    ///
    /// Preserves the gRPC status code, message, and binary details
    /// for precise error handling and retry logic.
    #[error("gRPC error [{code}]: {message}")]
    GrpcStatus {
        code: Code,
        message: String,
        details: Vec<u8>,
    },

    /// Request timed out
    #[error("Request timeout after {0:?}")]
    Timeout(Duration),

    /// TLS/SSL configuration error
    #[error("TLS error: {0}")]
    TlsError(String),

    /// A typed server error decoded from the gRPC status details.
    ///
    /// Produced by the transport layer when it decodes the
    /// `grpc-status-details-bin` payload into one of the well-known Cadence
    /// server error types (e.g. entity-not-exists, already-started,
    /// service-busy). Preserving the typed error here lets callers match on the
    /// specific failure instead of parsing an opaque string.
    #[error(transparent)]
    Server(#[from] ServerError),
}

impl From<tonic::Status> for TransportError {
    fn from(status: tonic::Status) -> Self {
        TransportError::GrpcStatus {
            code: status.code(),
            message: status.message().to_string(),
            details: status.details().to_vec(),
        }
    }
}

impl From<tonic::transport::Error> for TransportError {
    fn from(error: tonic::transport::Error) -> Self {
        TransportError::ConnectionFailed {
            endpoint: "unknown".to_string(),
            source: error,
        }
    }
}

impl TransportError {
    /// Create a connection failed error with a specific endpoint
    pub fn connection_failed(endpoint: impl Into<String>, source: tonic::transport::Error) -> Self {
        TransportError::ConnectionFailed {
            endpoint: endpoint.into(),
            source,
        }
    }

    /// Check if this error is a transient (retryable) service failure.
    ///
    /// Mirrors the Go client's `isServiceTransientError`
    /// (`internal/internal_retry.go`): service-busy and internal-service
    /// errors, along with transport-level failures, are retryable; the
    /// well-known client-caused server errors (entity-not-exists,
    /// already-started/already-completed, bad-request, ...) are not.
    pub fn is_retryable(&self) -> bool {
        match self {
            // Typed server errors: only service-busy and internal-service are
            // transient. Every other decoded server error is caller-caused and
            // must fail immediately.
            TransportError::Server(server) => matches!(
                server,
                ServerError::ServiceBusy { .. } | ServerError::InternalService { .. }
            ),
            // Undecoded gRPC statuses: classify by code. The client-error codes
            // are non-retryable; transient/transport codes are retryable.
            TransportError::GrpcStatus { code, .. } => matches!(
                code,
                Code::Unavailable
                    | Code::ResourceExhausted
                    | Code::Aborted
                    | Code::DeadlineExceeded
                    | Code::Internal
                    | Code::Unknown
            ),
            TransportError::Timeout(_) => true,
            TransportError::ConnectionFailed { .. } => true,
            _ => false,
        }
    }

    /// Whether this error is a service-busy signal. Service-busy retries add a
    /// minimum delay before the next attempt (Go's `ErrRetryableAfter`).
    pub fn is_service_busy(&self) -> bool {
        match self {
            TransportError::Server(ServerError::ServiceBusy { .. }) => true,
            TransportError::GrpcStatus { code, .. } => *code == Code::ResourceExhausted,
            _ => false,
        }
    }

    /// Get the gRPC status code if this is a gRPC error
    pub fn grpc_code(&self) -> Option<Code> {
        match self {
            TransportError::GrpcStatus { code, .. } => Some(*code),
            _ => None,
        }
    }
}

/// Custom error type for workflow-defined errors
#[derive(Debug, Clone, Error)]
#[error("CustomError: reason={reason}, details={details:?}")]
pub struct CustomError {
    pub reason: String,
    pub details: Vec<u8>,
}

impl CustomError {
    pub fn new(reason: impl Into<String>, details: Vec<u8>) -> Self {
        Self {
            reason: reason.into(),
            details,
        }
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn details(&self) -> &[u8] {
        &self.details
    }
}

/// Error type for canceled operations
#[derive(Debug, Clone, Error)]
#[error("CanceledError: details={details:?}")]
pub struct CanceledError {
    pub details: Vec<u8>,
}

impl CanceledError {
    pub fn new(details: Vec<u8>) -> Self {
        Self { details }
    }

    pub fn details(&self) -> &[u8] {
        &self.details
    }
}

/// Error type for timeouts
#[derive(Debug, Clone, Error)]
#[error("TimeoutError: timeout_type={timeout_type:?}, details={details:?}")]
pub struct TimeoutError {
    pub timeout_type: TimeoutType,
    pub details: Vec<u8>,
    pub last_heartbeat_details: Vec<u8>,
}

impl TimeoutError {
    pub fn new(
        timeout_type: TimeoutType,
        details: Vec<u8>,
        last_heartbeat_details: Vec<u8>,
    ) -> Self {
        Self {
            timeout_type,
            details,
            last_heartbeat_details,
        }
    }

    pub fn timeout_type(&self) -> TimeoutType {
        self.timeout_type
    }

    pub fn details(&self) -> &[u8] {
        &self.details
    }

    pub fn last_heartbeat_details(&self) -> &[u8] {
        &self.last_heartbeat_details
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutType {
    StartToClose,
    ScheduleToStart,
    ScheduleToClose,
    Heartbeat,
}

impl fmt::Display for TimeoutType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TimeoutType::StartToClose => write!(f, "START_TO_CLOSE"),
            TimeoutType::ScheduleToStart => write!(f, "SCHEDULE_TO_START"),
            TimeoutType::ScheduleToClose => write!(f, "SCHEDULE_TO_CLOSE"),
            TimeoutType::Heartbeat => write!(f, "HEARTBEAT"),
        }
    }
}

impl TimeoutType {
    /// Parse the wire text form emitted by [`fmt::Display`] (and by Go's
    /// `TimeoutType.MarshalText`) back into a [`TimeoutType`].
    ///
    /// Mirrors Go's `TimeoutType.UnmarshalText`: the four canonical strings map
    /// to their variants; anything else (including the numeric forms a prior
    /// client version may emit) yields `None`, so the caller can fall back.
    pub fn from_wire_str(s: &str) -> Option<Self> {
        match s {
            "START_TO_CLOSE" => Some(TimeoutType::StartToClose),
            "SCHEDULE_TO_START" => Some(TimeoutType::ScheduleToStart),
            "SCHEDULE_TO_CLOSE" => Some(TimeoutType::ScheduleToClose),
            "HEARTBEAT" => Some(TimeoutType::Heartbeat),
            _ => None,
        }
    }
}

/// Error type for terminated workflows
#[derive(Debug, Clone, Error)]
#[error("TerminatedError: details={details:?}")]
pub struct TerminatedError {
    pub details: Vec<u8>,
}

impl TerminatedError {
    pub fn new(details: Vec<u8>) -> Self {
        Self { details }
    }

    pub fn details(&self) -> &[u8] {
        &self.details
    }
}

/// Generic workflow error
///
/// `Display` yields the bare error message, with no type prefix — matching Go's
/// `GenericError.Error()`, which returns the raw error string (`internal/error.go`).
/// This is load-bearing: this error is the box a plain failure message is wrapped
/// in at the activity/workflow boundary, and its `Display` becomes the
/// user-visible failure message and the raw wire details. A prefix here (e.g.
/// `GenericError: message=`) would leak into those strings, stacking on every
/// re-wrap. Use the `Debug` impl when you need the typed, labelled form.
#[derive(Debug, Clone, Error)]
#[error("{message}")]
pub struct GenericError {
    pub message: String,
}

impl GenericError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Reason for non-determinism error
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum NonDeterminismReason {
    #[error("missing replay decision")]
    MissingReplayDecision,
    #[error("extra replay decision")]
    ExtraReplayDecision,
    #[error("mismatch")]
    Mismatch,
}

/// Error type for non-deterministic workflow execution
///
/// TODO: explain what non-determinism is in this context
/// FIXME: why so many strings? could mean we are losing type info, hurting debuggability or error recovery
#[derive(Debug, Clone, Error)]
#[error("NonDeterministicError: reason={reason}, context={context:?}")]
pub struct NonDeterministicError {
    pub reason: NonDeterminismReason,
    pub context: ReplayContext,
    pub history_event_text: Option<String>,
    pub decision_text: Option<String>,
}

/// Error type for panics in workflows
#[derive(Debug, Error)]
#[error("PanicError: message={message}, stack_trace={stack_trace}")]
pub struct PanicError {
    pub message: String,
    /// TODO: use `Backtrace` instead?
    pub stack_trace: String,
}

impl PanicError {
    pub fn new(message: impl Into<String>, stack_trace: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            stack_trace: stack_trace.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn stack_trace(&self) -> &str {
        &self.stack_trace
    }
}

/// Error for unknown external workflow executions
#[derive(Debug, Clone, Error)]
#[error("UnknownExternalWorkflowExecutionError")]
pub struct UnknownExternalWorkflowExecutionError;

/// Continue-as-new error - signals that workflow should continue with new execution
#[derive(Debug, Clone, Error)]
#[error("ContinueAsNewError: workflow_type={workflow_type}, task_list={task_list}")]
pub struct ContinueAsNewError {
    pub workflow_type: String,
    pub task_list: String,
    pub input: Vec<u8>,
    pub execution_start_to_close_timeout_seconds: i32,
    pub task_start_to_close_timeout_seconds: i32,
}

impl ContinueAsNewError {
    pub fn new(
        workflow_type: impl Into<String>,
        task_list: impl Into<String>,
        input: Vec<u8>,
        execution_start_to_close_timeout_seconds: i32,
        task_start_to_close_timeout_seconds: i32,
    ) -> Self {
        Self {
            workflow_type: workflow_type.into(),
            task_list: task_list.into(),
            input,
            execution_start_to_close_timeout_seconds,
            task_start_to_close_timeout_seconds,
        }
    }

    pub fn workflow_type(&self) -> &str {
        &self.workflow_type
    }

    pub fn task_list(&self) -> &str {
        &self.task_list
    }

    pub fn input(&self) -> &[u8] {
        &self.input
    }

    pub fn execution_start_to_close_timeout_seconds(&self) -> i32 {
        self.execution_start_to_close_timeout_seconds
    }

    pub fn task_start_to_close_timeout_seconds(&self) -> i32 {
        self.task_start_to_close_timeout_seconds
    }
}

/// Result pending error - for async activity completion
#[derive(Debug, Clone, Error)]
#[error("ErrResultPending")]
pub struct ErrResultPending;

/// Server error types
#[derive(Debug, Clone, Error)]
pub enum ServerError {
    #[error("EntityNotExistsError: {message}")]
    EntityNotExists { message: String },

    #[error("BadRequestError: {message}")]
    BadRequest { message: String },

    #[error("WorkflowExecutionAlreadyStartedError: {message}")]
    WorkflowExecutionAlreadyStarted { message: String },

    #[error("WorkflowExecutionAlreadyCompletedError: {message}")]
    WorkflowExecutionAlreadyCompleted { message: String },

    #[error("DomainAlreadyExistsError: {message}")]
    DomainAlreadyExists { message: String },

    #[error("DomainNotActiveError: {message}")]
    DomainNotActive { message: String },

    #[error("ServiceBusyError: {message}")]
    ServiceBusy { message: String },

    #[error("InternalServiceError: {message}")]
    InternalService { message: String },

    #[error("QueryFailedError: {message}")]
    QueryFailed { message: String },

    #[error("LimitExceededError: {message}")]
    LimitExceeded { message: String },

    #[error("ClientVersionNotSupportedError: {message}")]
    ClientVersionNotSupported { message: String },

    #[error("CancellationAlreadyRequestedError: {message}")]
    CancellationAlreadyRequested { message: String },
}

/// Main Cadence error type that encompasses all errors
///
/// TODO: docstrings for each variant
#[derive(Debug, Error)]
pub enum CadenceError {
    #[error(transparent)]
    Transport(TransportError),

    #[error(transparent)]
    Custom(#[from] CustomError),

    #[error(transparent)]
    Canceled(#[from] CanceledError),

    #[error(transparent)]
    Timeout(#[from] TimeoutError),

    #[error(transparent)]
    Terminated(#[from] TerminatedError),

    #[error(transparent)]
    Generic(#[from] GenericError),

    #[error(transparent)]
    Panic(#[from] PanicError),

    #[error(transparent)]
    UnknownExternalWorkflowExecution(#[from] UnknownExternalWorkflowExecutionError),

    #[error(transparent)]
    ContinueAsNew(#[from] ContinueAsNewError),

    #[error(transparent)]
    NonDeterministic(Box<NonDeterministicError>),

    #[error(transparent)]
    Server(#[from] ServerError),

    #[error("Workflow execution timed out")]
    WorkflowExecutionTimedOut,

    #[error("Workflow execution cancelled")]
    WorkflowExecutionCancelled,

    #[error("Workflow execution terminated")]
    WorkflowExecutionTerminated,

    /// A workflow task did not reach an all-blocked (or completed) state within
    /// the configured deadlock-detection timeout — it busy-looped or blocked the
    /// executor on a non-workflow operation. Mirrors Go's `PotentialDeadlock`
    /// panic raised by the `deadlockDetector`. Surfaced as a decision-task
    /// failure so the workflow survives and the task is retried.
    #[error("{0}")]
    PotentialDeadlock(String),

    /// The decision task's history failed an integrity check before replay
    /// (an event-ID gap, a premature end of stream, or a missing
    /// `WorkflowExecutionStarted`). Mirrors the sanity checks Go's `history`
    /// event handler runs (`internal_task_handlers.go`): rather than feed a
    /// corrupt or partially-fetched history into the replayer, the decision
    /// task is failed with this typed error.
    #[error(transparent)]
    HistoryIntegrity(#[from] HistoryIntegrityError),

    /// Generic catch-all for other error types
    /// This is used for compatibility and should be avoided in new code
    #[error("Other error: {0}")]
    Other(String),
}

/// Why a decision task's history failed its pre-replay integrity check.
///
/// These mirror the sanity checks in Go's `history` event handler
/// (`cadence-go-client/internal/internal_task_handlers.go`): a gapped history
/// (`missing history events`), a truncated stream (`premature end of stream`),
/// or a history that does not begin with `WorkflowExecutionStarted`. Surfacing
/// them as a distinct typed error keeps a malformed history from being replayed
/// as if it were valid (a silent wrong-replay), and lets the executor apply the
/// cache asymmetry Go does (a gap evicts the sticky entry; a truncation keeps
/// it).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HistoryIntegrityError {
    /// Two adjacent events are not consecutive by `event_id`: the stream skipped
    /// one or more events. Go: `missing history events, expectedNextEventID=%v
    /// but receivedNextEventID=%v`.
    #[error("missing history events, expected event id {expected} but received {received}")]
    MissingEvents { expected: i64, received: i64 },

    /// The history ended before reaching the decision task's `started_event_id`
    /// target — a partially-fetched (truncated) stream. Go: `history_events:
    /// premature end of stream, expectedLastEventID=%v but no more events after
    /// eventID=%v`.
    #[error(
        "history_events: premature end of stream, expected last event id {expected_last} \
         but no more events after event id {last_seen}"
    )]
    Truncated { expected_last: i64, last_seen: i64 },

    /// A non-empty history that does not begin with `WorkflowExecutionStarted`
    /// while a full history was required to (re)build the workflow from scratch.
    #[error("history is missing the WorkflowExecutionStarted event")]
    MissingStartedEvent,
}

impl From<NonDeterministicError> for CadenceError {
    fn from(err: NonDeterministicError) -> Self {
        CadenceError::NonDeterministic(Box::new(err))
    }
}

impl From<TransportError> for CadenceError {
    /// Promote a typed server error decoded at the transport layer into a
    /// [`CadenceError::Server`] so callers can match on it directly (e.g.
    /// [`is_entity_not_exists_error`], [`is_workflow_execution_already_started_error`]).
    /// Every other transport failure stays wrapped in [`CadenceError::Transport`].
    fn from(err: TransportError) -> Self {
        match err {
            TransportError::Server(server) => CadenceError::Server(server),
            other => CadenceError::Transport(other),
        }
    }
}

pub type CadenceResult<T> = Result<T, CadenceError>;

/// Helper functions for creating errors
pub mod factory {
    use super::*;

    pub fn custom_error(reason: impl Into<String>, details: Vec<u8>) -> CustomError {
        CustomError::new(reason, details)
    }

    pub fn canceled_error(details: Vec<u8>) -> CanceledError {
        CanceledError::new(details)
    }

    pub fn timeout_error(
        timeout_type: TimeoutType,
        details: Vec<u8>,
        last_heartbeat_details: Vec<u8>,
    ) -> TimeoutError {
        TimeoutError::new(timeout_type, details, last_heartbeat_details)
    }

    pub fn terminated_error(details: Vec<u8>) -> TerminatedError {
        TerminatedError::new(details)
    }

    pub fn generic_error(message: impl Into<String>) -> GenericError {
        GenericError::new(message)
    }

    pub fn panic_error(message: impl Into<String>, stack_trace: impl Into<String>) -> PanicError {
        PanicError::new(message, stack_trace)
    }

    pub fn unknown_external_workflow_execution_error() -> UnknownExternalWorkflowExecutionError {
        UnknownExternalWorkflowExecutionError
    }

    pub fn continue_as_new_error(
        workflow_type: impl Into<String>,
        task_list: impl Into<String>,
        input: Vec<u8>,
        execution_start_to_close_timeout_seconds: i32,
        task_start_to_close_timeout_seconds: i32,
    ) -> ContinueAsNewError {
        ContinueAsNewError::new(
            workflow_type,
            task_list,
            input,
            execution_start_to_close_timeout_seconds,
            task_start_to_close_timeout_seconds,
        )
    }

    #[expect(clippy::too_many_arguments)]
    pub fn non_deterministic_error(
        reason: NonDeterminismReason,
        workflow_type: impl Into<String>,
        workflow_id: impl Into<String>,
        run_id: impl Into<String>,
        task_list: impl Into<String>,
        domain_name: impl Into<String>,
        history_event_text: Option<String>,
        decision_text: Option<String>,
    ) -> NonDeterministicError {
        NonDeterministicError {
            reason,
            context: ReplayContext {
                workflow_type: workflow_type.into(),
                workflow_id: workflow_id.into(),
                run_id: run_id.into(),
                task_list: task_list.into(),
                domain_name: domain_name.into(),
            },
            history_event_text,
            decision_text,
        }
    }
}

/// Helper functions to check error types
pub fn is_custom_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Custom(_))
}

pub fn is_canceled_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Canceled(_))
}

pub fn is_timeout_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Timeout(_))
}

pub fn is_terminated_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Terminated(_))
}

pub fn is_continue_as_new_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::ContinueAsNew(_))
}

pub fn is_panic_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Panic(_))
}

pub fn is_generic_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::Generic(_))
}

pub fn is_entity_not_exists_error(err: &CadenceError) -> bool {
    matches!(
        err,
        CadenceError::Server(ServerError::EntityNotExists { .. })
    )
}

pub fn is_workflow_execution_already_started_error(err: &CadenceError) -> bool {
    matches!(
        err,
        CadenceError::Server(ServerError::WorkflowExecutionAlreadyStarted { .. })
    )
}

pub fn is_non_deterministic_error(err: &CadenceError) -> bool {
    matches!(err, CadenceError::NonDeterministic(_))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generic_error_display_is_bare_message() {
        // Go's `GenericError.Error()` returns the raw error string with no type
        // prefix. Our `Display` must match, so a plain failure message boxed into
        // a `GenericError` surfaces (and hits the wire) unprefixed (issue #129).
        let err = GenericError::new("boom");
        assert_eq!(err.to_string(), "boom");
        // The transparent `CadenceError::Generic` wrapper delegates to it, so the
        // bare message survives one layer of wrapping...
        let cadence = CadenceError::Generic(err);
        assert_eq!(cadence.to_string(), "boom");
        // ...and re-boxing the display string (as the activity->workflow boundary
        // does) does not stack a prefix.
        let reboxed = GenericError::new(cadence.to_string());
        assert_eq!(reboxed.to_string(), "boom");
    }

    #[test]
    fn test_transport_server_error_promotes_to_cadence_server() {
        // A typed server error decoded at the transport layer must surface as a
        // matchable `CadenceError::Server`, not an opaque transport error.
        let transport = TransportError::Server(ServerError::EntityNotExists {
            message: "missing".to_string(),
        });
        let cadence: CadenceError = transport.into();
        assert!(is_entity_not_exists_error(&cadence));

        let started = CadenceError::from(TransportError::Server(
            ServerError::WorkflowExecutionAlreadyStarted {
                message: "dup".to_string(),
            },
        ));
        assert!(is_workflow_execution_already_started_error(&started));
    }

    #[test]
    fn test_non_server_transport_error_stays_transport() {
        let cadence: CadenceError = TransportError::Timeout(Duration::from_secs(1)).into();
        assert!(matches!(cadence, CadenceError::Transport(_)));
    }

    #[test]
    fn test_transient_classification_matches_go() {
        // Service-busy and internal-service are transient; other typed server
        // errors are caller-caused and must not be retried.
        assert!(TransportError::Server(ServerError::ServiceBusy {
            message: String::new()
        })
        .is_retryable());
        assert!(TransportError::Server(ServerError::InternalService {
            message: String::new()
        })
        .is_retryable());
        assert!(!TransportError::Server(ServerError::EntityNotExists {
            message: String::new()
        })
        .is_retryable());
        assert!(
            !TransportError::Server(ServerError::WorkflowExecutionAlreadyStarted {
                message: String::new()
            })
            .is_retryable()
        );
        assert!(!TransportError::Server(ServerError::BadRequest {
            message: String::new()
        })
        .is_retryable());
        // Go's isServiceTransientError lists LimitExceededError as
        // intentionally-not-retried, unlike service-busy.
        assert!(!TransportError::Server(ServerError::LimitExceeded {
            message: String::new()
        })
        .is_retryable());

        // Only service-busy carries the extra retry-after delay.
        assert!(TransportError::Server(ServerError::ServiceBusy {
            message: String::new()
        })
        .is_service_busy());
        assert!(!TransportError::Server(ServerError::InternalService {
            message: String::new()
        })
        .is_service_busy());
    }

    #[test]
    fn test_grpc_status_classification_matches_go_table_for_every_code() {
        // Mirrors `isServiceTransientError`'s gRPC-code branch: only these six
        // codes are retryable, and only ResourceExhausted carries the extra
        // service-busy retry-after delay. Table-driven over every `tonic::Code`
        // so a typo in the match arms is caught immediately.
        let cases = [
            (Code::Ok, false, false),
            (Code::Cancelled, false, false),
            (Code::Unknown, true, false),
            (Code::InvalidArgument, false, false),
            (Code::DeadlineExceeded, true, false),
            (Code::NotFound, false, false),
            (Code::AlreadyExists, false, false),
            (Code::PermissionDenied, false, false),
            (Code::ResourceExhausted, true, true),
            (Code::FailedPrecondition, false, false),
            (Code::Aborted, true, false),
            (Code::OutOfRange, false, false),
            (Code::Unimplemented, false, false),
            (Code::Internal, true, false),
            (Code::Unavailable, true, false),
            (Code::DataLoss, false, false),
            (Code::Unauthenticated, false, false),
        ];

        for (code, expect_retryable, expect_service_busy) in cases {
            let err = TransportError::GrpcStatus {
                code,
                message: "boom".to_string(),
                details: Vec::new(),
            };
            assert_eq!(
                err.is_retryable(),
                expect_retryable,
                "is_retryable({code:?}) expected {expect_retryable}"
            );
            assert_eq!(
                err.is_service_busy(),
                expect_service_busy,
                "is_service_busy({code:?}) expected {expect_service_busy}"
            );
            assert_eq!(err.grpc_code(), Some(code));
        }
    }

    #[test]
    fn test_grpc_code_is_none_for_non_grpc_variants() {
        assert_eq!(
            TransportError::Timeout(Duration::from_secs(1)).grpc_code(),
            None
        );
        assert_eq!(
            TransportError::Server(ServerError::ServiceBusy {
                message: String::new()
            })
            .grpc_code(),
            None
        );
    }

    #[test]
    fn test_from_tonic_status_preserves_code_message_and_details() {
        let status = tonic::Status::new(Code::Unavailable, "server is down");
        let err: TransportError = status.into();
        match err {
            TransportError::GrpcStatus {
                code,
                message,
                details,
            } => {
                assert_eq!(code, Code::Unavailable);
                assert_eq!(message, "server is down");
                assert_eq!(details, Vec::<u8>::new());
            }
            other => panic!("expected GrpcStatus, got {other:?}"),
        }
    }

    #[test]
    fn test_is_predicates_true_only_for_own_variant() {
        // A wrong-variant typo in any of these `matches!` bodies must fail this
        // test: each predicate should be true for exactly the `CadenceError`
        // variant it names, and false for every other variant in this table.
        let non_deterministic = CadenceError::from(factory::non_deterministic_error(
            NonDeterminismReason::Mismatch,
            "wt",
            "wid",
            "rid",
            "tl",
            "dn",
            None,
            None,
        ));

        type PredicateCase = (&'static str, CadenceError, fn(&CadenceError) -> bool);

        let cases: [PredicateCase; 8] = [
            (
                "custom",
                CadenceError::Custom(CustomError::new("reason", Vec::new())),
                is_custom_error,
            ),
            (
                "canceled",
                CadenceError::Canceled(CanceledError::new(Vec::new())),
                is_canceled_error,
            ),
            (
                "timeout",
                CadenceError::Timeout(TimeoutError::new(
                    TimeoutType::StartToClose,
                    Vec::new(),
                    Vec::new(),
                )),
                is_timeout_error,
            ),
            (
                "terminated",
                CadenceError::Terminated(TerminatedError::new(Vec::new())),
                is_terminated_error,
            ),
            (
                "continue_as_new",
                CadenceError::ContinueAsNew(ContinueAsNewError::new(
                    "wf_type",
                    "task_list",
                    Vec::new(),
                    1,
                    1,
                )),
                is_continue_as_new_error,
            ),
            (
                "panic",
                CadenceError::Panic(PanicError::new("message", "stack")),
                is_panic_error,
            ),
            (
                "generic",
                CadenceError::Generic(GenericError::new("message")),
                is_generic_error,
            ),
            (
                "non_deterministic",
                non_deterministic,
                is_non_deterministic_error,
            ),
        ];

        for (subject_name, subject, _) in &cases {
            for (predicate_name, _, predicate) in &cases {
                let result = predicate(subject);
                let expected = subject_name == predicate_name;
                assert_eq!(
                    result, expected,
                    "expected {predicate_name}({subject_name}) == {expected}, got {result}"
                );
            }
        }
    }
}
