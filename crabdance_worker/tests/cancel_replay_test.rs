//! Round-trip replay of a cancelled workflow (ADR 0004).
//!
//! A workflow that awaits an activity, has the activity cancelled by a
//! `WorkflowExecutionCancelRequested`, and then propagates the cancelled error
//! closes with `CancelWorkflowExecution`. This test replays a full history that
//! ends in `WorkflowExecutionCanceled` through the offline replayer and asserts
//! the replay verifies clean — i.e. the `CancelWorkflowExecution` ↔
//! `WorkflowExecutionCanceled` round-trip holds and no cancel decision already
//! in history is re-emitted.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crabdance_proto::shared::{
    ActivityTaskCancelRequestedEventAttributes, ActivityTaskCanceledEventAttributes,
    ActivityTaskCompletedEventAttributes, ActivityTaskScheduledEventAttributes,
    ActivityTaskStartedEventAttributes, ActivityType, DecisionTaskCompletedEventAttributes,
    DecisionTaskScheduledEventAttributes, DecisionTaskStartedEventAttributes, EventAttributes,
    EventType, HistoryEvent, TaskList, TaskListKind, WorkflowExecutionCanceledEventAttributes,
    WorkflowExecutionCompletedEventAttributes, WorkflowExecutionStartedEventAttributes,
    WorkflowType,
};
use crabdance_worker::registry::{Registry, Workflow, WorkflowError, WorkflowRegistry};
use crabdance_worker::replayer::WorkflowReplayer;

const WORKFLOW_TYPE: &str = "CancelledActivityWorkflow";

/// Awaits a plain activity and propagates its outcome with `?`. When the
/// workflow is cancelled while the activity is in flight, the root scope cancels
/// the activity, its future resolves cancelled, and the `?` propagates the
/// cancelled error — so the run closes with `CancelWorkflowExecution`.
#[derive(Clone)]
struct CancelledActivityWorkflow;

impl Workflow for CancelledActivityWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let out = ctx
                .execute_activity(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions::default(),
                )
                .await?;
            Ok(out)
        })
    }
}

fn event(
    event_id: i64,
    event_type: EventType,
    ts: i64,
    attrs: Option<EventAttributes>,
) -> HistoryEvent {
    HistoryEvent {
        event_id,
        event_type,
        attributes: attrs,
        timestamp: ts,
        version: 0,
        task_id: 0,
    }
}

fn task_list() -> TaskList {
    TaskList {
        name: "test-list".to_string(),
        kind: TaskListKind::Normal,
    }
}

/// A full recorded history for a cancelled workflow:
/// task 1 schedules and starts the activity; a cancel request lands; task 2
/// cancels the activity (`RequestCancelActivityTask` -> `ActivityTaskCanceled`);
/// task 3 closes the workflow with `WorkflowExecutionCanceled`.
fn cancelled_history() -> Vec<HistoryEvent> {
    let t1 = 2_000_000_000_000i64;
    let t2 = 3_000_000_000_000i64;
    let t3 = 4_000_000_000_000i64;

    vec![
        event(
            1,
            EventType::WorkflowExecutionStarted,
            t1,
            Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: WORKFLOW_TYPE.to_string(),
                    }),
                    task_list: Some(task_list()),
                    execution_start_to_close_timeout_seconds: 10,
                    task_start_to_close_timeout_seconds: 10,
                    identity: "test-identity".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            2,
            EventType::DecisionTaskScheduled,
            t1,
            Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(DecisionTaskScheduledEventAttributes {
                    task_list: Some(task_list()),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                }),
            )),
        ),
        event(
            3,
            EventType::DecisionTaskStarted,
            t1,
            Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(DecisionTaskStartedEventAttributes {
                    scheduled_event_id: 2,
                    ..Default::default()
                }),
            )),
        ),
        event(
            4,
            EventType::DecisionTaskCompleted,
            t1,
            Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(DecisionTaskCompletedEventAttributes {
                    scheduled_event_id: 2,
                    started_event_id: 3,
                    binary_checksum: "checksum".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            5,
            EventType::ActivityTaskScheduled,
            t1,
            Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "0".to_string(),
                    activity_type: Some(ActivityType {
                        name: "slow_activity".to_string(),
                    }),
                    task_list: Some(task_list()),
                    decision_task_completed_event_id: 4,
                    ..Default::default()
                }),
            )),
        ),
        event(
            6,
            EventType::ActivityTaskStarted,
            t1,
            Some(EventAttributes::ActivityTaskStartedEventAttributes(
                Box::new(ActivityTaskStartedEventAttributes {
                    scheduled_event_id: 5,
                    ..Default::default()
                }),
            )),
        ),
        event(7, EventType::WorkflowExecutionCancelRequested, t2, None),
        event(
            8,
            EventType::DecisionTaskScheduled,
            t2,
            Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(DecisionTaskScheduledEventAttributes {
                    task_list: Some(task_list()),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                }),
            )),
        ),
        event(
            9,
            EventType::DecisionTaskStarted,
            t2,
            Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(DecisionTaskStartedEventAttributes {
                    scheduled_event_id: 8,
                    ..Default::default()
                }),
            )),
        ),
        event(
            10,
            EventType::DecisionTaskCompleted,
            t2,
            Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(DecisionTaskCompletedEventAttributes {
                    scheduled_event_id: 8,
                    started_event_id: 9,
                    binary_checksum: "checksum".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            11,
            EventType::ActivityTaskCancelRequested,
            t2,
            Some(EventAttributes::ActivityTaskCancelRequestedEventAttributes(
                Box::new(ActivityTaskCancelRequestedEventAttributes {
                    activity_id: "0".to_string(),
                    decision_task_completed_event_id: 10,
                }),
            )),
        ),
        event(
            12,
            EventType::ActivityTaskCanceled,
            t2,
            Some(EventAttributes::ActivityTaskCanceledEventAttributes(
                Box::new(ActivityTaskCanceledEventAttributes {
                    latest_cancel_requested_event_id: 11,
                    scheduled_event_id: 5,
                    started_event_id: 6,
                    ..Default::default()
                }),
            )),
        ),
        event(
            13,
            EventType::DecisionTaskScheduled,
            t3,
            Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(DecisionTaskScheduledEventAttributes {
                    task_list: Some(task_list()),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                }),
            )),
        ),
        event(
            14,
            EventType::DecisionTaskStarted,
            t3,
            Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(DecisionTaskStartedEventAttributes {
                    scheduled_event_id: 13,
                    ..Default::default()
                }),
            )),
        ),
        event(
            15,
            EventType::DecisionTaskCompleted,
            t3,
            Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(DecisionTaskCompletedEventAttributes {
                    scheduled_event_id: 13,
                    started_event_id: 14,
                    binary_checksum: "checksum".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            16,
            EventType::WorkflowExecutionCanceled,
            t3,
            Some(EventAttributes::WorkflowExecutionCanceledEventAttributes(
                Box::new(WorkflowExecutionCanceledEventAttributes {
                    details: None,
                    decision_task_completed_event_id: 15,
                    identity: "test-identity".to_string(),
                }),
            )),
        ),
    ]
}

#[tokio::test]
async fn test_cancelled_workflow_history_replays_clean() {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(WORKFLOW_TYPE, Box::new(CancelledActivityWorkflow));
    let replayer = WorkflowReplayer::new(registry);

    let report = replayer
        .replay_history("wf-cancel", "run-1", cancelled_history())
        .await;

    assert_eq!(report.workflow_type, WORKFLOW_TYPE);
    assert!(
        report.is_deterministic(),
        "a history closing in WorkflowExecutionCanceled must replay clean \
         (CancelWorkflowExecution round-trips): {:?}",
        report.outcome
    );
}

// ---------------------------------------------------------------------------
// Post-cancel completed-result replay (issue #181).
//
// A slow activity *completes* (with a payload) at an event id after the
// `WorkflowExecutionCancelRequested`. The workflow swallows the cancel — it runs
// the activity in a disconnected scope, which has no inbound cancel edge from the
// root, so the workflow-level cancellation never reaches it — and returns the
// activity's result, closing with `CompleteWorkflowExecution`.
//
// This exercises `CancelGate::blocks_result` end-to-end: the recorded completion
// post-dates the cancel request, so it is *held back* until the cancellation is
// delivered at the quiesce point, then *released* and consumed. A re-execution
// can therefore never observe the post-cancel result before observing the
// cancellation itself, and — crucially — no `RequestCancelActivity` decision is
// emitted (the activity is disconnected), so the history replays clean.
// ---------------------------------------------------------------------------

const SWALLOW_WORKFLOW_TYPE: &str = "SwallowedCancelActivityWorkflow";

/// The activity result recorded in history and returned by the workflow.
const SWALLOW_RESULT: &[u8] = b"done";

/// Runs the activity in a disconnected scope so the workflow-level cancellation
/// does not cascade into it, then returns its (post-cancel) result unchanged —
/// swallowing the cancel and completing normally.
#[derive(Clone)]
struct SwallowedCancelActivityWorkflow;

impl Workflow for SwallowedCancelActivityWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let cleanup = ctx.new_disconnected_scope();
            let out = cleanup
                .execute_activity(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions::default(),
                )
                .await?;
            Ok(out)
        })
    }
}

/// A full recorded history where the activity completes *after* the cancel
/// request: task 1 schedules and starts the activity; a cancel request lands
/// (event 7); the activity then completes with a payload (event 8, post-cancel);
/// task 2 closes the workflow with `WorkflowExecutionCompleted` carrying that
/// payload.
fn swallowed_cancel_history() -> Vec<HistoryEvent> {
    let t1 = 2_000_000_000_000i64;
    let t2 = 3_000_000_000_000i64;

    vec![
        event(
            1,
            EventType::WorkflowExecutionStarted,
            t1,
            Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: SWALLOW_WORKFLOW_TYPE.to_string(),
                    }),
                    task_list: Some(task_list()),
                    execution_start_to_close_timeout_seconds: 10,
                    task_start_to_close_timeout_seconds: 10,
                    identity: "test-identity".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            2,
            EventType::DecisionTaskScheduled,
            t1,
            Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(DecisionTaskScheduledEventAttributes {
                    task_list: Some(task_list()),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                }),
            )),
        ),
        event(
            3,
            EventType::DecisionTaskStarted,
            t1,
            Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(DecisionTaskStartedEventAttributes {
                    scheduled_event_id: 2,
                    ..Default::default()
                }),
            )),
        ),
        event(
            4,
            EventType::DecisionTaskCompleted,
            t1,
            Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(DecisionTaskCompletedEventAttributes {
                    scheduled_event_id: 2,
                    started_event_id: 3,
                    binary_checksum: "checksum".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        event(
            5,
            EventType::ActivityTaskScheduled,
            t1,
            Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "0".to_string(),
                    activity_type: Some(ActivityType {
                        name: "slow_activity".to_string(),
                    }),
                    task_list: Some(task_list()),
                    decision_task_completed_event_id: 4,
                    ..Default::default()
                }),
            )),
        ),
        event(
            6,
            EventType::ActivityTaskStarted,
            t1,
            Some(EventAttributes::ActivityTaskStartedEventAttributes(
                Box::new(ActivityTaskStartedEventAttributes {
                    scheduled_event_id: 5,
                    ..Default::default()
                }),
            )),
        ),
        // The cancel request lands while the activity is still in flight...
        event(7, EventType::WorkflowExecutionCancelRequested, t2, None),
        // ...then the activity completes with a payload — a result recorded
        // *after* the cancel request (event 8 > event 7).
        event(
            8,
            EventType::ActivityTaskCompleted,
            t2,
            Some(EventAttributes::ActivityTaskCompletedEventAttributes(
                Box::new(ActivityTaskCompletedEventAttributes {
                    result: Some(SWALLOW_RESULT.to_vec()),
                    scheduled_event_id: 5,
                    started_event_id: 6,
                    identity: "test-identity".to_string(),
                }),
            )),
        ),
        event(
            9,
            EventType::DecisionTaskScheduled,
            t2,
            Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(DecisionTaskScheduledEventAttributes {
                    task_list: Some(task_list()),
                    start_to_close_timeout_seconds: 10,
                    ..Default::default()
                }),
            )),
        ),
        event(
            10,
            EventType::DecisionTaskStarted,
            t2,
            Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(DecisionTaskStartedEventAttributes {
                    scheduled_event_id: 9,
                    ..Default::default()
                }),
            )),
        ),
        event(
            11,
            EventType::DecisionTaskCompleted,
            t2,
            Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(DecisionTaskCompletedEventAttributes {
                    scheduled_event_id: 9,
                    started_event_id: 10,
                    binary_checksum: "checksum".to_string(),
                    ..Default::default()
                }),
            )),
        ),
        // The workflow swallowed the cancel and returned the activity's result.
        event(
            12,
            EventType::WorkflowExecutionCompleted,
            t2,
            Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(
                Box::new(WorkflowExecutionCompletedEventAttributes {
                    result: Some(SWALLOW_RESULT.to_vec()),
                    decision_task_completed_event_id: 11,
                }),
            )),
        ),
    ]
}

#[tokio::test]
async fn test_post_cancel_completed_result_replays_clean() {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(
        SWALLOW_WORKFLOW_TYPE,
        Box::new(SwallowedCancelActivityWorkflow),
    );
    let replayer = WorkflowReplayer::new(registry);

    let report = replayer
        .replay_history("wf-swallow", "run-1", swallowed_cancel_history())
        .await;

    assert_eq!(report.workflow_type, SWALLOW_WORKFLOW_TYPE);
    // The activity completion post-dates the cancel request, so it is held back
    // until the cancellation is delivered at the quiesce point and then released.
    // If the gate served it early (before observing the cancel) or the cascade
    // emitted a spurious RequestCancelActivity, the decision stream would diverge
    // from this history and the replay would be flagged non-deterministic.
    assert!(
        report.is_deterministic(),
        "a post-cancel activity completion, swallowed and returned, must replay clean \
         (held back then released): {:?}",
        report.outcome
    );
}
