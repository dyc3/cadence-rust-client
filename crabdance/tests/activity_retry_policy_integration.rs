#![cfg(feature = "integration")]

//! Live activity retry-policy integration test (issue #197).
//!
//! No existing live test attaches a `RetryPolicy` to an activity, so
//! server-driven retry/backoff was unproven end-to-end. This exercises it two
//! ways against a real Cadence server:
//!
//! * **Retry then succeed** ([`test_activity_retries_then_succeeds`]): an
//!   activity fails twice then succeeds under a short-backoff `RetryPolicy`; the
//!   workflow completes and the history shows the retries.
//! * **Non-retryable fails fast** ([`test_non_retryable_error_fails_without_retry`]):
//!   an activity returns a custom error whose reason is listed in the policy's
//!   `non_retryable_error_types`, so the server does not retry it and the
//!   workflow fails after a single attempt.
//!
//! Note: only [`ActivityError::custom`]/`custom_with_details` preserve their
//! `reason` on the wire — `ActivityError::non_retryable` collapses to a generic
//! failure, and the server (not the reason) decides retryability from the
//! `RetryPolicy`. Non-retryability is therefore driven by matching a custom
//! reason against `non_retryable_error_types`.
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
//!     --test activity_retry_policy_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::activity::{activity, ActivityContext};
use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::{ActivityOptions, RetryPolicy};
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution,
    WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, StartWorkflowExecutionRequest,
    WorkflowService,
};
use crabdance::worker::registry::{ActivityError, WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";
const NON_RETRYABLE_REASON: &str = "non_retryable_reason";

/// Counts how many times the fail-twice-then-succeed activity body ran.
static FLAKY_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
/// Counts how many times the non-retryable activity body ran (must be 1).
static NON_RETRYABLE_ATTEMPTS: AtomicU32 = AtomicU32::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Empty {}

// ============================================================================
// Activities
// ============================================================================

/// Fails on its first two runs, succeeds on the third. The server retries it
/// under the workflow's `RetryPolicy`.
#[activity(name = "flaky_activity")]
async fn flaky_activity(_ctx: &ActivityContext, _input: Empty) -> Result<String, ActivityError> {
    let attempt = FLAKY_ATTEMPTS.fetch_add(1, Ordering::SeqCst) + 1;
    if attempt < 3 {
        return Err(ActivityError::retryable(format!(
            "transient failure on attempt {attempt}"
        )));
    }
    Ok(format!("succeeded on attempt {attempt}"))
}

/// Always fails with a custom reason that the workflow lists as non-retryable,
/// so the server must not retry it.
#[activity(name = "non_retryable_activity")]
async fn non_retryable_activity(
    _ctx: &ActivityContext,
    _input: Empty,
) -> Result<String, ActivityError> {
    NON_RETRYABLE_ATTEMPTS.fetch_add(1, Ordering::SeqCst);
    Err(ActivityError::custom_with_details(
        NON_RETRYABLE_REASON,
        Vec::new(),
    ))
}

// ============================================================================
// Workflows
// ============================================================================

#[workflow(name = "retry_success_workflow")]
async fn retry_success_workflow(
    ctx: WorkflowContext,
    _input: Empty,
) -> Result<String, WorkflowError> {
    let opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(10),
        schedule_to_start_timeout: Duration::from_secs(30),
        retry_policy: Some(RetryPolicy {
            initial_interval: Duration::from_secs(1),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(2),
            maximum_attempts: 5,
            non_retryable_error_types: vec![],
            expiration_interval: Duration::from_secs(0),
        }),
        ..Default::default()
    };
    let args = serde_json::to_vec(&Empty {}).unwrap();
    let bytes = ctx
        .execute_activity("flaky_activity", Some(args), opts)
        .await?;
    let result: String = serde_json::from_slice(&bytes)
        .map_err(|e| WorkflowError::message(format!("decode activity result: {e}")))?;
    Ok(result)
}

#[workflow(name = "non_retryable_workflow")]
async fn non_retryable_workflow(
    ctx: WorkflowContext,
    _input: Empty,
) -> Result<String, WorkflowError> {
    let opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(10),
        schedule_to_start_timeout: Duration::from_secs(30),
        retry_policy: Some(RetryPolicy {
            initial_interval: Duration::from_secs(1),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(5),
            maximum_attempts: 5,
            // The server must not retry this reason even though attempts remain.
            non_retryable_error_types: vec![NON_RETRYABLE_REASON.to_string()],
            expiration_interval: Duration::from_secs(0),
        }),
        ..Default::default()
    };
    let args = serde_json::to_vec(&Empty {}).unwrap();
    let bytes = ctx
        .execute_activity("non_retryable_activity", Some(args), opts)
        .await?;
    let result: String = serde_json::from_slice(&bytes)
        .map_err(|e| WorkflowError::message(format!("decode activity result: {e}")))?;
    Ok(result)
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
        description: Some("Activity retry-policy integration test domain".to_string()),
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
        input: Some(serde_json::to_vec(&Empty {}).unwrap()),
        execution_start_to_close_timeout_seconds: Some(3600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "retry-policy-test".to_string(),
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

async fn get_history(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
) -> crabdance::proto::shared::History {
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
    client
        .get_workflow_execution_history(request)
        .await
        .unwrap()
        .history
        .unwrap_or(crabdance::proto::shared::History { events: vec![] })
}

fn build_worker(
    domain: &str,
    task_list: &str,
    identity: &str,
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
) -> CadenceWorker {
    let registry = Arc::new(WorkflowRegistry::new());
    retry_success_workflow_cadence::register(registry.as_ref());
    non_retryable_workflow_cadence::register(registry.as_ref());
    flaky_activity_cadence::register(registry.as_ref());
    non_retryable_activity_cadence::register(registry.as_ref());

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
async fn test_activity_retries_then_succeeds() {
    FLAKY_ATTEMPTS.store(0, Ordering::SeqCst);

    let domain = format!("retry-success-domain-{}", Uuid::new_v4());
    let task_list = format!("retry-success-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("retry-success-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let worker = build_worker(&domain, &task_list, "retry-success-worker", service);
    worker.start().expect("failed to start worker");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            retry_success_workflow_cadence::NAME,
        ))
        .await
        .unwrap();

    let close = wait_for_close(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("workflow did not close in time");
    assert_eq!(
        close,
        EventType::WorkflowExecutionCompleted,
        "workflow should complete once the activity eventually succeeds"
    );

    // The activity body ran exactly three times (two failures + one success).
    assert_eq!(
        FLAKY_ATTEMPTS.load(Ordering::SeqCst),
        3,
        "the activity should have been retried until its third attempt"
    );

    // History evidences the retries: either multiple ActivityTaskStarted events
    // or a single one carrying a non-zero (0-based) attempt number.
    let history = get_history(&client, &domain, &workflow_id, &response.run_id).await;
    let started_count = history
        .events
        .iter()
        .filter(|e| e.event_type == EventType::ActivityTaskStarted)
        .count();
    let max_attempt = history
        .events
        .iter()
        .filter_map(|e| match &e.attributes {
            Some(EventAttributes::ActivityTaskStartedEventAttributes(attr)) => Some(attr.attempt),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    assert!(
        started_count >= 2 || max_attempt >= 1,
        "history should evidence activity retries (started_count={started_count}, max_attempt={max_attempt})"
    );

    worker.stop();
}

#[tokio::test]
async fn test_non_retryable_error_fails_without_retry() {
    NON_RETRYABLE_ATTEMPTS.store(0, Ordering::SeqCst);

    let domain = format!("non-retryable-domain-{}", Uuid::new_v4());
    let task_list = format!("non-retryable-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("non-retryable-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let worker = build_worker(&domain, &task_list, "non-retryable-worker", service);
    worker.start().expect("failed to start worker");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            non_retryable_workflow_cadence::NAME,
        ))
        .await
        .unwrap();

    let close = wait_for_close(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("workflow did not close in time");
    assert_eq!(
        close,
        EventType::WorkflowExecutionFailed,
        "a non-retryable activity error should fail the workflow"
    );

    // The activity ran exactly once — the server honored the non-retryable reason.
    assert_eq!(
        NON_RETRYABLE_ATTEMPTS.load(Ordering::SeqCst),
        1,
        "a non-retryable error must not be retried"
    );

    worker.stop();
}
