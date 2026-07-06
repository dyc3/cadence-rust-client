use crate::context::LocalActivityOptions;
use crabdance_core::{ActivityOptions, ChildWorkflowOptions};
use std::time::Duration;

/// Workflow command
#[derive(Debug)]
pub enum WorkflowCommand {
    ScheduleActivity(ScheduleActivityCommand),
    ScheduleLocalActivity(ScheduleLocalActivityCommand),
    StartChildWorkflow(StartChildWorkflowCommand),
    RequestCancelActivity(RequestCancelActivityCommand),
    RequestCancelLocalActivity(RequestCancelLocalActivityCommand),
    RequestCancelChildWorkflow(RequestCancelChildWorkflowCommand),
    StartTimer(StartTimerCommand),
    CancelTimer(CancelTimerCommand),
    CompleteWorkflow(CompleteWorkflowCommand),
    FailWorkflow(FailWorkflowCommand),
    CancelWorkflow(CancelWorkflowCommand),
    ContinueAsNewWorkflow(ContinueAsNewWorkflowCommand),
    SignalExternalWorkflow(SignalExternalWorkflowCommand),
    RequestCancelExternalWorkflow(RequestCancelExternalWorkflowCommand),
    RecordMarker(RecordMarkerCommand),
    UpsertSearchAttributes(UpsertSearchAttributesCommand),
}

#[derive(Debug)]
pub struct ScheduleActivityCommand {
    pub activity_id: String,
    pub activity_type: String,
    pub args: Option<Vec<u8>>,
    pub options: ActivityOptions,
}

#[derive(Debug)]
pub struct ScheduleLocalActivityCommand {
    pub activity_id: String,
    pub activity_type: String,
    pub args: Option<Vec<u8>>,
    pub options: LocalActivityOptions,
}

#[derive(Debug)]
pub struct StartChildWorkflowCommand {
    pub workflow_id: String,
    pub workflow_type: String,
    pub args: Option<Vec<u8>>,
    pub options: ChildWorkflowOptions,
}

#[derive(Debug)]
pub struct StartTimerCommand {
    pub timer_id: String,
    pub duration: Duration,
}

#[derive(Debug)]
pub struct CancelTimerCommand {
    pub timer_id: String,
}

#[derive(Debug)]
pub struct RequestCancelActivityCommand {
    pub activity_id: String,
}

/// Request cancellation of an in-flight local activity started by this workflow
/// (Go's `RequestCancelLocalActivity` in `internal/workflow.go`, which calls
/// `task.cancel()` on the pending local-activity task). Unlike the other cancel
/// commands this is **worker-local**: it is not a wire decision and drives no
/// decision state machine. The worker cancels the running attempt (or, if the
/// activity had not yet reached the executor, drops the pending submission) and
/// completes it with a `CanceledError` **through the normal completion path**, so
/// the result is recorded in the local-activity marker and replay stays
/// deterministic — the workflow future never resolves eagerly from the cancel.
#[derive(Debug)]
pub struct RequestCancelLocalActivityCommand {
    pub activity_id: String,
}

/// Request cancellation of a child workflow started by this workflow (Go's
/// `RequestCancelChildWorkflow`): routed through the child-workflow decision
/// state machine, emitting a child-only `RequestCancelExternalWorkflowExecution`
/// decision once the child has started (with Go's v0.18.4 pre-start race
/// semantics before that).
#[derive(Debug)]
pub struct RequestCancelChildWorkflowCommand {
    pub workflow_id: String,
}

#[derive(Debug)]
pub struct CompleteWorkflowCommand {
    pub result: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct FailWorkflowCommand {
    pub reason: String,
    pub details: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct CancelWorkflowCommand {
    pub details: Option<Vec<u8>>,
}

#[derive(Debug)]
pub struct ContinueAsNewWorkflowCommand {
    pub workflow_type: String,
    pub input: Option<Vec<u8>>,
    pub options: crate::context::ContinueAsNewOptions,
}

#[derive(Debug)]
pub struct SignalExternalWorkflowCommand {
    pub signal_id: String, // Internal ID for tracking
    pub domain: Option<String>,
    pub workflow_id: String,
    pub run_id: Option<String>,
    pub signal_name: String,
    pub args: Option<Vec<u8>>,
    pub child_workflow_only: bool,
}

#[derive(Debug)]
pub struct RequestCancelExternalWorkflowCommand {
    pub cancellation_id: String, // Internal ID for tracking
    pub domain: Option<String>,
    pub workflow_id: String,
    pub run_id: Option<String>,
    pub child_workflow_only: bool,
}

#[derive(Debug)]
pub struct RecordMarkerCommand {
    pub marker_name: String,
    pub details: Vec<u8>,
    pub header: Option<crabdance_proto::shared::Header>,
}

#[derive(Debug)]
pub struct UpsertSearchAttributesCommand {
    /// Search attribute key/value pairs; values are encoded payloads (typically JSON).
    pub search_attributes: Vec<(String, Vec<u8>)>,
}
