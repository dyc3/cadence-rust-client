//! Shared types used across the Cadence protocol.
//!
//! These types are **hand-written mirrors** of the Thrift/proto shapes used by
//! the Cadence Go client (pinned to upstream cadence-go-client v1.4.0) — they
//! are *not* generated. They represent the core data structures for workflow
//! execution, history events, and more; keep them in sync with the reference
//! clone in `./cadence-go-client` when adding fields.
//!
//! [`EventType`] discriminants are pinned to the Thrift `EventType` numbering
//! the Cadence server uses on the wire (issue #94); see the doc comment on
//! [`EventType`] and `tests/event_type_discriminants.rs` before renumbering
//! or reordering variants.

use serde::{Deserialize, Serialize};

/// Unique identifier for a workflow execution
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkflowExecution {
    /// The workflow ID (user-defined or system-generated)
    pub workflow_id: String,
    /// The run ID (unique for each run of a workflow)
    pub run_id: String,
}

impl WorkflowExecution {
    pub fn new(workflow_id: impl Into<String>, run_id: impl Into<String>) -> Self {
        Self {
            workflow_id: workflow_id.into(),
            run_id: run_id.into(),
        }
    }
}

/// Workflow type information
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowType {
    pub name: String,
}

/// Activity type information
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityType {
    pub name: String,
}

/// Task list identifier
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskList {
    pub name: String,
    pub kind: TaskListKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(i32)]
pub enum TaskListKind {
    Normal = 0,
    Sticky = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum TaskListType {
    Decision = 0,
    Activity = 1,
}

/// Encoding type for data serialization
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum EncodingType {
    ThriftRw = 0,
    Proto3 = 1,
    Json = 2,
    Unknown = 3,
}

/// Represents a single event in workflow history
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEvent {
    pub event_id: i64,
    pub timestamp: i64,
    pub event_type: EventType,
    pub version: i64,
    pub task_id: i64,
    #[serde(flatten)]
    pub attributes: Option<EventAttributes>,
}

/// History event types.
///
/// Discriminants are pinned to the Thrift `EventType` enum from the Cadence
/// Go client (`.gen/go/shared/shared.go`, upstream v1.4.0), which is the
/// wire numbering the Cadence server and CLI use. They are guarded by
/// `test_event_type_discriminants_match_thrift` in
/// `tests/event_type_discriminants.rs`; do not renumber without updating
/// that pin against the Thrift IDL.
///
/// Note: nothing in this client currently serializes these values as
/// integers — serde encodes the variant *names* — but the numbering is kept
/// wire-aligned so any future numeric conversion is correct by construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum EventType {
    WorkflowExecutionStarted = 0,
    WorkflowExecutionCompleted = 1,
    WorkflowExecutionFailed = 2,
    WorkflowExecutionTimedOut = 3,
    DecisionTaskScheduled = 4,
    DecisionTaskStarted = 5,
    DecisionTaskCompleted = 6,
    DecisionTaskTimedOut = 7,
    DecisionTaskFailed = 8,
    ActivityTaskScheduled = 9,
    ActivityTaskStarted = 10,
    ActivityTaskCompleted = 11,
    ActivityTaskFailed = 12,
    ActivityTaskTimedOut = 13,
    ActivityTaskCancelRequested = 14,
    RequestCancelActivityTaskFailed = 15,
    ActivityTaskCanceled = 16,
    TimerStarted = 17,
    TimerFired = 18,
    CancelTimerFailed = 19,
    TimerCanceled = 20,
    WorkflowExecutionCancelRequested = 21,
    WorkflowExecutionCanceled = 22,
    RequestCancelExternalWorkflowExecutionInitiated = 23,
    RequestCancelExternalWorkflowExecutionFailed = 24,
    ExternalWorkflowExecutionCancelRequested = 25,
    MarkerRecorded = 26,
    WorkflowExecutionSignaled = 27,
    WorkflowExecutionTerminated = 28,
    WorkflowExecutionContinuedAsNew = 29,
    StartChildWorkflowExecutionInitiated = 30,
    StartChildWorkflowExecutionFailed = 31,
    ChildWorkflowExecutionStarted = 32,
    ChildWorkflowExecutionCompleted = 33,
    ChildWorkflowExecutionFailed = 34,
    ChildWorkflowExecutionCanceled = 35,
    ChildWorkflowExecutionTimedOut = 36,
    ChildWorkflowExecutionTerminated = 37,
    SignalExternalWorkflowExecutionInitiated = 38,
    SignalExternalWorkflowExecutionFailed = 39,
    ExternalWorkflowExecutionSignaled = 40,
    UpsertWorkflowSearchAttributes = 41,
    /// Sentinel for a history-event attribute type that has no mapping in this
    /// client (e.g. an unknown or newer server event type). Surfaced explicitly
    /// so consumers can detect and reject it rather than silently mislabeling it
    /// as `WorkflowExecutionStarted`. This variant is client-side only and has
    /// no Thrift counterpart (Thrift values are all non-negative).
    Unknown = -1,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EventAttributes {
    WorkflowExecutionStartedEventAttributes(Box<WorkflowExecutionStartedEventAttributes>),
    WorkflowExecutionCompletedEventAttributes(Box<WorkflowExecutionCompletedEventAttributes>),
    WorkflowExecutionFailedEventAttributes(Box<WorkflowExecutionFailedEventAttributes>),
    WorkflowExecutionTimedOutEventAttributes(Box<WorkflowExecutionTimedOutEventAttributes>),
    WorkflowExecutionContinuedAsNewEventAttributes(
        Box<WorkflowExecutionContinuedAsNewEventAttributes>,
    ),
    DecisionTaskScheduledEventAttributes(Box<DecisionTaskScheduledEventAttributes>),
    DecisionTaskStartedEventAttributes(Box<DecisionTaskStartedEventAttributes>),
    DecisionTaskCompletedEventAttributes(Box<DecisionTaskCompletedEventAttributes>),
    DecisionTaskTimedOutEventAttributes(Box<DecisionTaskTimedOutEventAttributes>),
    DecisionTaskFailedEventAttributes(Box<DecisionTaskFailedEventAttributes>),
    ActivityTaskScheduledEventAttributes(Box<ActivityTaskScheduledEventAttributes>),
    ActivityTaskStartedEventAttributes(Box<ActivityTaskStartedEventAttributes>),
    ActivityTaskCompletedEventAttributes(Box<ActivityTaskCompletedEventAttributes>),
    ActivityTaskFailedEventAttributes(Box<ActivityTaskFailedEventAttributes>),
    ActivityTaskTimedOutEventAttributes(Box<ActivityTaskTimedOutEventAttributes>),
    ActivityTaskCancelRequestedEventAttributes(Box<ActivityTaskCancelRequestedEventAttributes>),
    RequestCancelActivityTaskFailedEventAttributes(
        Box<RequestCancelActivityTaskFailedEventAttributes>,
    ),
    ActivityTaskCanceledEventAttributes(Box<ActivityTaskCanceledEventAttributes>),
    TimerStartedEventAttributes(Box<TimerStartedEventAttributes>),
    TimerFiredEventAttributes(Box<TimerFiredEventAttributes>),
    WorkflowExecutionCancelRequestedEventAttributes(
        Box<WorkflowExecutionCancelRequestedEventAttributes>,
    ),
    WorkflowExecutionCanceledEventAttributes(Box<WorkflowExecutionCanceledEventAttributes>),
    CancelTimerFailedEventAttributes(Box<CancelTimerFailedEventAttributes>),
    MarkerRecordedEventAttributes(Box<MarkerRecordedEventAttributes>),
    WorkflowExecutionSignaledEventAttributes(Box<WorkflowExecutionSignaledEventAttributes>),
    WorkflowExecutionTerminatedEventAttributes(Box<WorkflowExecutionTerminatedEventAttributes>),
    SignalExternalWorkflowExecutionInitiatedEventAttributes(
        Box<SignalExternalWorkflowExecutionInitiatedEventAttributes>,
    ),
    StartChildWorkflowExecutionInitiatedEventAttributes(
        Box<StartChildWorkflowExecutionInitiatedEventAttributes>,
    ),
    StartChildWorkflowExecutionFailedEventAttributes(
        Box<StartChildWorkflowExecutionFailedEventAttributes>,
    ),
    ChildWorkflowExecutionStartedEventAttributes(Box<ChildWorkflowExecutionStartedEventAttributes>),
    ChildWorkflowExecutionCompletedEventAttributes(
        Box<ChildWorkflowExecutionCompletedEventAttributes>,
    ),
    ChildWorkflowExecutionFailedEventAttributes(Box<ChildWorkflowExecutionFailedEventAttributes>),
    ChildWorkflowExecutionCanceledEventAttributes(
        Box<ChildWorkflowExecutionCanceledEventAttributes>,
    ),
    ChildWorkflowExecutionTimedOutEventAttributes(
        Box<ChildWorkflowExecutionTimedOutEventAttributes>,
    ),
    ChildWorkflowExecutionTerminatedEventAttributes(
        Box<ChildWorkflowExecutionTerminatedEventAttributes>,
    ),
    SignalExternalWorkflowExecutionFailedEventAttributes(
        Box<SignalExternalWorkflowExecutionFailedEventAttributes>,
    ),
    ExternalWorkflowExecutionSignaledEventAttributes(
        Box<ExternalWorkflowExecutionSignaledEventAttributes>,
    ),
    RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(
        Box<RequestCancelExternalWorkflowExecutionInitiatedEventAttributes>,
    ),
    RequestCancelExternalWorkflowExecutionFailedEventAttributes(
        Box<RequestCancelExternalWorkflowExecutionFailedEventAttributes>,
    ),
    ExternalWorkflowExecutionCancelRequestedEventAttributes(
        Box<ExternalWorkflowExecutionCancelRequestedEventAttributes>,
    ),
    TimerCanceledEventAttributes(Box<TimerCanceledEventAttributes>),
    UpsertWorkflowSearchAttributesEventAttributes(
        Box<UpsertWorkflowSearchAttributesEventAttributes>,
    ),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum DecisionTaskFailedCause {
    UnhandledDecision = 0,
    BadScheduleActivityAttributes = 1,
    BadRequestCancelActivityAttributes = 2,
    BadStartTimerAttributes = 3,
    BadCancelTimerAttributes = 4,
    BadRecordMarkerAttributes = 5,
    BadCompleteWorkflowExecutionAttributes = 6,
    BadFailWorkflowExecutionAttributes = 7,
    BadCancelWorkflowExecutionAttributes = 8,
    BadRequestCancelExternalWorkflowExecutionAttributes = 9,
    BadContinueAsNewWorkflowExecutionAttributes = 10,
    StartTimerDuplicateId = 11,
    ResetStickyTasklist = 12,
    WorkflowWorkerUnhandledFailure = 13,
    BadSignalExternalWorkflowExecutionAttributes = 14,
    BadStartChildWorkflowExecutionAttributes = 15,
    ForceCloseDecision = 16,
    FailoverCloseDecision = 17,
    BadSignalWorkflowExecutionAttributes = 18,
    BadRequestCancelWorkflowExecutionAttributes = 19,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionStartedEventAttributes {
    pub workflow_type: Option<WorkflowType>,
    pub parent_workflow_execution: Option<WorkflowExecution>,
    pub task_list: Option<TaskList>,
    pub input: Vec<u8>,
    pub execution_start_to_close_timeout_seconds: i32,
    pub task_start_to_close_timeout_seconds: i32,
    pub identity: String,
    pub continued_execution_run_id: Option<String>,
    pub initiator: Option<ContinueAsNewInitiator>,
    pub continued_failure_details: Option<Vec<u8>>,
    pub last_completion_result: Option<Vec<u8>>,
    pub parent_workflow_domain: Option<String>,
    pub original_execution_run_id: Option<String>,
    pub first_execution_run_id: Option<String>,
    pub retry_policy: Option<RetryPolicy>,
    pub attempt: i32,
    pub expiration_timestamp: Option<i64>,
    pub cron_schedule: Option<String>,
    pub first_decision_task_backoff_seconds: i32,
    pub memo: Option<Memo>,
    pub search_attributes: Option<SearchAttributes>,
    /// Propagation header carried from `StartWorkflowExecutionRequest.header`
    /// (Thrift `WorkflowExecutionStartedEventAttributes.header`). The worker
    /// extracts it through the configured `ContextPropagator`s to seed the
    /// workflow's propagation context.
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionCompletedEventAttributes {
    pub result: Option<Vec<u8>>,
    pub decision_task_completed_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionFailedEventAttributes {
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
    pub decision_task_completed_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionTimedOutEventAttributes {
    pub timeout_type: Option<TimeoutType>,
}

/// Attributes of a `WorkflowExecutionContinuedAsNew` close event.
///
/// The client follows the `new_execution_run_id` when resolving a workflow
/// result so that continue-as-new / cron / retry chains are transparently
/// walked to their terminal run. Mirrors Go's
/// `WorkflowExecutionContinuedAsNewEventAttributes`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionContinuedAsNewEventAttributes {
    pub new_execution_run_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionTaskScheduledEventAttributes {
    pub task_list: Option<TaskList>,
    pub start_to_close_timeout_seconds: i32,
    pub attempt: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionTaskStartedEventAttributes {
    pub scheduled_event_id: i64,
    pub identity: String,
    pub request_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionTaskCompletedEventAttributes {
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub identity: String,
    pub binary_checksum: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskScheduledEventAttributes {
    pub activity_id: String,
    pub activity_type: Option<ActivityType>,
    pub task_list: Option<TaskList>,
    pub input: Option<Vec<u8>>,
    pub schedule_to_close_timeout_seconds: Option<i32>,
    pub schedule_to_start_timeout_seconds: Option<i32>,
    pub start_to_close_timeout_seconds: Option<i32>,
    pub heartbeat_timeout_seconds: Option<i32>,
    pub decision_task_completed_event_id: i64,
    pub retry_policy: Option<RetryPolicy>,
    /// Propagation header recorded from the scheduling decision's `header`
    /// (Thrift `ActivityTaskScheduledEventAttributes.header`); the server copies
    /// it onto `PollForActivityTaskResponse.header` for the activity worker.
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskStartedEventAttributes {
    pub scheduled_event_id: i64,
    pub identity: String,
    pub request_id: String,
    pub attempt: i32,
    pub last_failure_details: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskCompletedEventAttributes {
    pub result: Option<Vec<u8>>,
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskFailedEventAttributes {
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskTimedOutEventAttributes {
    pub details: Option<Vec<u8>>,
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub timeout_type: TimeoutType,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskCancelRequestedEventAttributes {
    pub activity_id: String,
    pub decision_task_completed_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActivityTaskCanceledEventAttributes {
    pub details: Option<Vec<u8>>,
    pub latest_cancel_requested_event_id: i64,
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimerStartedEventAttributes {
    pub timer_id: String,
    pub start_to_fire_timeout_seconds: i64,
    pub decision_task_completed_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimerFiredEventAttributes {
    pub timer_id: String,
    pub started_event_id: i64,
}

/// Attributes of a `WorkflowExecutionCancelRequested` event.
///
/// Mirrors Thrift's `WorkflowExecutionCancelRequestedEventAttributes`
/// (`cause`, `externalInitiatedEventId`, `externalWorkflowExecution`,
/// `identity`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionCancelRequestedEventAttributes {
    pub cause: Option<String>,
    /// Id of the `RequestCancelExternalWorkflowExecutionInitiated` event in
    /// the *initiating* (external) workflow's history, when the cancel was
    /// requested by another workflow. Mirrors Thrift's
    /// `externalInitiatedEventId` (an event id, not an execution). `0` when
    /// the cancel came from a direct client/CLI request.
    pub external_initiated_event_id: i64,
    /// The external workflow execution that requested the cancel, if any.
    /// Mirrors Thrift's `externalWorkflowExecution`.
    pub external_workflow_execution: Option<WorkflowExecution>,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionCanceledEventAttributes {
    pub details: Option<Vec<u8>>,
    pub decision_task_completed_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MarkerRecordedEventAttributes {
    pub marker_name: String,
    pub details: Option<Vec<u8>>,
    pub decision_task_completed_event_id: i64,
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionSignaledEventAttributes {
    pub signal_name: String,
    pub input: Option<Vec<u8>>,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StartChildWorkflowExecutionInitiatedEventAttributes {
    pub domain: String,
    pub workflow_id: String,
    pub workflow_type: Option<WorkflowType>,
    pub task_list: Option<TaskList>,
    pub input: Option<Vec<u8>>,
    pub execution_start_to_close_timeout_seconds: i32,
    pub task_start_to_close_timeout_seconds: i32,
    pub decision_task_completed_event_id: i64,
    pub workflow_id_reuse_policy: Option<WorkflowIdReusePolicy>,
    pub retry_policy: Option<RetryPolicy>,
    pub cron_schedule: Option<String>,
    pub header: Option<Header>,
    pub parent_close_policy: Option<ParentClosePolicy>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on worker-generated ids (#146).
    pub control: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionStartedEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub initiated_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionCompletedEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub result: Option<Vec<u8>>,
    pub initiated_event_id: i64,
    pub started_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionFailedEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
    pub initiated_event_id: i64,
    pub started_event_id: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum ContinueAsNewInitiator {
    Decider = 0,
    Retry = 1,
    CronSchedule = 2,
    Workflow = 3,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum TimeoutType {
    /// The default mirrors the Thrift zero value (`START_TO_CLOSE = 0`); it
    /// exists so event-attribute mirrors that carry a bare `TimeoutType` can
    /// derive `Default` for test construction.
    #[default]
    StartToClose = 0,
    ScheduleToStart = 1,
    ScheduleToClose = 2,
    Heartbeat = 3,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetryPolicy {
    pub initial_interval_in_seconds: i32,
    pub backoff_coefficient: f64,
    pub maximum_interval_in_seconds: i32,
    pub maximum_attempts: i32,
    pub non_retryable_error_types: Vec<String>,
    pub expiration_interval_in_seconds: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Header {
    pub fields: std::collections::HashMap<String, Vec<u8>>,
}

/// Workflow ID reuse policy
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum WorkflowIdReusePolicy {
    AllowDuplicateFailedOnly = 0,
    AllowDuplicate = 1,
    RejectDuplicate = 2,
    TerminateIfRunning = 3,
}

/// Parent close policy for child workflows
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum ParentClosePolicy {
    Terminate = 0,
    RequestCancel = 1,
    Abandon = 2,
}

/// Query consistency level for workflow queries
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum QueryConsistencyLevel {
    Eventual = 0,
    Strong = 1,
}

/// Query reject condition
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum QueryRejectCondition {
    NotOpen = 1,
    NotCompletedCleanly = 2,
}

/// Decision types for decision tasks
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum DecisionType {
    ScheduleActivityTask = 0,
    RequestCancelActivityTask = 1,
    StartTimer = 2,
    CompleteWorkflowExecution = 3,
    FailWorkflowExecution = 4,
    CancelTimer = 5,
    CancelWorkflowExecution = 6,
    RequestCancelExternalWorkflowExecution = 7,
    RecordMarker = 8,
    ContinueAsNewWorkflowExecution = 9,
    StartChildWorkflowExecution = 10,
    SignalExternalWorkflowExecution = 11,
    UpsertWorkflowSearchAttributes = 12,
}

/// A decision to be made by the workflow
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    pub decision_type: DecisionType,
    pub attributes: Option<DecisionAttributes>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DecisionAttributes {
    ScheduleActivityTaskDecisionAttributes(Box<ScheduleActivityTaskDecisionAttributes>),
    RequestCancelActivityTaskDecisionAttributes(Box<RequestCancelActivityTaskDecisionAttributes>),
    StartTimerDecisionAttributes(Box<StartTimerDecisionAttributes>),
    CompleteWorkflowExecutionDecisionAttributes(Box<CompleteWorkflowExecutionDecisionAttributes>),
    FailWorkflowExecutionDecisionAttributes(Box<FailWorkflowExecutionDecisionAttributes>),
    CancelTimerDecisionAttributes(Box<CancelTimerDecisionAttributes>),
    CancelWorkflowExecutionDecisionAttributes(Box<CancelWorkflowExecutionDecisionAttributes>),
    RequestCancelExternalWorkflowExecutionDecisionAttributes(
        Box<RequestCancelExternalWorkflowExecutionDecisionAttributes>,
    ),
    RecordMarkerDecisionAttributes(Box<RecordMarkerDecisionAttributes>),
    ContinueAsNewWorkflowExecutionDecisionAttributes(
        Box<ContinueAsNewWorkflowExecutionDecisionAttributes>,
    ),
    StartChildWorkflowExecutionDecisionAttributes(
        Box<StartChildWorkflowExecutionDecisionAttributes>,
    ),
    SignalExternalWorkflowExecutionDecisionAttributes(
        Box<SignalExternalWorkflowExecutionDecisionAttributes>,
    ),
    UpsertWorkflowSearchAttributesDecisionAttributes(
        Box<UpsertWorkflowSearchAttributesDecisionAttributes>,
    ),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScheduleActivityTaskDecisionAttributes {
    pub activity_id: String,
    pub activity_type: Option<ActivityType>,
    pub task_list: Option<TaskList>,
    pub input: Option<Vec<u8>>,
    pub schedule_to_close_timeout_seconds: Option<i32>,
    pub schedule_to_start_timeout_seconds: Option<i32>,
    pub start_to_close_timeout_seconds: Option<i32>,
    pub heartbeat_timeout_seconds: Option<i32>,
    pub retry_policy: Option<RetryPolicy>,
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StartTimerDecisionAttributes {
    pub timer_id: String,
    pub start_to_fire_timeout_seconds: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CompleteWorkflowExecutionDecisionAttributes {
    pub result: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FailWorkflowExecutionDecisionAttributes {
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CancelTimerDecisionAttributes {
    pub timer_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestCancelActivityTaskDecisionAttributes {
    pub activity_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CancelWorkflowExecutionDecisionAttributes {
    pub details: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestCancelExternalWorkflowExecutionDecisionAttributes {
    pub domain: String,
    pub workflow_execution: Option<WorkflowExecution>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String` (it only ever
    /// generates UTF-8 ids such as `"sig-0"`) and converts it to bytes at
    /// the wire boundary.
    pub control: Option<String>,
    pub child_workflow_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordMarkerDecisionAttributes {
    pub marker_name: String,
    pub details: Option<Vec<u8>>,
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContinueAsNewWorkflowExecutionDecisionAttributes {
    pub workflow_type: Option<WorkflowType>,
    pub task_list: Option<TaskList>,
    pub input: Option<Vec<u8>>,
    pub execution_start_to_close_timeout_seconds: Option<i32>,
    pub task_start_to_close_timeout_seconds: Option<i32>,
    pub backoff_start_interval_in_seconds: Option<i32>,
    pub retry_policy: Option<RetryPolicy>,
    pub initiator: Option<ContinueAsNewInitiator>,
    pub failure_details: Option<Vec<u8>>,
    pub last_completion_result: Option<Vec<u8>>,
    pub cron_schedule: Option<String>,
    pub memo: Option<Memo>,
    pub search_attributes: Option<SearchAttributes>,
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StartChildWorkflowExecutionDecisionAttributes {
    pub domain: String,
    pub workflow_id: String,
    pub workflow_type: Option<WorkflowType>,
    pub task_list: Option<TaskList>,
    pub input: Option<Vec<u8>>,
    pub execution_start_to_close_timeout_seconds: Option<i32>,
    pub task_start_to_close_timeout_seconds: Option<i32>,
    pub parent_close_policy: Option<ParentClosePolicy>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String` (it only ever
    /// generates UTF-8 ids such as `"sig-0"`) and converts it to bytes at
    /// the wire boundary.
    pub control: Option<String>,
    pub decision_task_completed_event_id: i64,
    pub workflow_id_reuse_policy: Option<WorkflowIdReusePolicy>,
    pub retry_policy: Option<RetryPolicy>,
    pub cron_schedule: Option<String>,
    pub memo: Option<Memo>,
    pub search_attributes: Option<SearchAttributes>,
    pub header: Option<Header>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalExternalWorkflowExecutionDecisionAttributes {
    pub domain: String,
    pub workflow_execution: Option<WorkflowExecution>,
    pub signal_name: String,
    pub input: Option<Vec<u8>>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String` (it only ever
    /// generates UTF-8 ids such as `"sig-0"`) and converts it to bytes at
    /// the wire boundary.
    pub control: Option<String>,
    pub child_workflow_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsertWorkflowSearchAttributesDecisionAttributes {
    pub search_attributes: Option<SearchAttributes>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UpsertWorkflowSearchAttributesEventAttributes {
    pub decision_task_completed_event_id: i64,
    pub search_attributes: Option<SearchAttributes>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memo {
    pub fields: std::collections::HashMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchAttributes {
    pub indexed_fields: std::collections::HashMap<String, Vec<u8>>,
}

/// History of a workflow execution
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct History {
    pub events: Vec<HistoryEvent>,
}

/// History branch token
pub type HistoryBranch = Vec<u8>;

/// Event filter type for history queries
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(i32)]
pub enum HistoryEventFilterType {
    AllEvent = 0,
    CloseEvent = 1,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TimerCanceledEventAttributes {
    pub timer_id: String,
    pub started_event_id: i64,
    pub decision_task_completed_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalExternalWorkflowExecutionInitiatedEventAttributes {
    pub workflow_id: String,
    pub run_id: Option<String>,
    pub signal_name: String,
    pub input: Option<Vec<u8>>,
    pub decision_task_completed_event_id: i64,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on ids like `"sig-0"` and control-based
    /// replay correlation matches (#146).
    pub control: Option<String>,
    pub child_workflow_only: bool,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SignalExternalWorkflowExecutionFailedEventAttributes {
    pub cause: Option<String>, // SignalExternalWorkflowExecutionFailedCause
    pub decision_task_completed_event_id: i64,
    pub initiated_event_id: i64,
    pub workflow_execution: Option<WorkflowExecution>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on worker-generated ids (#146, #155).
    pub control: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalWorkflowExecutionSignaledEventAttributes {
    pub initiated_event_id: i64,
    pub domain: Option<String>,
    pub workflow_execution: Option<WorkflowExecution>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on worker-generated ids (#146).
    pub control: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestCancelExternalWorkflowExecutionInitiatedEventAttributes {
    pub decision_task_completed_event_id: i64,
    pub domain: Option<String>,
    pub workflow_execution: Option<WorkflowExecution>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on ids like `"cancel-0"` and control-based
    /// replay correlation matches (#146).
    pub control: Option<String>,
    pub child_workflow_only: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestCancelExternalWorkflowExecutionFailedEventAttributes {
    pub cause: Option<String>, // CancelExternalWorkflowExecutionFailedCause
    pub decision_task_completed_event_id: i64,
    pub initiated_event_id: i64,
    pub workflow_execution: Option<WorkflowExecution>,
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on worker-generated ids (#146, #155).
    pub control: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExternalWorkflowExecutionCancelRequestedEventAttributes {
    pub initiated_event_id: i64,
    pub domain: Option<String>,
    pub workflow_execution: Option<WorkflowExecution>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionTimedOutEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub timeout_type: TimeoutType,
    pub initiated_event_id: i64,
    pub started_event_id: i64,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionCanceledEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub details: Option<Vec<u8>>,
    pub initiated_event_id: i64,
    pub started_event_id: i64,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ChildWorkflowExecutionTerminatedEventAttributes {
    pub workflow_execution: Option<WorkflowExecution>,
    pub workflow_type: Option<WorkflowType>,
    pub initiated_event_id: i64,
    pub started_event_id: i64,
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionTaskTimedOutEventAttributes {
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub timeout_type: TimeoutType,
    pub base_run_id: Option<String>,
    pub new_run_id: Option<String>,
    pub fork_event_version: i64,
    pub reason: Option<String>,
    pub cause: Option<String>, // DecisionTaskTimedOutCause
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DecisionTaskFailedEventAttributes {
    pub scheduled_event_id: i64,
    pub started_event_id: i64,
    pub cause: Option<String>, // DecisionTaskFailedCause
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
    pub identity: String,
    pub base_run_id: Option<String>,
    pub new_run_id: Option<String>,
    pub fork_event_version: i64,
    pub binary_checksum: String,
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RequestCancelActivityTaskFailedEventAttributes {
    pub activity_id: String,
    pub cause: Option<String>,
    pub decision_task_completed_event_id: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CancelTimerFailedEventAttributes {
    pub timer_id: String,
    pub cause: Option<String>,
    pub decision_task_completed_event_id: i64,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkflowExecutionTerminatedEventAttributes {
    pub reason: Option<String>,
    pub details: Option<Vec<u8>>,
    pub identity: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StartChildWorkflowExecutionFailedEventAttributes {
    pub domain: String,
    pub workflow_id: String,
    pub workflow_type: Option<WorkflowType>,
    pub cause: Option<String>, // ChildWorkflowExecutionFailedCause
    /// Opaque correlation token, modeled as `binary` in Thrift and `bytes`
    /// in the api-v1 proto. This client keeps it as a `String`: the gRPC
    /// path decodes the wire bytes as UTF-8 (lossily), and the CLI-JSON
    /// history loader base64-decodes the CLI's form, keeping the decoded
    /// string when it is valid UTF-8 (and the raw CLI string otherwise) so
    /// both ingestion paths agree on worker-generated ids (#146, #155).
    pub control: Option<String>,
    pub initiated_event_id: i64,
    pub decision_task_completed_event_id: i64,
}
