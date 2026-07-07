#![cfg(feature = "integration")]

//! Live memo + search-attribute round-trip integration test (issue #200).
//!
//! Every other live test hardcodes `memo: None` / `search_attributes: None`, so
//! nothing proves those fields reach the server and come back. This test starts
//! a workflow with a memo and one search attribute and asserts they round-trip
//! three ways:
//!
//! 1. The memo is visible to the running workflow through
//!    [`WorkflowContext::workflow_info`] — the workflow decodes and returns it,
//!    and the test asserts the completion result matches.
//! 2. The memo comes back through `DescribeWorkflowExecution`.
//! 3. The search attribute comes back through `DescribeWorkflowExecution`.
//!
//! The search-attribute *key* must be one the stock docker-compose Cadence
//! indexes without Elasticsearch; `CustomKeywordField` is registered by default.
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
//! cargo test -p crabdance --features integration --test search_attributes_memo_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEventFilterType, Memo, SearchAttributes, TaskList,
    TaskListKind, WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    DescribeWorkflowExecutionRequest, GetWorkflowExecutionHistoryRequest, RegisterDomainRequest,
    StartWorkflowExecutionRequest, WorkflowService,
};
use crabdance::worker::registry::{WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";
const MEMO_KEY: &str = "note";
const MEMO_VALUE: &str = "round-trip-me";
const SEARCH_ATTR_KEY: &str = "CustomKeywordField";
const SEARCH_ATTR_VALUE: &str = "memo-sa-test";

/// A workflow that reads its own memo from [`WorkflowInfo`] and returns the
/// decoded value of [`MEMO_KEY`], proving the memo reached workflow code.
#[workflow(name = "memo_echo")]
async fn memo_echo(ctx: WorkflowContext) -> Result<String, WorkflowError> {
    let memo = ctx
        .workflow_info()
        .memo
        .clone()
        .ok_or_else(|| WorkflowError::execution_failed("WorkflowInfo carried no memo"))?;
    let bytes = memo
        .get(MEMO_KEY)
        .ok_or_else(|| WorkflowError::execution_failed("memo missing the expected key"))?;
    let value: String =
        serde_json::from_slice(bytes).map_err(WorkflowError::execution_failed_error)?;
    Ok(value)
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
        description: Some("Memo + search-attribute round-trip test domain".to_string()),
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

/// Wait for the workflow to complete and return its result payload.
async fn wait_for_completion(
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
            wait_for_new_event: false,
            history_event_filter_type: Some(HistoryEventFilterType::AllEvent),
            skip_archival: true,
            query_consistency_level: None,
        };
        if let Ok(response) = client.get_workflow_execution_history(request).await {
            if let Some(history) = response.history {
                for event in history.events {
                    if event.event_type == EventType::WorkflowExecutionCompleted {
                        if let Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(
                            attr,
                        )) = event.attributes
                        {
                            return Some(attr.result.unwrap_or_default());
                        }
                    }
                    if event.event_type == EventType::WorkflowExecutionFailed {
                        panic!("memo_echo workflow failed unexpectedly");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

#[tokio::test]
async fn test_memo_and_search_attribute_round_trip() {
    let domain_name = format!("memo-sa-domain-{}", Uuid::new_v4());
    let task_list = format!("memo-sa-tl-{}", Uuid::new_v4());
    let workflow_id = format!("memo-sa-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain_name).await.unwrap();
    register_domain_and_wait(&client, &domain_name)
        .await
        .unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    memo_echo_cadence::register(registry.as_ref());

    let worker = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "memo-sa-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("failed to start worker");

    // Memo and search-attribute values are stored as JSON-encoded bytes, matching
    // how Cadence frames both fields on the wire.
    let memo_bytes = serde_json::to_vec(MEMO_VALUE).unwrap();
    let sa_bytes = serde_json::to_vec(SEARCH_ATTR_VALUE).unwrap();

    let mut memo_fields = HashMap::new();
    memo_fields.insert(MEMO_KEY.to_string(), memo_bytes.clone());
    let mut indexed_fields = HashMap::new();
    indexed_fields.insert(SEARCH_ATTR_KEY.to_string(), sa_bytes.clone());

    let start_request = StartWorkflowExecutionRequest {
        domain: domain_name.clone(),
        workflow_id: workflow_id.clone(),
        workflow_type: Some(WorkflowType {
            name: memo_echo_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.clone(),
            kind: TaskListKind::Normal,
        }),
        input: None,
        execution_start_to_close_timeout_seconds: Some(600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "memo-sa-test".to_string(),
        request_id: Uuid::new_v4().to_string(),
        workflow_id_reuse_policy: None,
        retry_policy: None,
        cron_schedule: None,
        memo: Some(Memo {
            fields: memo_fields,
        }),
        search_attributes: Some(SearchAttributes { indexed_fields }),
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
        .expect("start workflow with memo + search attribute");

    // (1) The memo reached workflow code: the completion result is the decoded
    // memo value read from WorkflowInfo.
    let result = wait_for_completion(
        &client,
        &domain_name,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("memo_echo workflow timed out");
    let echoed: String = serde_json::from_slice(&result).expect("decode workflow result");
    assert_eq!(
        echoed, MEMO_VALUE,
        "WorkflowInfo did not carry the memo through to workflow code"
    );

    // (2) + (3) The memo and search attribute round-trip through the describe API.
    let describe = client
        .describe_workflow_execution(DescribeWorkflowExecutionRequest {
            domain: domain_name.clone(),
            execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: response.run_id.clone(),
            }),
            query_consistency_level: None,
        })
        .await
        .expect("describe workflow execution");

    let info = describe
        .workflow_execution_info
        .expect("describe returns workflow execution info");

    let described_memo = info.memo.expect("describe returns the memo");
    assert_eq!(
        described_memo.fields.get(MEMO_KEY),
        Some(&memo_bytes),
        "memo did not round-trip through describe"
    );

    let described_sa = info
        .search_attributes
        .expect("describe returns the search attributes");
    assert!(
        described_sa.indexed_fields.contains_key(SEARCH_ATTR_KEY),
        "search attribute key {SEARCH_ATTR_KEY} did not round-trip through describe"
    );
    let described_sa_value: String =
        serde_json::from_slice(&described_sa.indexed_fields[SEARCH_ATTR_KEY])
            .expect("decode described search-attribute value");
    assert_eq!(
        described_sa_value, SEARCH_ATTR_VALUE,
        "search-attribute value did not round-trip through describe"
    );

    worker.stop();
}
