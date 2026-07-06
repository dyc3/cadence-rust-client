#![cfg(feature = "integration")]

//! Cancellation-scope integration test (ADR 0004, issue #64).
//!
//! Verifies workflow cancellation end-to-end against a live Cadence server:
//!
//! 1. The workflow schedules a long-running, heartbeating activity and awaits it.
//! 2. A client cancels the workflow. The root scope propagates the cancellation to
//!    the in-flight activity, which observes it via its heartbeat response
//!    ([`ActivityContext::is_cancelled`]) and returns a cancelled error.
//! 3. The workflow then runs a short cleanup activity inside a
//!    [`new_disconnected_scope`](crabdance::workflow::WorkflowContext::new_disconnected_scope)
//!    (which survives the cancellation) and awaits it.
//! 4. The workflow returns a cancelled error, so the execution closes as
//!    **Canceled** (`WorkflowExecutionCanceled`), not Failed.
//!
//! The test asserts the long activity observed the cancel request, the disconnected
//! cleanup activity ran, and the close event is `WorkflowExecutionCanceled`.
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
//! cargo test -p crabdance --features integration --test cancellation_scope_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::activity::{activity, ActivityContext};
use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::ActivityOptions;
use crabdance::proto::shared::{
    EventType, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest,
    RequestCancelWorkflowExecutionRequest, StartWorkflowExecutionRequest, WorkflowService,
};
use crabdance::worker::registry::{ActivityError, WorkflowError};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

/// The long activity observed a server cancellation (via its heartbeat response).
static LONG_OBSERVED_CANCEL: AtomicBool = AtomicBool::new(false);
/// The disconnected-scope cleanup activity ran.
static CLEANUP_RAN: AtomicBool = AtomicBool::new(false);
/// The long activity actually started running (used to time the client cancel).
static LONG_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Empty {}

/// A long-running, heartbeating activity. Its configured `heartbeat_timeout`
/// makes the worker heartbeat it automatically; the activity polls
/// [`ActivityContext::is_cancelled`] (flipped by a heartbeat response carrying a
/// server cancel request) and returns a cancelled error as soon as it observes one.
#[activity(name = "long_running_heartbeat")]
async fn long_running_heartbeat(
    ctx: &ActivityContext,
    _input: Empty,
) -> Result<String, ActivityError> {
    LONG_STARTED.store(true, Ordering::SeqCst);
    // Up to ~30s; the cancel should arrive within a couple of heartbeat cycles.
    for _ in 0..300 {
        if ctx.is_cancelled() {
            LONG_OBSERVED_CANCEL.store(true, Ordering::SeqCst);
            return Err(ActivityError::cancelled());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok("completed".to_string())
}

/// A short cleanup/compensation activity, run in a disconnected scope. It first
/// waits (in-process) for the long activity to have observed its own cancellation,
/// so the two assertions are deterministic: because the workflow does not close
/// until this cleanup completes, the still-open (cancel-requested) execution keeps
/// the long activity's heartbeat flowing until it observes the cancel.
#[activity(name = "cleanup_activity")]
async fn cleanup_activity(_ctx: &ActivityContext, _input: Empty) -> Result<String, ActivityError> {
    for _ in 0..300 {
        if LONG_OBSERVED_CANCEL.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    CLEANUP_RAN.store(true, Ordering::SeqCst);
    Ok("cleaned".to_string())
}

#[workflow(name = "cancellation_scope_workflow")]
async fn cancellation_scope_workflow(
    ctx: WorkflowContext,
    _input: Empty,
) -> Result<String, WorkflowError> {
    let long_opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(120),
        schedule_to_start_timeout: Duration::from_secs(30),
        heartbeat_timeout: Duration::from_secs(2),
        ..Default::default()
    };

    let input = serde_json::to_vec(&Empty {}).unwrap();
    let result = ctx
        .execute_activity("long_running_heartbeat", Some(input.clone()), long_opts)
        .await;

    match result {
        // The activity completed without a cancellation — nothing to compensate.
        Ok(bytes) => {
            let s: String = serde_json::from_slice(&bytes)
                .map_err(|e| WorkflowError::message(format!("decode activity result: {e}")))?;
            Ok(s)
        }
        Err(e) => {
            // A genuine failure (not a cancellation) propagates as-is.
            if !e.is_cancelled() && !ctx.is_cancelled() {
                return Err(e);
            }
            // Cancelled: run compensation in a *disconnected* scope, which the
            // workflow-level cancellation does not reach. It must be awaited, or it
            // would silently never run.
            let cleanup_opts = ActivityOptions {
                start_to_close_timeout: Duration::from_secs(30),
                schedule_to_start_timeout: Duration::from_secs(30),
                ..Default::default()
            };
            let cleanup = ctx.new_disconnected_scope();
            cleanup
                .execute_activity("cleanup_activity", Some(input), cleanup_opts)
                .await
                .map_err(|e| WorkflowError::message(format!("cleanup activity failed: {e}")))?;
            // Returning a cancelled error closes the execution as Canceled.
            Err(WorkflowError::cancelled())
        }
    }
}

async fn create_grpc_client(domain: &str) -> Result<GrpcWorkflowServiceClient, TransportError> {
    GrpcWorkflowServiceClient::connect(CADENCE_GRPC_ENDPOINT, domain, None).await
}

async fn register_domain_and_wait(
    client: &GrpcWorkflowServiceClient,
    domain_name: &str,
) -> Result<(), TransportError> {
    let request = RegisterDomainRequest {
        name: domain_name.to_string(),
        description: Some("Cancellation-scope integration test domain".to_string()),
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

/// Poll history until the execution closes, returning the close event type
/// (`WorkflowExecutionCanceled` / `Completed` / `Failed` / `TimedOut` / ...).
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
                if let Some(event) = history.events.into_iter().find(|e| {
                    matches!(
                        e.event_type,
                        EventType::WorkflowExecutionCanceled
                            | EventType::WorkflowExecutionCompleted
                            | EventType::WorkflowExecutionFailed
                            | EventType::WorkflowExecutionTimedOut
                            | EventType::WorkflowExecutionTerminated
                            | EventType::WorkflowExecutionContinuedAsNew
                    )
                }) {
                    return Some(event.event_type);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
async fn test_client_cancel_propagates_to_activity_and_closes_canceled() {
    let domain_name = format!("cancel-scope-domain-{}", Uuid::new_v4());
    let task_list = format!("cancel-scope-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("cancel-scope-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain_name).await.unwrap();
    register_domain_and_wait(&client, &domain_name)
        .await
        .unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(crabdance::worker::registry::WorkflowRegistry::new());
    cancellation_scope_workflow_cadence::register(registry.as_ref());
    long_running_heartbeat_cadence::register(registry.as_ref());
    cleanup_activity_cadence::register(registry.as_ref());

    let worker = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "cancel-scope-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("failed to start worker");

    let input = Empty {};
    let start_request = StartWorkflowExecutionRequest {
        domain: domain_name.clone(),
        workflow_id: workflow_id.clone(),
        workflow_type: Some(WorkflowType {
            name: cancellation_scope_workflow_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.clone(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(&input).unwrap()),
        execution_start_to_close_timeout_seconds: Some(3600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "cancel-scope-test".to_string(),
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
    };

    let response = client
        .start_workflow_execution(start_request)
        .await
        .unwrap();

    // Wait for the long activity to actually be running before cancelling.
    let start = std::time::Instant::now();
    while !LONG_STARTED.load(Ordering::SeqCst) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "long activity never started"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Let it heartbeat at least once so a cancel can be delivered on the response.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Client cancels the workflow.
    client
        .request_cancel_workflow_execution(RequestCancelWorkflowExecutionRequest {
            domain: domain_name.clone(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: response.run_id.clone(),
            }),
            identity: "cancel-scope-test".to_string(),
            request_id: Uuid::new_v4().to_string(),
            cause: Some("integration test".to_string()),
            first_execution_run_id: None,
        })
        .await
        .expect("cancel request failed");

    let close = wait_for_close(
        &client,
        &domain_name,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("workflow did not close in time");

    assert_eq!(
        close,
        EventType::WorkflowExecutionCanceled,
        "a cancelled root that returns a cancelled error must close as Canceled, not {close:?}"
    );
    assert!(
        LONG_OBSERVED_CANCEL.load(Ordering::SeqCst),
        "the long-running activity must observe the cancel request via its heartbeat"
    );
    assert!(
        CLEANUP_RAN.load(Ordering::SeqCst),
        "the disconnected-scope cleanup activity must have run"
    );
}
