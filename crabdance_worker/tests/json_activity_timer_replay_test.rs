//! Fixture tests for replaying a multi-decision-task CLI-format JSON history
//! that contains an activity, a timer, and a marker.
//!
//! These are the histories the offline replayer previously mis-reported as
//! non-deterministic (#128): the executor pre-claims (and suppresses) the
//! activity/timer/marker decisions of the intermediate decision tasks, so only
//! the final task's `CompleteWorkflowExecution` re-surfaces — and matching that
//! lone decision against the *whole* event stream spuriously flagged it against
//! every `ActivityTaskScheduled` / `TimerStarted` / `MarkerRecorded`. The clean
//! fixture must now replay deterministically; the mutated fixture (a different
//! recorded activity type) must still be caught as a divergence.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crabdance_core::ActivityOptions;
use crabdance_worker::registry::{Registry, Workflow, WorkflowError, WorkflowRegistry};
use crabdance_worker::replayer::{ReplayError, WorkflowReplayer};

const WORKFLOW_TYPE: &str = "ActivityTimerWorkflow";

fn fixture_path(name: &str) -> String {
    format!("{}/tests/testdata/{}", env!("CARGO_MANIFEST_DIR"), name)
}

/// Schedules the `DoThing` activity, sleeps on a timer, then returns the
/// activity's result — reproducing the recorded clean history.
#[derive(Clone)]
struct ActivityTimerWorkflow;

impl Workflow for ActivityTimerWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let result = ctx
                .execute_activity("DoThing", None, ActivityOptions::default())
                .await?;
            ctx.sleep(Duration::from_secs(1)).await;
            Ok(result)
        })
    }
}

fn replayer() -> WorkflowReplayer {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(WORKFLOW_TYPE, Box::new(ActivityTimerWorkflow));
    WorkflowReplayer::new(registry)
}

#[tokio::test]
async fn test_multi_task_activity_timer_history_replays_clean() {
    let report = replayer()
        .replay_from_json_file(
            "wf-1",
            "run-1",
            &fixture_path("activity_timer_workflow_history.json"),
        )
        .await
        .expect("history loads");

    assert_eq!(report.workflow_type, WORKFLOW_TYPE);
    assert!(
        report.is_deterministic(),
        "activity+timer+marker history must replay clean, outcome: {:?}",
        report.outcome
    );
}

#[tokio::test]
async fn test_mutated_activity_type_history_is_caught() {
    // The mutated fixture recorded a different activity type ("PayInvoice") than
    // the code schedules ("DoThing"). The divergence is in an intermediate
    // (replayed) task, so the executor's claim-based replay pass catches the
    // attribute mismatch and names the recorded activity.
    let report = replayer()
        .replay_from_json_file(
            "wf-1",
            "run-1",
            &fixture_path("activity_timer_workflow_history_divergent.json"),
        )
        .await
        .expect("history loads");

    let err = report
        .outcome
        .as_ref()
        .expect_err("a changed recorded activity type must be caught as non-determinism");
    let details = match err {
        ReplayError::NonDeterministic(inner) => inner,
        other => panic!("expected NonDeterministic, got {other:?}"),
    };
    let history_event_text = details
        .history_event_text
        .as_deref()
        .expect("mismatch names the history event");
    assert!(
        history_event_text.contains("PayInvoice"),
        "error should name the recorded activity type, got: {history_event_text}"
    );
}
