//! Replay determinism for `workflow_select!` (ADR 0005, issue #65).
//!
//! A workflow races two activities with `workflow_select!` and schedules a
//! follow-up activity named after the winner. The recorded history has *both*
//! activities completing inside the same decision batch — the situation where
//! bare `tokio::select!` would pick a random winner — with the *second-listed*
//! activity's completion recorded first (reordered arrival). Because
//! `workflow_select!` forces `biased;`, the first listed branch must win on
//! every re-execution, so the replayed decisions match the recorded
//! `after_racer_a` follow-up and the replay verifies clean. A variant history
//! with the completions in the other order must replay to the same winner.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crabdance_proto::shared::{
    ActivityTaskCompletedEventAttributes, ActivityTaskScheduledEventAttributes,
    ActivityTaskStartedEventAttributes, ActivityType, DecisionTaskCompletedEventAttributes,
    DecisionTaskScheduledEventAttributes, DecisionTaskStartedEventAttributes, EventAttributes,
    EventType, HistoryEvent, TaskList, TaskListKind, WorkflowExecutionCompletedEventAttributes,
    WorkflowExecutionStartedEventAttributes, WorkflowType,
};
use crabdance_worker::registry::{Registry, Workflow, WorkflowError, WorkflowRegistry};
use crabdance_worker::replayer::WorkflowReplayer;
use crabdance_workflow::workflow_select;

const WORKFLOW_TYPE: &str = "SelectRaceWorkflow";

/// Races `racer_a` (listed first) against `racer_b`, then schedules a follow-up
/// activity named after the winning branch. With both results ready in one
/// pump pass, `workflow_select!`'s forced `biased;` makes `racer_a` win.
#[derive(Clone)]
struct SelectRaceWorkflow;

impl Workflow for SelectRaceWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let racer_a =
                ctx.execute_activity("racer_a", None, crabdance_core::ActivityOptions::default());
            let racer_b =
                ctx.execute_activity("racer_b", None, crabdance_core::ActivityOptions::default());

            let winner = workflow_select! {
                r = racer_a => {
                    let _ = r?;
                    "after_racer_a"
                }
                r = racer_b => {
                    let _ = r?;
                    "after_racer_b"
                }
            };

            let out = ctx
                .execute_activity(winner, None, crabdance_core::ActivityOptions::default())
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

fn decision_task(events: &mut Vec<HistoryEvent>, ts: i64) -> i64 {
    let scheduled_id = events.last().map(|e| e.event_id).unwrap_or(0) + 1;
    events.push(event(
        scheduled_id,
        EventType::DecisionTaskScheduled,
        ts,
        Some(EventAttributes::DecisionTaskScheduledEventAttributes(
            Box::new(DecisionTaskScheduledEventAttributes {
                task_list: Some(task_list()),
                start_to_close_timeout_seconds: 10,
                ..Default::default()
            }),
        )),
    ));
    events.push(event(
        scheduled_id + 1,
        EventType::DecisionTaskStarted,
        ts,
        Some(EventAttributes::DecisionTaskStartedEventAttributes(
            Box::new(DecisionTaskStartedEventAttributes {
                scheduled_event_id: scheduled_id,
                ..Default::default()
            }),
        )),
    ));
    events.push(event(
        scheduled_id + 2,
        EventType::DecisionTaskCompleted,
        ts,
        Some(EventAttributes::DecisionTaskCompletedEventAttributes(
            Box::new(DecisionTaskCompletedEventAttributes {
                scheduled_event_id: scheduled_id,
                started_event_id: scheduled_id + 1,
                binary_checksum: "checksum".to_string(),
                ..Default::default()
            }),
        )),
    ));
    // The DecisionTaskCompleted event id, referenced by scheduled decisions.
    scheduled_id + 2
}

fn activity_scheduled(
    events: &mut Vec<HistoryEvent>,
    ts: i64,
    activity_id: &str,
    activity_type: &str,
    dtc_id: i64,
) -> i64 {
    let id = events.last().map(|e| e.event_id).unwrap_or(0) + 1;
    events.push(event(
        id,
        EventType::ActivityTaskScheduled,
        ts,
        Some(EventAttributes::ActivityTaskScheduledEventAttributes(
            Box::new(ActivityTaskScheduledEventAttributes {
                activity_id: activity_id.to_string(),
                activity_type: Some(ActivityType {
                    name: activity_type.to_string(),
                }),
                task_list: Some(task_list()),
                decision_task_completed_event_id: dtc_id,
                ..Default::default()
            }),
        )),
    ));
    id
}

fn activity_started(events: &mut Vec<HistoryEvent>, ts: i64, scheduled_event_id: i64) -> i64 {
    let id = events.last().map(|e| e.event_id).unwrap_or(0) + 1;
    events.push(event(
        id,
        EventType::ActivityTaskStarted,
        ts,
        Some(EventAttributes::ActivityTaskStartedEventAttributes(
            Box::new(ActivityTaskStartedEventAttributes {
                scheduled_event_id,
                ..Default::default()
            }),
        )),
    ));
    id
}

fn activity_completed(
    events: &mut Vec<HistoryEvent>,
    ts: i64,
    scheduled_event_id: i64,
    started_event_id: i64,
) {
    let id = events.last().map(|e| e.event_id).unwrap_or(0) + 1;
    events.push(event(
        id,
        EventType::ActivityTaskCompleted,
        ts,
        Some(EventAttributes::ActivityTaskCompletedEventAttributes(
            Box::new(ActivityTaskCompletedEventAttributes {
                result: Some(b"\"done\"".to_vec()),
                scheduled_event_id,
                started_event_id,
                ..Default::default()
            }),
        )),
    ));
}

/// A full recorded history for the race: decision task 1 schedules both racers;
/// both complete within the same batch (order controlled by `a_completes_first`);
/// decision task 2 schedules the recorded winner's follow-up (`after_racer_a`,
/// per biased selection); it completes; decision task 3 closes the workflow.
fn race_history(a_completes_first: bool) -> Vec<HistoryEvent> {
    let t1 = 2_000_000_000_000i64;
    let t2 = 3_000_000_000_000i64;
    let t3 = 4_000_000_000_000i64;

    let mut events = vec![event(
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
    )];

    let dtc1 = decision_task(&mut events, t1);
    let a_scheduled = activity_scheduled(&mut events, t1, "0", "racer_a", dtc1);
    let b_scheduled = activity_scheduled(&mut events, t1, "1", "racer_b", dtc1);
    let a_started = activity_started(&mut events, t1, a_scheduled);
    let b_started = activity_started(&mut events, t1, b_scheduled);

    // Both completions land before the next decision task — one pump pass sees
    // both branches ready. The arrival order is the test variable.
    if a_completes_first {
        activity_completed(&mut events, t2, a_scheduled, a_started);
        activity_completed(&mut events, t2, b_scheduled, b_started);
    } else {
        activity_completed(&mut events, t2, b_scheduled, b_started);
        activity_completed(&mut events, t2, a_scheduled, a_started);
    }

    let dtc2 = decision_task(&mut events, t2);
    // The recorded winner: biased selection always picks `racer_a` (listed
    // first) when both are ready, regardless of completion order above.
    let after_scheduled = activity_scheduled(&mut events, t2, "2", "after_racer_a", dtc2);
    let after_started = activity_started(&mut events, t2, after_scheduled);
    activity_completed(&mut events, t3, after_scheduled, after_started);

    let dtc3 = decision_task(&mut events, t3);
    let close_id = events.last().unwrap().event_id + 1;
    events.push(event(
        close_id,
        EventType::WorkflowExecutionCompleted,
        t3,
        Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(
            Box::new(WorkflowExecutionCompletedEventAttributes {
                result: Some(b"\"done\"".to_vec()),
                decision_task_completed_event_id: dtc3,
            }),
        )),
    ));

    events
}

async fn assert_replays_clean(history: Vec<HistoryEvent>, label: &str) {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(WORKFLOW_TYPE, Box::new(SelectRaceWorkflow));
    let replayer = WorkflowReplayer::new(registry);

    let report = replayer.replay_history("wf-select", "run-1", history).await;

    assert_eq!(report.workflow_type, WORKFLOW_TYPE);
    assert!(
        report.is_deterministic(),
        "{label}: workflow_select! must pick the same (first-listed) winner on \
         replay, so the recorded `after_racer_a` follow-up matches: {:?}",
        report.outcome
    );
}

/// AC: reordered event arrival — the second-listed racer's completion is
/// recorded *first*, yet the replayed select still picks the first-listed
/// branch, matching the recorded decisions.
#[tokio::test]
async fn test_select_winner_deterministic_with_reordered_completions() {
    assert_replays_clean(race_history(false), "b-completes-first").await;
}

/// The straight order replays clean too: the winner is a function of listing
/// order, not completion order.
#[tokio::test]
async fn test_select_winner_deterministic_with_in_order_completions() {
    assert_replays_clean(race_history(true), "a-completes-first").await;
}
