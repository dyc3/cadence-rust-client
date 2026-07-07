#![cfg(feature = "integration")]

//! Live continue-as-new integration test (issue #196).
//!
//! Continue-as-new only had offline (driver/testsuite/replay) coverage and a
//! never-run example. This exercises the real run-ID chaining and history
//! truncation against a live Cadence server:
//!
//! * A workflow continues-as-new twice (three runs total), carrying an
//!   incrementing counter across each hop.
//! * The test follows the `new_execution_run_id` chain, asserts the run ID
//!   changed on the first hop, and asserts the final run completes with the
//!   accumulated counter passed through continue-as-new.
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
//!     --test continue_as_new_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEvent, HistoryEventFilterType, TaskList, TaskListKind,
    WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, StartWorkflowExecutionRequest,
    WorkflowService,
};
use crabdance::worker::registry::{WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, ContinueAsNewOptions, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

// ============================================================================
// Data model + workflow
// ============================================================================

/// State carried across each continue-as-new hop. `iteration` accumulates; the
/// workflow stops (and returns it) once it reaches `total`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CounterState {
    iteration: u32,
    total: u32,
    task_list: String,
}

#[workflow(name = "continue_as_new_counter")]
async fn continue_as_new_counter(
    ctx: WorkflowContext,
    input: CounterState,
) -> Result<u32, WorkflowError> {
    if input.iteration < input.total {
        let next = CounterState {
            iteration: input.iteration + 1,
            total: input.total,
            task_list: input.task_list.clone(),
        };
        let carried = serde_json::to_vec(&next)
            .map_err(|e| WorkflowError::message(format!("encode continue-as-new args: {e}")))?;
        let opts = ContinueAsNewOptions {
            task_list: input.task_list.clone(),
            execution_start_to_close_timeout: Duration::from_secs(3600),
            task_start_to_close_timeout: Duration::from_secs(10),
            ..Default::default()
        };
        // `continue_as_new` diverges (`-> !`): it closes this run as
        // ContinuedAsNew and never returns, so it is the tail expression.
        ctx.continue_as_new("continue_as_new_counter", Some(carried), opts)
            .await
    } else {
        // Final run: report the accumulated counter that survived every hop.
        Ok(input.iteration)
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
        description: Some("Continue-as-new integration test domain".to_string()),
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

/// Poll a run's history until it closes, returning the full close event.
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
async fn test_continue_as_new_chains_run_ids_and_carries_state() {
    let domain = format!("continue-as-new-domain-{}", Uuid::new_v4());
    let task_list = format!("continue-as-new-task-list-{}", Uuid::new_v4());
    let workflow_id = format!("continue-as-new-workflow-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());
    let registry = Arc::new(WorkflowRegistry::new());
    continue_as_new_counter_cadence::register(registry.as_ref());
    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "continue-as-new-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    );
    worker.start().expect("failed to start worker");

    // Two hops: iteration 0 -> 1 -> 2, stopping when iteration == total (2).
    let total = 2u32;
    let input = CounterState {
        iteration: 0,
        total,
        task_list: task_list.clone(),
    };
    let response = client
        .start_workflow_execution(StartWorkflowExecutionRequest {
            domain: domain.clone(),
            workflow_id: workflow_id.clone(),
            workflow_type: Some(WorkflowType {
                name: continue_as_new_counter_cadence::NAME.to_string(),
            }),
            task_list: Some(TaskList {
                name: task_list.clone(),
                kind: TaskListKind::Normal,
            }),
            input: Some(serde_json::to_vec(&input).unwrap()),
            execution_start_to_close_timeout_seconds: Some(3600),
            task_start_to_close_timeout_seconds: Some(10),
            identity: "continue-as-new-test".to_string(),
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

    // Follow the run-ID chain until a run completes.
    let mut run_ids = vec![response.run_id.clone()];
    let mut current = response.run_id.clone();
    let final_result: Option<Vec<u8>> = loop {
        let event = wait_for_close_event(
            &client,
            &domain,
            &workflow_id,
            &current,
            Duration::from_secs(60),
        )
        .await
        .expect("run did not close in time");

        match event.attributes {
            Some(EventAttributes::WorkflowExecutionContinuedAsNewEventAttributes(attr)) => {
                let next = attr.new_execution_run_id.clone();
                assert!(!next.is_empty(), "continue-as-new must carry a new run id");
                run_ids.push(next.clone());
                current = next;
            }
            Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(attr)) => {
                break attr.result.clone();
            }
            other => panic!("unexpected terminal event: {other:?}"),
        }
    };

    // At least one continue-as-new hop happened, and the run id changed on it.
    assert!(
        run_ids.len() >= 2,
        "expected at least one continue-as-new hop, got run ids {run_ids:?}"
    );
    assert_ne!(
        run_ids[0], run_ids[1],
        "the run id must change across a continue-as-new hop"
    );
    // With `total == 2` there are exactly two hops (three runs).
    assert_eq!(run_ids.len(), (total + 1) as usize, "run ids: {run_ids:?}");

    // The final run's result reflects the state carried through every hop.
    let final_bytes = final_result.expect("final run must carry a result");
    let final_counter: u32 =
        serde_json::from_slice(&final_bytes).expect("decode final counter result");
    assert_eq!(
        final_counter, total,
        "final result must equal the accumulated counter carried through continue-as-new"
    );

    worker.stop();
}
