//! Fixture tests for replaying CLI-format JSON histories whose fidelity depends
//! on the loader gaps closed in #137:
//!
//! * a parent workflow that drives a **child workflow** — its history carries
//!   `StartChildWorkflowExecutionInitiated` / `ChildWorkflowExecutionStarted` /
//!   `ChildWorkflowExecutionCompleted` events the loader previously rejected
//!   outright with `UnsupportedEventType`; and
//! * a workflow that **branches on its recorded memo** — replaying it correctly
//!   requires the started event to carry `memo` through to `WorkflowInfo`, which
//!   the loader previously hard-coded to `None` (silently diverging exactly the
//!   debugging scenario the replayer exists for).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use crabdance_core::ChildWorkflowOptions;
use crabdance_worker::registry::{Registry, Workflow, WorkflowError, WorkflowRegistry};
use crabdance_worker::replayer::WorkflowReplayer;

fn fixture_path(name: &str) -> String {
    format!("{}/tests/testdata/{}", env!("CARGO_MANIFEST_DIR"), name)
}

/// Starts a child workflow with the recorded id, awaits it, returns its result.
#[derive(Clone)]
struct ChildWorkflowParent;

impl Workflow for ChildWorkflowParent {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let result = ctx
                .execute_child_workflow(
                    "ChildFlow",
                    None,
                    ChildWorkflowOptions {
                        workflow_id: "child-1".to_string(),
                        ..Default::default()
                    },
                )
                .await?;
            Ok(result)
        })
    }
}

/// Branches on the recorded `branch` memo: when it is `b"timer"` the workflow
/// sleeps (emitting the recorded timer); any other value skips it. If the loader
/// dropped the memo, the workflow would take the no-timer branch and the
/// recorded `TimerStarted` decision would be flagged as non-deterministic.
#[derive(Clone)]
struct MemoBranchWorkflow;

impl Workflow for MemoBranchWorkflow {
    fn execute(
        &self,
        ctx: crabdance_workflow::context::WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        Box::pin(async move {
            let branch = ctx
                .workflow_info()
                .memo
                .as_ref()
                .and_then(|m| m.get("branch"))
                .cloned()
                .unwrap_or_default();
            if branch == b"timer" {
                ctx.sleep(Duration::from_secs(1)).await;
            }
            Ok(branch)
        })
    }
}

fn replayer_with(workflow_type: &str, workflow: Box<dyn Workflow>) -> WorkflowReplayer {
    let registry = Arc::new(WorkflowRegistry::new());
    registry.register_workflow(workflow_type, workflow);
    WorkflowReplayer::new(registry)
}

#[tokio::test]
async fn test_child_workflow_history_replays_clean() {
    let report = replayer_with("ChildWorkflowParent", Box::new(ChildWorkflowParent))
        .replay_from_json_file(
            "wf-1",
            "run-1",
            &fixture_path("child_workflow_history.json"),
        )
        .await
        .expect("history loads");

    assert_eq!(report.workflow_type, "ChildWorkflowParent");
    assert!(
        report.is_deterministic(),
        "child-workflow history must replay clean, outcome: {:?}",
        report.outcome
    );
}

#[tokio::test]
async fn test_memo_branching_history_replays_clean() {
    let report = replayer_with("MemoBranchWorkflow", Box::new(MemoBranchWorkflow))
        .replay_from_json_file(
            "wf-1",
            "run-1",
            &fixture_path("memo_branch_workflow_history.json"),
        )
        .await
        .expect("history loads");

    assert_eq!(report.workflow_type, "MemoBranchWorkflow");
    assert!(
        report.is_deterministic(),
        "memo-branching history must replay clean once memo is loaded, outcome: {:?}",
        report.outcome
    );
}

/// Guards the started-event memo fidelity directly: a memo-less loader would
/// take the no-timer branch, dropping the recorded timer and diverging.
#[tokio::test]
async fn test_memo_is_carried_into_workflow_info() {
    let history = crabdance_worker::json_history::extract_history_from_file(
        &fixture_path("memo_branch_workflow_history.json"),
        0,
    )
    .expect("history loads");

    let started = history
        .iter()
        .find_map(|e| match &e.attributes {
            Some(
                crabdance_proto::shared::EventAttributes::WorkflowExecutionStartedEventAttributes(
                    a,
                ),
            ) => Some(a),
            _ => None,
        })
        .expect("started event present");

    let memo: HashMap<_, _> = started.memo.as_ref().expect("memo carried").fields.clone();
    assert_eq!(
        memo.get("branch").map(|v| v.as_slice()),
        Some(&b"timer"[..])
    );
}
