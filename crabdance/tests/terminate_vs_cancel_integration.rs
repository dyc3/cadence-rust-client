#![cfg(feature = "integration")]

//! Live terminate-vs-cancel integration test (issue #198).
//!
//! `terminate_workflow` had no coverage anywhere, and it is semantically
//! distinct from cancellation: termination force-closes the execution and gives
//! the workflow **no** chance to run cleanup, whereas cancellation propagates a
//! cancel request that workflow code can observe and compensate for (see
//! `cancellation_scope_integration.rs`).
//!
//! This test starts a workflow whose only fallback path runs a
//! disconnected-scope cleanup activity, terminates it mid-activity, and asserts:
//!
//! * the execution closes as `WorkflowExecutionTerminated` carrying the supplied
//!   reason, and
//! * the cleanup activity never ran (unlike the cancellation path, which does
//!   run its disconnected-scope cleanup).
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
//!     --test terminate_vs_cancel_integration -- --test-threads=1 --nocapture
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
    EventAttributes, EventType, HistoryEvent, HistoryEventFilterType, TaskList, TaskListKind,
    WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, StartWorkflowExecutionRequest,
    TerminateWorkflowExecutionRequest, WorkflowService,
};
use crabdance::worker::registry::{ActivityError, WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";
const TERMINATE_REASON: &str = "integration test terminate";

/// The long-running activity actually started (used to time the terminate).
static LONG_STARTED: AtomicBool = AtomicBool::new(false);
/// The compensation/cleanup activity ran — must stay `false` under termination.
static CLEANUP_RAN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Empty {}

// ============================================================================
// Activities + workflow
// ============================================================================

/// A long-running, heartbeating activity. Terminate should fire while it runs.
#[activity(name = "long_running")]
async fn long_running(ctx: &ActivityContext, _input: Empty) -> Result<String, ActivityError> {
    LONG_STARTED.store(true, Ordering::SeqCst);
    for _ in 0..600 {
        if ctx.is_cancelled() {
            return Err(ActivityError::cancelled());
        }
        ctx.record_heartbeat(None);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok("completed".to_string())
}

/// Compensation activity — reachable only via the workflow's error/cleanup path,
/// which a *terminate* never triggers.
#[activity(name = "cleanup")]
async fn cleanup(_ctx: &ActivityContext, _input: Empty) -> Result<String, ActivityError> {
    CLEANUP_RAN.store(true, Ordering::SeqCst);
    Ok("cleaned".to_string())
}

#[workflow(name = "terminate_target")]
async fn terminate_target(ctx: WorkflowContext, _input: Empty) -> Result<String, WorkflowError> {
    let long_opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(120),
        schedule_to_start_timeout: Duration::from_secs(30),
        heartbeat_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    let input = serde_json::to_vec(&Empty {}).unwrap();

    match ctx
        .execute_activity("long_running", Some(input.clone()), long_opts)
        .await
    {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|e| WorkflowError::message(format!("decode activity result: {e}"))),
        // Only a *cancel* (delivered via the heartbeat response) reaches here.
        // A terminate force-closes the execution before this branch can run, so
        // the cleanup below never executes under termination.
        Err(_) => {
            let cleanup_opts = ActivityOptions {
                start_to_close_timeout: Duration::from_secs(30),
                schedule_to_start_timeout: Duration::from_secs(30),
                ..Default::default()
            };
            let cleanup_scope = ctx.new_disconnected_scope();
            let _ = cleanup_scope
                .execute_activity("cleanup", Some(input), cleanup_opts)
                .await;
            Err(WorkflowError::cancelled())
        }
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
        description: Some("Terminate-vs-cancel integration test domain".to_string()),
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

/// Poll a workflow's history until it closes, returning the full close event.
async fn wait_for_close_event(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) -> Option<HistoryEvent> {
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
                    return Some(event);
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

// ============================================================================
// Test
// ============================================================================

#[tokio::test]
async fn test_terminate_force_closes_without_running_cleanup() {
    LONG_STARTED.store(false, Ordering::SeqCst);
    CLEANUP_RAN.store(false, Ordering::SeqCst);

    let domain = format!("terminate-domain-{}", Uuid::new_v4());
    let task_list = format!("terminate-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("terminate-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let registry = Arc::new(WorkflowRegistry::new());
    terminate_target_cadence::register(registry.as_ref());
    long_running_cadence::register(registry.as_ref());
    cleanup_cadence::register(registry.as_ref());
    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "terminate-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    );
    worker.start().expect("failed to start worker");

    let response = client
        .start_workflow_execution(StartWorkflowExecutionRequest {
            domain: domain.clone(),
            workflow_id: workflow_id.clone(),
            workflow_type: Some(WorkflowType {
                name: terminate_target_cadence::NAME.to_string(),
            }),
            task_list: Some(TaskList {
                name: task_list.clone(),
                kind: TaskListKind::Normal,
            }),
            input: Some(serde_json::to_vec(&Empty {}).unwrap()),
            execution_start_to_close_timeout_seconds: Some(3600),
            task_start_to_close_timeout_seconds: Some(10),
            identity: "terminate-test".to_string(),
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
        })
        .await
        .unwrap();

    // Wait until the long activity is actually running before terminating.
    let start = std::time::Instant::now();
    while !LONG_STARTED.load(Ordering::SeqCst) {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "long activity never started"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    client
        .terminate_workflow_execution(TerminateWorkflowExecutionRequest {
            domain: domain.clone(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: response.run_id.clone(),
            }),
            reason: Some(TERMINATE_REASON.to_string()),
            details: None,
            identity: "terminate-test".to_string(),
            first_execution_run_id: None,
        })
        .await
        .expect("terminate request failed");

    let event = wait_for_close_event(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("workflow did not close in time");

    assert_eq!(
        event.event_type,
        EventType::WorkflowExecutionTerminated,
        "terminate must close the execution as Terminated, not {:?}",
        event.event_type
    );
    match event.attributes {
        Some(EventAttributes::WorkflowExecutionTerminatedEventAttributes(attr)) => {
            assert_eq!(
                attr.reason.as_deref(),
                Some(TERMINATE_REASON),
                "the terminated event must carry the supplied reason"
            );
        }
        other => panic!("expected terminated attributes, got {other:?}"),
    }

    // Give any (erroneously scheduled) cleanup a chance to run, then prove it did
    // not — termination gives the workflow no compensation opportunity.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !CLEANUP_RAN.load(Ordering::SeqCst),
        "terminate must NOT run the disconnected-scope cleanup (unlike cancellation)"
    );

    worker.stop();
}
