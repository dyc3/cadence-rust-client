//! Workflow futures.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crabdance_core::GenericError;
use crabdance_proto::shared::TimeoutType as ProtoTimeoutType;
use std::error::Error;

/// Future for child workflow execution
pub type ChildWorkflowFuture =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>>;

/// Future for activity execution
pub type ActivityFuture =
    Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultActivityError>> + Send>>;

/// Classification of activity failure types
#[derive(Debug, Clone, PartialEq)]
pub enum ActivityFailureType {
    ExecutionFailed,
    Panic,
    Retryable,
    NonRetryable,
    Application,
    Cancelled,
    Timeout(TimeoutType),
}

/// Timeout type for activity failures
#[derive(Debug, Clone, PartialEq)]
pub enum TimeoutType {
    StartToClose,
    ScheduleToStart,
    ScheduleToClose,
    Heartbeat,
}

/// Boxed error type for workflow/activity failures
pub type BoxError = Arc<dyn Error + Send + Sync>;

/// Convert a message into a boxed error
pub fn boxed_error(message: impl Into<String>) -> BoxError {
    Arc::new(GenericError::new(message))
}

pub fn boxed_error_from<E>(error: E) -> BoxError
where
    E: Error + Send + Sync + 'static,
{
    Arc::new(error)
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("Workflow execution failed: {message}")]
pub struct WorkflowFailureMessage {
    message: String,
}

impl WorkflowFailureMessage {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// Detailed information about an activity failure
#[derive(Debug, Clone)]
pub struct ActivityFailureInfo {
    /// Classification of the error type
    pub failure_type: ActivityFailureType,
    /// Human-readable error message
    pub message: String,
    /// Structured error details/payload (optional)
    pub details: Option<Vec<u8>>,
    /// Whether this error is retryable
    pub retryable: bool,
}

impl ActivityFailureInfo {
    /// Convert details bytes to a string representation
    pub fn details_as_string(&self) -> Option<String> {
        self.details
            .as_ref()
            .map(|d| String::from_utf8_lossy(d).to_string())
    }
}

impl fmt::Display for ActivityFailureInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Workflow error
#[derive(Debug, Clone, thiserror::Error)]
pub enum WorkflowError<E = BoxError>
where
    E: fmt::Display + fmt::Debug + Send + Sync + Clone + 'static,
{
    #[error("Workflow execution failed: {0}")]
    ExecutionFailed(E),
    #[error("Non-deterministic workflow: {0}")]
    NonDeterministic(String),
    #[error("Workflow panicked: {0}")]
    Panic(String),
    #[error("Activity failed: {0}")]
    ActivityFailed(ActivityFailureInfo),
    #[error("Child workflow failed: {0}")]
    ChildWorkflowFailed(E),
    #[error("Signal failed: {0}")]
    SignalFailed(E),
    #[error("Cancel failed: {0}")]
    CancelFailed(E),
    #[error("Continue as new")]
    ContinueAsNew,
    /// The workflow (or an awaited timer/activity/child it owns) was cancelled.
    /// `details` carries the opaque cancel payload recorded by the server (Go's
    /// `CanceledError` details); `None` means no details were supplied.
    #[error("Workflow cancelled")]
    Cancelled { details: Option<Vec<u8>> },
    #[error("Generic error: {0}")]
    Generic(E),
}

pub type DefaultWorkflowError = WorkflowError<BoxError>;

impl WorkflowError<BoxError> {
    pub fn message(message: impl Into<String>) -> Self {
        Self::Generic(boxed_error(message))
    }

    pub fn execution_failed(message: impl Into<String>) -> Self {
        Self::ExecutionFailed(Arc::new(WorkflowFailureMessage::new(message)))
    }

    pub fn execution_failed_error<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::ExecutionFailed(boxed_error_from(error))
    }

    pub fn generic_error<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::Generic(boxed_error_from(error))
    }

    pub fn child_workflow_failed(message: impl Into<String>) -> Self {
        Self::ChildWorkflowFailed(boxed_error(message))
    }

    pub fn child_workflow_failed_error<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::ChildWorkflowFailed(boxed_error_from(error))
    }

    pub fn signal_failed(message: impl Into<String>) -> Self {
        Self::SignalFailed(boxed_error(message))
    }

    pub fn cancel_failed(message: impl Into<String>) -> Self {
        Self::CancelFailed(boxed_error(message))
    }
}

impl<E> WorkflowError<E>
where
    E: fmt::Display + fmt::Debug + Send + Sync + Clone + 'static,
{
    /// Whether this represents a workflow business failure (an execution/generic/
    /// activity/child/signal/cancel failure or a panic) — as opposed to a control-flow
    /// signal such as cancellation or continue-as-new. This is the Rust analogue of
    /// treating an error as a real workflow error rather than a lifecycle outcome.
    pub fn is_workflow_error(&self) -> bool {
        !matches!(
            self,
            WorkflowError::Cancelled { .. } | WorkflowError::ContinueAsNew
        )
    }

    /// Construct a cancellation carrying no details.
    pub fn cancelled() -> Self {
        WorkflowError::Cancelled { details: None }
    }

    /// Construct a cancellation carrying the given opaque cancel `details`.
    pub fn cancelled_with_details(details: Option<Vec<u8>>) -> Self {
        WorkflowError::Cancelled { details }
    }

    /// Whether this is a cancellation (Go's `IsCanceledError`).
    ///
    /// Only `Cancelled` counts — `CancelFailed` means a cancel *request* failed and is
    /// a genuine workflow error, so it is excluded.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, WorkflowError::Cancelled { .. })
    }

    /// Whether this is a continue-as-new signal (Go's `IsContinueAsNewError`).
    pub fn is_continue_as_new(&self) -> bool {
        matches!(self, WorkflowError::ContinueAsNew)
    }

    /// Whether this is a non-determinism error (replay mismatch).
    pub fn is_non_deterministic(&self) -> bool {
        matches!(self, WorkflowError::NonDeterministic(_))
    }
}

/// Activity error
#[derive(Debug, Clone, thiserror::Error)]
pub enum ActivityError<E = BoxError>
where
    E: fmt::Display + fmt::Debug + Send + Sync + Clone + 'static,
{
    #[error("Activity execution failed: {0}")]
    ExecutionFailed(E),
    /// The activity panicked (Go's `PanicError`). `error` carries the panic
    /// message; `stack_trace` carries the backtrace captured at the catch site
    /// (empty when none could be captured). Both survive to the
    /// `cadenceInternal:Panic` wire encoding as the two JSON-framed detail
    /// values, mirroring Go's `newPanicError(value, stackTrace)`.
    #[error("Activity panicked: {error}")]
    Panic { error: E, stack_trace: String },
    #[error("Retryable activity error: {0}")]
    Retryable(E),
    #[error("Non-retryable activity error: {0}")]
    NonRetryable(E),
    #[error("Application error: {0}")]
    Application(E),
    #[error("Retryable with delay: {0}ms")]
    RetryableWithDelay(E, u64),
    /// A custom, application-defined failure carrying a caller-chosen `reason`
    /// and opaque JSON-framed `details`. The Rust analogue of Go's
    /// `NewCustomError`: the reason survives to the workflow (as a
    /// `CadenceError::Custom`) and the details decode back to the typed value(s)
    /// the activity supplied. The reason must not start with `cadenceInternal:`,
    /// which is reserved for SDK-internal reasons (panic/generic/canceled/timeout).
    #[error("Custom activity error: {reason}")]
    Custom { reason: String, details: Vec<u8> },
    /// The activity was cancelled. `details` carries the opaque cancel payload
    /// (the server's `ActivityTaskCanceled` details, or an explicit
    /// `NewCanceledError(details)` from the activity); `None` means none were
    /// supplied.
    #[error("Activity cancelled")]
    Cancelled { details: Option<Vec<u8>> },
    #[error("Activity timed out: {0:?}")]
    Timeout(ProtoTimeoutType),
    /// Not an error: the activity will be completed asynchronously (out of band) via
    /// `Client::complete_activity` / `complete_activity_by_id`. The worker must NOT
    /// auto-respond to the server when an activity returns this. Rust analogue of Go's
    /// `ErrActivityResultPending`.
    #[error("activity result pending - will be completed asynchronously")]
    ResultPending,
}

pub type DefaultActivityError = ActivityError<BoxError>;

impl<E> ActivityError<E>
where
    E: fmt::Display + fmt::Debug + Send + Sync + Clone + 'static,
{
    /// Signal that the activity will be completed asynchronously (out of band). The
    /// worker will not auto-respond; complete it later via the client. Go's
    /// `ErrActivityResultPending`.
    pub fn result_pending() -> Self {
        Self::ResultPending
    }

    /// Whether this is the result-pending sentinel (async completion requested).
    pub fn is_result_pending(&self) -> bool {
        matches!(self, ActivityError::ResultPending)
    }

    /// Construct a cancellation carrying no details.
    pub fn cancelled() -> Self {
        Self::Cancelled { details: None }
    }

    /// Construct a cancellation carrying the given opaque cancel `details`.
    pub fn cancelled_with_details(details: Option<Vec<u8>>) -> Self {
        Self::Cancelled { details }
    }

    /// Whether this is a cancellation (Go's `IsCanceledError`).
    pub fn is_cancelled(&self) -> bool {
        matches!(self, ActivityError::Cancelled { .. })
    }
}

impl ActivityError<BoxError> {
    /// Create a retryable error
    pub fn retryable(message: impl Into<String>) -> Self {
        Self::Retryable(boxed_error(message))
    }

    /// Create a non-retryable error
    pub fn non_retryable(message: impl Into<String>) -> Self {
        Self::NonRetryable(boxed_error(message))
    }

    /// Create an application error
    pub fn application(message: impl Into<String>) -> Self {
        Self::Application(boxed_error(message))
    }

    /// Construct a panic error carrying the panic `message` and a captured
    /// `stack_trace`. Rust analogue of Go's `newPanicError(value, stackTrace)`:
    /// the stack trace survives to the `cadenceInternal:Panic` wire encoding as
    /// the second JSON-framed detail value. Pass an empty `stack_trace` when the
    /// catch site could not capture one.
    pub fn panicked(message: impl Into<String>, stack_trace: impl Into<String>) -> Self {
        Self::Panic {
            error: boxed_error(message),
            stack_trace: stack_trace.into(),
        }
    }

    /// Fail the activity with a custom `reason` and a single typed detail value,
    /// Go's `NewCustomError` analogue. The detail is JSON-framed the way a Go
    /// peer expects (`json.Encoder` framing), so it round-trips to the workflow
    /// as a `CadenceError::Custom` whose details decode back to `T`.
    ///
    /// Panics if `reason` starts with the reserved `cadenceInternal:` prefix,
    /// mirroring Go's guard in `NewCustomError`.
    pub fn custom<T: serde::Serialize>(reason: impl Into<String>, details: &T) -> Self {
        let reason = reason.into();
        assert!(
            !reason.starts_with(crabdance_core::CADENCE_INTERNAL_PREFIX),
            "'cadenceInternal:' is a reserved reason prefix; use a different reason"
        );
        let details = crabdance_core::encode_json_values(std::slice::from_ref(details))
            .expect("activity custom-error details must be JSON-serializable");
        Self::Custom { reason, details }
    }

    /// Fail the activity with a custom `reason` and already-encoded detail bytes.
    /// Use this when the details are pre-serialized (or empty); see [`Self::custom`]
    /// for the typed-value convenience.
    pub fn custom_with_details(reason: impl Into<String>, details: Vec<u8>) -> Self {
        let reason = reason.into();
        assert!(
            !reason.starts_with(crabdance_core::CADENCE_INTERNAL_PREFIX),
            "'cadenceInternal:' is a reserved reason prefix; use a different reason"
        );
        Self::Custom { reason, details }
    }

    /// Create an execution failed error
    pub fn execution_failed(message: impl Into<String>) -> Self {
        Self::ExecutionFailed(boxed_error(message))
    }

    /// Create an execution failed error from a typed error
    pub fn execution_failed_error<E>(error: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::ExecutionFailed(boxed_error_from(error))
    }

    /// Check if error is retryable
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Retryable(_) | Self::RetryableWithDelay(_, _))
    }
}

/// A future that returns `Pending` exactly once, waking itself immediately, so
/// the enclosing task is re-polled on the dispatcher's next pass.
///
/// Replay paths use this to avoid resolving a recorded outcome on the same poll
/// that submitted the operation (claimed its decision): in the original
/// execution no outcome can precede its own schedule decision, so sibling
/// branches racing in the same pass — `workflow_select!` arms — were polled,
/// and submitted their schedule decisions, before any result resolved the
/// race. Yielding once between claim and consume reproduces that interleaving
/// on a from-scratch re-execution (issue #65); without it, the first-listed
/// branch would resolve on its first poll and its rivals would never submit,
/// leaving their recorded decisions unclaimed.
pub fn yield_once() -> YieldOnce {
    YieldOnce { yielded: false }
}

/// Future returned by [`yield_once`].
pub struct YieldOnce {
    yielded: bool,
}

impl Future for YieldOnce {
    type Output = ();

    fn poll(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        if self.yielded {
            std::task::Poll::Ready(())
        } else {
            self.yielded = true;
            cx.waker().wake_by_ref();
            std::task::Poll::Pending
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    use super::yield_once;

    /// A waker that counts how many times it was woken, so a test can pin the
    /// self-wake-once contract.
    struct CountingWaker(AtomicUsize);

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// AC (#182): `yield_once` returns `Pending` exactly once — self-waking so
    /// the enclosing task is re-polled on the dispatcher's next pass — then
    /// resolves `Ready` on the second poll. This self-wake-once contract is what
    /// the `workflow_select!` replay interleaving depends on (issue #65): a
    /// racing branch yields between claiming its recorded decision and consuming
    /// its recorded result, so its rivals are polled (and submit their own
    /// decisions) in between.
    #[test]
    fn yield_once_pends_with_self_wake_then_ready() {
        let waker_state = Arc::new(CountingWaker(AtomicUsize::new(0)));
        let waker = Waker::from(waker_state.clone());
        let mut cx = Context::from_waker(&waker);

        let mut fut = yield_once();

        assert_eq!(
            Pin::new(&mut fut).poll(&mut cx),
            Poll::Pending,
            "first poll yields Pending"
        );
        assert_eq!(
            waker_state.0.load(Ordering::SeqCst),
            1,
            "the first poll self-wakes exactly once so the task is re-polled"
        );

        assert_eq!(
            Pin::new(&mut fut).poll(&mut cx),
            Poll::Ready(()),
            "the second poll resolves Ready"
        );
        assert_eq!(
            waker_state.0.load(Ordering::SeqCst),
            1,
            "the resolving poll does not wake again"
        );
    }
}
