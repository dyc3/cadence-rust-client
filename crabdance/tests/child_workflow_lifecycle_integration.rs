#![cfg(feature = "integration")]

//! Live child-workflow lifecycle integration test (issue #195).
//!
//! Exercises parent/child workflows against a real Cadence server — the wire
//! timing a canned replay fixture cannot cover:
//!
//! * **Success path** ([`test_parent_signals_child_and_consumes_result`]): a
//!   parent spawns a child on the same task list, the test client signals the
//!   child, the child completes, and the child's result unblocks the parent.
//!   Both the parent's and the child's histories are asserted: the parent shows
//!   `StartChildWorkflowExecutionInitiated` → `ChildWorkflowExecutionStarted` →
//!   `ChildWorkflowExecutionCompleted`.
//! * **Failure path** ([`test_child_failure_surfaces_as_typed_error`]): a parent
//!   spawns a child that fails; the parent observes the failure as a typed
//!   [`WorkflowError::ChildWorkflowFailed`] and the parent history records
//!   `ChildWorkflowExecutionFailed`.
//!
//! ## Prerequisites
//!
//! ```bash
//! docker compose up -d   # then wait ~2-3 min for readiness
//! ```
//!
//! ## Running
//!
//! ```bash
//! cargo test -p crabdance --features integration \
//!     --test child_workflow_lifecycle_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::ChildWorkflowOptions;
use crabdance::proto::shared::{
    EventType, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, SignalWorkflowExecutionRequest,
    StartWorkflowExecutionRequest, WorkflowService,
};
use crabdance::worker::registry::{WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

// ============================================================================
// Data models
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Empty {}

/// Input to the parent workflows: the deterministic id and task list the parent
/// must use for its child (so the test client knows the child's id to signal).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParentInput {
    child_id: String,
    task_list: String,
    value: u32,
}

// ============================================================================
// Workflows
// ============================================================================

/// Child that blocks on a `proceed` signal, then returns `value + signalled`.
#[workflow(name = "child_signal_wait")]
async fn child_signal_wait(ctx: WorkflowContext, value: u32) -> Result<u32, WorkflowError> {
    let mut proceed = ctx.get_signal_channel("proceed");
    let added: u32 = match proceed.recv().await {
        Some(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| WorkflowError::message(format!("decode proceed signal: {e}")))?,
        None => 0,
    };
    Ok(value + added)
}

/// Child that always fails, so the parent can observe a typed child failure.
#[workflow(name = "child_always_fails")]
async fn child_always_fails(_ctx: WorkflowContext, _input: Empty) -> Result<Empty, WorkflowError> {
    Err(WorkflowError::execution_failed("child boom"))
}

/// Parent that spawns [`child_signal_wait`], awaits it, and returns its result.
#[workflow(name = "parent_success")]
async fn parent_success(ctx: WorkflowContext, input: ParentInput) -> Result<String, WorkflowError> {
    let opts = ChildWorkflowOptions {
        workflow_id: input.child_id.clone(),
        task_list: Some(input.task_list.clone()),
        execution_start_to_close_timeout: Duration::from_secs(120),
        task_start_to_close_timeout: Duration::from_secs(10),
        ..Default::default()
    };
    let child_args = serde_json::to_vec(&input.value)
        .map_err(|e| WorkflowError::message(format!("encode child input: {e}")))?;
    let bytes = ctx
        .execute_child_workflow("child_signal_wait", Some(child_args), opts)
        .await?;
    let result: u32 = serde_json::from_slice(&bytes)
        .map_err(|e| WorkflowError::message(format!("decode child result: {e}")))?;
    Ok(format!("child returned {result}"))
}

/// Parent that spawns [`child_always_fails`] and catches the typed failure.
#[workflow(name = "parent_child_failure")]
async fn parent_child_failure(
    ctx: WorkflowContext,
    input: ParentInput,
) -> Result<String, WorkflowError> {
    let opts = ChildWorkflowOptions {
        workflow_id: input.child_id.clone(),
        task_list: Some(input.task_list.clone()),
        execution_start_to_close_timeout: Duration::from_secs(120),
        task_start_to_close_timeout: Duration::from_secs(10),
        ..Default::default()
    };
    let child_args = serde_json::to_vec(&Empty {}).unwrap();
    match ctx
        .execute_child_workflow("child_always_fails", Some(child_args), opts)
        .await
    {
        Ok(_) => Err(WorkflowError::execution_failed(
            "expected the child workflow to fail",
        )),
        // The failure must surface as the typed `ChildWorkflowFailed` variant.
        Err(WorkflowError::ChildWorkflowFailed(e)) => Ok(format!("caught child failure: {e}")),
        Err(other) => Err(other),
    }
}

// ============================================================================
// Helpers
// ============================================================================

async fn create_grpc_client(domain: &str) -> Result<GrpcWorkflowServiceClient, TransportError> {
    GrpcWorkflowServiceClient::connect(CADENCE_GRPC_ENDPOINT, domain, None).await
}

async fn register_domain_and_wait(
    client: &GrpcWorkflowServiceClient,
    domain_name: &str,
) -> Result<(), TransportError> {
    let request = RegisterDomainRequest {
        name: domain_name.to_string(),
        description: Some("Child-workflow lifecycle integration test domain".to_string()),
        owner_email: "test@example.com".to_string(),
        workflow_execution_retention_period_in_days: 1,
        emit_metric: None,
        data: HashMap::new(),
        security_token: None,
        is_global_domain: None,
        active_cluster_name: String::new(),
        clusters: vec![],
        history_archival_status: None,
        history_archival_uri: None,
        visibility_archival_status: None,
        visibility_archival_uri: None,
    };
    client.register_domain(request).await?;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(())
}

fn start_request(
    domain: &str,
    task_list: &str,
    workflow_id: &str,
    workflow_type: &str,
    input: &impl Serialize,
) -> StartWorkflowExecutionRequest {
    StartWorkflowExecutionRequest {
        domain: domain.to_string(),
        workflow_id: workflow_id.to_string(),
        workflow_type: Some(WorkflowType {
            name: workflow_type.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.to_string(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(input).unwrap()),
        execution_start_to_close_timeout_seconds: Some(3600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "child-lifecycle-test".to_string(),
        request_id: Uuid::new_v4().to_string(),
        workflow_id_reuse_policy: None,
        retry_policy: None,
        cron_schedule: None,
        memo: None,
        search_attributes: None,
        header: None,
        delay_start_seconds: None,
        jitter_start_seconds: None,
        first_execution_run_id: None,
        first_decision_task_backoff_seconds: None,
        partition_config: None,
    }
}

async fn get_history(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
) -> Result<crabdance::proto::shared::History, TransportError> {
    let request = GetWorkflowExecutionHistoryRequest {
        domain: domain.to_string(),
        execution: Some(WorkflowExecution {
            workflow_id: workflow_id.to_string(),
            run_id: run_id.to_string(),
        }),
        page_size: 1000,
        next_page_token: None,
        wait_for_new_event: false,
        history_event_filter_type: Some(HistoryEventFilterType::AllEvent),
        skip_archival: true,
        query_consistency_level: None,
    };
    let response = client.get_workflow_execution_history(request).await?;
    Ok(response
        .history
        .unwrap_or(crabdance::proto::shared::History { events: vec![] }))
}

/// Poll a workflow's history until it closes, returning the close event type.
async fn wait_for_close(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) -> Option<EventType> {
    let start = std::time::Instant::now();
    loop {
        if start.elapsed() > timeout {
            return None;
        }
        let request = GetWorkflowExecutionHistoryRequest {
            domain: domain.to_string(),
            execution: Some(WorkflowExecution {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
            }),
            page_size: 1000,
            next_page_token: None,
            wait_for_new_event: true,
            history_event_filter_type: Some(HistoryEventFilterType::CloseEvent),
            skip_archival: true,
            query_consistency_level: None,
        };
        if let Ok(response) = client.get_workflow_execution_history(request).await {
            if let Some(history) = response.history {
                if let Some(event) = history
                    .events
                    .into_iter()
                    .find(|e| is_close_event(e.event_type))
                {
                    return Some(event.event_type);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn is_close_event(event_type: EventType) -> bool {
    matches!(
        event_type,
        EventType::WorkflowExecutionCompleted
            | EventType::WorkflowExecutionFailed
            | EventType::WorkflowExecutionCanceled
            | EventType::WorkflowExecutionTimedOut
            | EventType::WorkflowExecutionTerminated
            | EventType::WorkflowExecutionContinuedAsNew
    )
}

/// Wait until the child workflow has started (its history exists), then signal
/// it. Returns the child's run id.
async fn wait_for_child_started_and_signal(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    child_id: &str,
    signal_name: &str,
    signal_input: &impl Serialize,
    timeout: Duration,
) {
    let start = std::time::Instant::now();
    loop {
        assert!(
            start.elapsed() < timeout,
            "child workflow {child_id} never started"
        );
        // A non-long-poll history read succeeds once the child exists.
        let request = GetWorkflowExecutionHistoryRequest {
            domain: domain.to_string(),
            execution: Some(WorkflowExecution {
                workflow_id: child_id.to_string(),
                run_id: String::new(),
            }),
            page_size: 100,
            next_page_token: None,
            wait_for_new_event: false,
            history_event_filter_type: Some(HistoryEventFilterType::AllEvent),
            skip_archival: true,
            query_consistency_level: None,
        };
        if let Ok(response) = client.get_workflow_execution_history(request).await {
            let started = response
                .history
                .map(|h| {
                    h.events
                        .iter()
                        .any(|e| e.event_type == EventType::WorkflowExecutionStarted)
                })
                .unwrap_or(false);
            if started {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    client
        .signal_workflow_execution(SignalWorkflowExecutionRequest {
            domain: domain.to_string(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: child_id.to_string(),
                run_id: String::new(),
            }),
            signal_name: signal_name.to_string(),
            input: Some(serde_json::to_vec(signal_input).unwrap()),
            identity: "child-lifecycle-test".to_string(),
            request_id: Uuid::new_v4().to_string(),
            control: None,
        })
        .await
        .expect("failed to signal child workflow");
}

fn history_contains(history: &crabdance::proto::shared::History, event_type: EventType) -> bool {
    history.events.iter().any(|e| e.event_type == event_type)
}

fn build_worker(
    domain: &str,
    task_list: &str,
    identity: &str,
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
) -> CadenceWorker {
    let registry = Arc::new(WorkflowRegistry::new());
    parent_success_cadence::register(registry.as_ref());
    parent_child_failure_cadence::register(registry.as_ref());
    child_signal_wait_cadence::register(registry.as_ref());
    child_always_fails_cadence::register(registry.as_ref());

    CadenceWorker::new(
        domain,
        task_list,
        WorkerOptions {
            identity: identity.to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    )
}

// ============================================================================
// Tests
// ============================================================================

#[tokio::test]
async fn test_parent_signals_child_and_consumes_result() {
    let domain = format!("child-wf-domain-{}", Uuid::new_v4());
    let task_list = format!("child-wf-task-list-{}", Uuid::new_v4());
    let parent_id = format!("parent-wf-{}", Uuid::new_v4());
    let child_id = format!("child-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let worker = build_worker(&domain, &task_list, "child-lifecycle-worker", service);
    worker.start().expect("failed to start worker");

    let input = ParentInput {
        child_id: child_id.clone(),
        task_list: task_list.clone(),
        value: 42,
    };
    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &parent_id,
            parent_success_cadence::NAME,
            &input,
        ))
        .await
        .unwrap();

    // Unblock the child once it is running.
    wait_for_child_started_and_signal(
        &client,
        &domain,
        &child_id,
        "proceed",
        &100u32,
        Duration::from_secs(30),
    )
    .await;

    let close = wait_for_close(
        &client,
        &domain,
        &parent_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("parent workflow did not close in time");
    assert_eq!(
        close,
        EventType::WorkflowExecutionCompleted,
        "parent should complete once the child returns"
    );

    // The parent's history must show the full child lifecycle.
    let parent_history = get_history(&client, &domain, &parent_id, &response.run_id)
        .await
        .unwrap();
    assert!(
        history_contains(
            &parent_history,
            EventType::StartChildWorkflowExecutionInitiated
        ),
        "parent history must record StartChildWorkflowExecutionInitiated"
    );
    assert!(
        history_contains(&parent_history, EventType::ChildWorkflowExecutionStarted),
        "parent history must record ChildWorkflowExecutionStarted"
    );
    assert!(
        history_contains(&parent_history, EventType::ChildWorkflowExecutionCompleted),
        "parent history must record ChildWorkflowExecutionCompleted"
    );

    // The child ran, received the signal, and completed.
    let child_history = get_history(&client, &domain, &child_id, "").await.unwrap();
    assert!(
        history_contains(&child_history, EventType::WorkflowExecutionSignaled),
        "child history must record the proceed signal"
    );
    assert!(
        history_contains(&child_history, EventType::WorkflowExecutionCompleted),
        "child history must record completion"
    );

    worker.stop();
}

#[tokio::test]
async fn test_child_failure_surfaces_as_typed_error() {
    let domain = format!("child-wf-fail-domain-{}", Uuid::new_v4());
    let task_list = format!("child-wf-fail-task-list-{}", Uuid::new_v4());
    let parent_id = format!("parent-wf-fail-{}", Uuid::new_v4());
    let child_id = format!("child-wf-fail-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let worker = build_worker(&domain, &task_list, "child-lifecycle-fail-worker", service);
    worker.start().expect("failed to start worker");

    let input = ParentInput {
        child_id: child_id.clone(),
        task_list: task_list.clone(),
        value: 0,
    };
    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &parent_id,
            parent_child_failure_cadence::NAME,
            &input,
        ))
        .await
        .unwrap();

    let close = wait_for_close(
        &client,
        &domain,
        &parent_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("parent workflow did not close in time");
    // The parent caught the typed `ChildWorkflowFailed` and returned Ok, so it
    // completes rather than fails.
    assert_eq!(
        close,
        EventType::WorkflowExecutionCompleted,
        "parent should complete after catching the typed child failure"
    );

    let parent_history = get_history(&client, &domain, &parent_id, &response.run_id)
        .await
        .unwrap();
    assert!(
        history_contains(
            &parent_history,
            EventType::StartChildWorkflowExecutionInitiated
        ),
        "parent history must record StartChildWorkflowExecutionInitiated"
    );
    assert!(
        history_contains(&parent_history, EventType::ChildWorkflowExecutionFailed),
        "parent history must record ChildWorkflowExecutionFailed"
    );

    worker.stop();
}
