#![cfg(feature = "integration")]

//! Live signal-with-start integration test (issue #199).
//!
//! `signal_with_start_workflow_execution` had no coverage anywhere. It is a
//! distinct start path with idempotent start-or-signal semantics: the first call
//! starts the run and delivers a signal; a second call against the same
//! workflow ID only signals the existing run without starting a new execution.
//!
//! This test calls signal-with-start twice with the same workflow ID and
//! asserts:
//!
//! * both calls return the *same* run ID (no new execution on the second call),
//! * the workflow observes both signals (exactly two `WorkflowExecutionSignaled`
//!   events and a single `WorkflowExecutionStarted`), and
//! * the final result sums both signal payloads.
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
//!     --test signal_with_start_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution,
    WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest,
    SignalWithStartWorkflowExecutionRequest, WorkflowService,
};
use crabdance::worker::registry::{WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Empty {}

/// Collects two `add` signals, sums their payloads, and returns the total.
#[workflow(name = "signal_collector")]
async fn signal_collector(ctx: WorkflowContext, _input: Empty) -> Result<u32, WorkflowError> {
    let mut adds = ctx.get_signal_channel("add");
    let mut sum = 0u32;
    for _ in 0..2 {
        match adds.recv().await {
            Some(bytes) => {
                let value: u32 = serde_json::from_slice(&bytes)
                    .map_err(|e| WorkflowError::message(format!("decode add signal: {e}")))?;
                sum += value;
            }
            None => break,
        }
    }
    Ok(sum)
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
        description: Some("Signal-with-start integration test domain".to_string()),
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

fn signal_with_start_request(
    domain: &str,
    task_list: &str,
    workflow_id: &str,
    add_value: u32,
) -> SignalWithStartWorkflowExecutionRequest {
    SignalWithStartWorkflowExecutionRequest {
        domain: domain.to_string(),
        workflow_id: workflow_id.to_string(),
        workflow_type: Some(WorkflowType {
            name: signal_collector_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.to_string(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(&Empty {}).unwrap()),
        execution_start_to_close_timeout_seconds: Some(3600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "signal-with-start-test".to_string(),
        request_id: Uuid::new_v4().to_string(),
        workflow_id_reuse_policy: None,
        signal_name: "add".to_string(),
        signal_input: Some(serde_json::to_vec(&add_value).unwrap()),
        retry_policy: None,
        cron_schedule: None,
        memo: None,
        search_attributes: None,
        header: None,
        delay_start_seconds: None,
        jitter_start_seconds: None,
    }
}

/// Poll for the workflow's completion result.
async fn wait_for_completion_result(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) -> Option<Vec<u8>> {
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
                for event in history.events {
                    if let Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(attr)) =
                        event.attributes
                    {
                        return Some(attr.result.unwrap_or_default());
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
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

// ============================================================================
// Test
// ============================================================================

#[tokio::test]
async fn test_signal_with_start_starts_then_signals_same_run() {
    let domain = format!("signal-with-start-domain-{}", Uuid::new_v4());
    let task_list = format!("signal-with-start-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("signal-with-start-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let registry = Arc::new(WorkflowRegistry::new());
    signal_collector_cadence::register(registry.as_ref());
    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "signal-with-start-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    );
    worker.start().expect("failed to start worker");

    // First call: starts the run AND delivers the first `add` signal (10).
    let first = client
        .signal_with_start_workflow_execution(signal_with_start_request(
            &domain,
            &task_list,
            &workflow_id,
            10,
        ))
        .await
        .expect("first signal-with-start failed");
    assert!(!first.run_id.is_empty(), "first call must return a run id");

    // Second call: workflow already running, so this only signals it (32).
    let second = client
        .signal_with_start_workflow_execution(signal_with_start_request(
            &domain,
            &task_list,
            &workflow_id,
            32,
        ))
        .await
        .expect("second signal-with-start failed");

    // The second call must target the same run — no new execution was started.
    assert_eq!(
        first.run_id, second.run_id,
        "the second signal-with-start must signal the existing run, not start a new one"
    );

    // The workflow sums both signal payloads (10 + 32 = 42).
    let result = wait_for_completion_result(
        &client,
        &domain,
        &workflow_id,
        &first.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("workflow did not complete in time");
    let sum: u32 = serde_json::from_slice(&result).expect("decode workflow result");
    assert_eq!(sum, 42, "the workflow must observe both signal payloads");

    // Exactly one start and two signals recorded on the single run.
    let history = get_history(&client, &domain, &workflow_id, &first.run_id).await;
    let started = history
        .events
        .iter()
        .filter(|e| e.event_type == EventType::WorkflowExecutionStarted)
        .count();
    let signaled = history
        .events
        .iter()
        .filter(|e| e.event_type == EventType::WorkflowExecutionSignaled)
        .count();
    assert_eq!(started, 1, "exactly one execution should have started");
    assert_eq!(
        signaled, 2,
        "both signals should be recorded on the same run"
    );

    worker.stop();
}
