//! Fixture tests for the replayer's CLI-format JSON history loaders.
//!
//! These exercise the `cadence workflow show --output json` debugging loop end
//! to end: load a checked-in JSON history (`tests/testdata/`) and replay it
//! against registered workflow code, both from a file and from an in-memory
//! string, including a last-event-ID cutoff and a nondeterminism (mismatch)
//! case.
//!
//! The fixture records a workflow that waits for a `proceed` signal and then
//! completes with the signal payload. Replayed in full the workflow observes the
//! recorded signal and reproduces the `CompleteWorkflowExecution` decision.
//! Replayed only up to the first decision task (cutoff at event 4, before the
//! signal), the signal never arrives, so the workflow suspends without emitting
//! any decision — a still-deterministic partial replay that shows the cutoff is
//! honored.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crabdance_worker::registry::{Registry, Workflow, WorkflowError, WorkflowRegistry};
use crabdance_worker::replayer::{ReplayError, WorkflowReplayer};

const WORKFLOW_TYPE: &str = "GreetingSignalWorkflow";
const SIGNAL_NAME: &str = "proceed";

/// Absolute path to the checked-in CLI-format history fixture.
fn fixture_path() -> String {
    format!(
        "{}/tests/testdata/signal_workflow_history.json",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn fixture_json() -> String {
    std::fs::read_to_string(fixture_path()).expect("read fixture")
}

/// Matches the recorded history: waits for the `proceed` signal, then returns
/// its payload.
#[derive(Clone)]
struct GreetingSignalWorkflow;

impl Workflow for GreetingSignalWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let mut signal = ctx.get_signal_channel(SIGNAL_NAME);
            let payload = signal.recv().await.unwrap_or_default();
            Ok(payload)
        })
    }
}

/// A divergent version registered under the same type: it still waits for the
/// signal (so replay reaches the final decision task without an early
/// divergence) but then *fails* instead of completing. Replaying the recorded
/// history must surface a nondeterminism error, since the recorded run
/// completed.
#[derive(Clone)]
struct FailingSignalWorkflow;

impl Workflow for FailingSignalWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let mut signal = ctx.get_signal_channel(SIGNAL_NAME);
            let _ = signal.recv().await;
            Err(WorkflowError::message("divergent failure"))
        })
    }
}

fn replayer_with(workflow: impl Workflow + 'static) -> WorkflowReplayer {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(WORKFLOW_TYPE, Box::new(workflow));
    WorkflowReplayer::new(registry)
}

#[tokio::test]
async fn replays_cli_history_from_file() {
    let replayer = replayer_with(GreetingSignalWorkflow);
    let report = replayer
        .replay_from_json_file("wf-1", "run-1", &fixture_path())
        .await
        .expect("history loads");

    assert_eq!(report.workflow_type, WORKFLOW_TYPE);
    assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
}

#[tokio::test]
async fn replays_cli_history_from_string() {
    let replayer = replayer_with(GreetingSignalWorkflow);
    let report = replayer
        .replay_from_json_string("wf-1", "run-1", &fixture_json())
        .await
        .expect("history loads");

    assert!(report.is_deterministic(), "outcome: {:?}", report.outcome);
}

#[tokio::test]
async fn partial_replay_honors_last_event_id_cutoff() {
    let replayer = replayer_with(GreetingSignalWorkflow);

    // Cut off at the first DecisionTaskCompleted (id 4), before the signal at
    // event 5: the signal never arrives, so the workflow suspends without
    // emitting a decision. Replay is deterministic without the later events.
    let report = replayer
        .replay_partial_from_json_string("wf-1", "run-1", &fixture_json(), 4)
        .await
        .expect("history loads");
    assert!(
        report.is_deterministic(),
        "partial cutoff outcome: {:?}",
        report.outcome
    );
}

#[tokio::test]
async fn nondeterminism_surfaces_as_error_naming_the_divergence() {
    // The failing version diverges only at the terminal decision, so the
    // executor's own replay pass accepts it and the divergence is caught when
    // the replayed decisions are matched against recorded history.
    let replayer = replayer_with(FailingSignalWorkflow);
    let report = replayer
        .replay_from_json_file("wf-1", "run-1", &fixture_path())
        .await
        .expect("history loads");

    let err = report
        .outcome
        .as_ref()
        .expect_err("failing code must diverge from the completed history");
    let details = match err {
        ReplayError::NonDeterministic(inner) => inner,
        other => panic!("expected NonDeterministic, got {other:?}"),
    };
    // The error names the recorded outcome the replayed code failed to
    // reproduce (a completed execution) and the divergent decision it emitted.
    let history_event_text = details
        .history_event_text
        .as_deref()
        .expect("mismatch names the history event");
    assert!(
        history_event_text.contains("WorkflowExecutionCompleted"),
        "error should name the completed history event, got: {history_event_text}"
    );
    let decision_text = details
        .decision_text
        .as_deref()
        .expect("mismatch names the emitted decision");
    assert!(
        decision_text.contains("FailWorkflowExecution"),
        "error should name the divergent decision, got: {decision_text}"
    );
}
