#![cfg(feature = "integration")]

//! Four smaller live-coverage scenarios (issue #201), bundled into one file:
//!
//! 1. **Query reject conditions** — a query with the `NotOpen` reject condition
//!    is accepted while the workflow is open and rejected (with the closed
//!    status) once it has completed.
//! 2. **Cron** — a `* * * * *` cron workflow runs at least twice, and each run
//!    only succeeds when the cron string is visible in `WorkflowInfo` (the
//!    workflow fails the run otherwise, so two clean runs prove visibility).
//! 3. **`side_effect` replay stability** — a workflow mints a UUID via
//!    `ctx.side_effect`, the worker is restarted mid-flight to force a
//!    full-history replay, and the same UUID reappears (the closure runs exactly
//!    once; the replayed run returns the recorded marker value).
//! 4. **`get_version` replay** — a workflow takes a `get_version` branch, the
//!    worker is restarted mid-flight to force a replay across that branch, and
//!    the run completes deterministically with the recorded version.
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
//! cargo test -p crabdance --features integration --test smaller_scenarios_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use uuid::Uuid;

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEvent, HistoryEventFilterType, QueryRejectCondition,
    TaskList, TaskListKind, WorkflowExecution, WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, QueryWorkflowRequest, RegisterDomainRequest,
    SignalWorkflowExecutionRequest, StartWorkflowExecutionRequest,
    TerminateWorkflowExecutionRequest, WorkflowExecutionCloseStatus, WorkflowQuery,
    WorkflowService,
};
use crabdance::worker::registry::{Workflow, WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Registry, Worker, WorkerOptions};
use crabdance::workflow::{workflow, WorkflowContext, DEFAULT_VERSION};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";
const CRON_SCHEDULE: &str = "* * * * *";

// ============================================================================
// Shared helpers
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
        description: Some("smaller-scenarios integration test domain".to_string()),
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
    cron_schedule: Option<String>,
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
        input: None,
        execution_start_to_close_timeout_seconds: Some(600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "smaller-scenarios-test".to_string(),
        request_id: Uuid::new_v4().to_string(),
        workflow_id_reuse_policy: None,
        retry_policy: None,
        cron_schedule,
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

async fn fetch_history(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
) -> Vec<HistoryEvent> {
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
    match client.get_workflow_execution_history(request).await {
        Ok(response) => response.history.map(|h| h.events).unwrap_or_default(),
        Err(_) => Vec::new(),
    }
}

/// Wait until the workflow's history contains an event of `event_type`.
async fn wait_for_event(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    event_type: EventType,
    timeout: Duration,
) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if fetch_history(client, domain, workflow_id, run_id)
            .await
            .iter()
            .any(|e| e.event_type == event_type)
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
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
        for event in fetch_history(client, domain, workflow_id, run_id).await {
            if event.event_type == EventType::WorkflowExecutionCompleted {
                if let Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(attr)) =
                    event.attributes
                {
                    return Some(attr.result.unwrap_or_default());
                }
            }
            if event.event_type == EventType::WorkflowExecutionFailed {
                panic!("workflow failed unexpectedly");
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn send_signal(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    signal_name: &str,
) {
    client
        .signal_workflow_execution(SignalWorkflowExecutionRequest {
            domain: domain.to_string(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
            }),
            signal_name: signal_name.to_string(),
            input: Some(vec![]),
            identity: "smaller-scenarios-test".to_string(),
            request_id: Uuid::new_v4().to_string(),
            control: None,
        })
        .await
        .expect("send signal");
}

// ============================================================================
// (1) Query reject conditions
// ============================================================================

/// A workflow that registers a query handler and blocks on a signal, so a query
/// can be issued both while it is open and after it has completed.
#[workflow(name = "query_target")]
async fn query_target(ctx: WorkflowContext) -> Result<String, WorkflowError> {
    ctx.set_query_handler("state", |_args| {
        Ok(serde_json::to_vec("running").expect("encode query result"))
    });
    let mut go = ctx.get_signal_channel("go");
    go.recv().await;
    Ok("done".to_string())
}

#[tokio::test]
async fn test_query_reject_condition_rejected_on_closed_accepted_on_open() {
    let domain = format!("query-reject-domain-{}", Uuid::new_v4());
    let task_list = format!("query-reject-tl-{}", Uuid::new_v4());
    let workflow_id = format!("query-reject-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    query_target_cadence::register(registry.as_ref());
    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "query-reject-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("start worker");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            query_target_cadence::NAME,
            None,
        ))
        .await
        .unwrap();

    // Let the first decision task run so the query handler is registered.
    assert!(
        wait_for_event(
            &client,
            &domain,
            &workflow_id,
            &response.run_id,
            EventType::DecisionTaskCompleted,
            Duration::from_secs(30),
        )
        .await,
        "first decision task never completed"
    );

    let make_query = || QueryWorkflowRequest {
        domain: domain.clone(),
        execution: Some(WorkflowExecution {
            workflow_id: workflow_id.clone(),
            run_id: response.run_id.clone(),
        }),
        query: Some(WorkflowQuery {
            query_type: "state".to_string(),
            query_args: None,
        }),
        query_consistency_level: None,
        query_reject_condition: Some(QueryRejectCondition::NotOpen),
    };

    // While OPEN: NotOpen does not apply, so the query is accepted.
    let open_response = client
        .query_workflow(make_query())
        .await
        .expect("query an open workflow");
    assert!(
        open_response.query_rejected.is_none(),
        "open workflow must not be rejected by NotOpen, got {:?}",
        open_response.query_rejected
    );
    assert!(
        open_response.query_result.is_some(),
        "open workflow query should return a result"
    );

    // Drive the workflow to completion.
    send_signal(&client, &domain, &workflow_id, &response.run_id, "go").await;
    wait_for_completion(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(30),
    )
    .await
    .expect("query_target timed out");

    // While CLOSED: NotOpen applies, so the query is rejected with the closed status.
    let closed_response = client
        .query_workflow(make_query())
        .await
        .expect("query a closed workflow");
    let rejected = closed_response
        .query_rejected
        .expect("closed workflow must be rejected under NotOpen");
    assert_eq!(
        rejected.close_status,
        Some(WorkflowExecutionCloseStatus::Completed),
        "rejection should carry the Completed close status"
    );

    worker.stop();
}

// ============================================================================
// (2) Cron
// ============================================================================

/// A cron workflow that only succeeds when its cron string is visible in
/// `WorkflowInfo`; otherwise it fails the run, which the test would observe as a
/// `WorkflowExecutionFailed` event.
#[workflow(name = "cron_target")]
async fn cron_target(ctx: WorkflowContext) -> Result<String, WorkflowError> {
    match ctx.workflow_info().cron_schedule.as_deref() {
        Some(cron) if cron == CRON_SCHEDULE => Ok(cron.to_string()),
        other => Err(WorkflowError::execution_failed(format!(
            "cron schedule not visible in WorkflowInfo: {other:?}"
        ))),
    }
}

/// Find a run's terminal (close) event type and, for continue-as-new, the next
/// run id. Returns `None` while the run is still open.
async fn run_terminal(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
) -> Option<(EventType, Option<String>)> {
    for event in fetch_history(client, domain, workflow_id, run_id).await {
        match event.event_type {
            EventType::WorkflowExecutionContinuedAsNew => {
                let next = match event.attributes {
                    Some(EventAttributes::WorkflowExecutionContinuedAsNewEventAttributes(attr)) => {
                        Some(attr.new_execution_run_id)
                    }
                    _ => None,
                };
                return Some((EventType::WorkflowExecutionContinuedAsNew, next));
            }
            EventType::WorkflowExecutionCompleted
            | EventType::WorkflowExecutionFailed
            | EventType::WorkflowExecutionTimedOut
            | EventType::WorkflowExecutionCanceled
            | EventType::WorkflowExecutionTerminated => {
                return Some((event.event_type, None));
            }
            _ => {}
        }
    }
    None
}

async fn wait_run_terminal(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) -> (EventType, Option<String>) {
    let start = std::time::Instant::now();
    loop {
        if let Some(result) = run_terminal(client, domain, workflow_id, run_id).await {
            return result;
        }
        assert!(
            start.elapsed() < timeout,
            "run {run_id} did not reach a terminal state in time"
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn test_cron_schedule_runs_twice() {
    let domain = format!("cron-domain-{}", Uuid::new_v4());
    let task_list = format!("cron-tl-{}", Uuid::new_v4());
    let workflow_id = format!("cron-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    cron_target_cadence::register(registry.as_ref());
    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "cron-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("start worker");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            cron_target_cadence::NAME,
            Some(CRON_SCHEDULE.to_string()),
        ))
        .await
        .unwrap();

    // Run 1: a cron run that sees its cron string continues as new (success).
    let (kind1, next_run) = wait_run_terminal(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        // The first run fires immediately; allow generous slack.
        Duration::from_secs(90),
    )
    .await;
    assert_eq!(
        kind1,
        EventType::WorkflowExecutionContinuedAsNew,
        "cron run 1 should continue as new (proving the cron string was visible)"
    );
    let run2 = next_run.expect("cron run 1 should link to the next run id");

    // Run 2: the next cron run fires at the next minute boundary and likewise
    // succeeds, proving two clean runs with the cron string visible each time.
    let (kind2, _) = wait_run_terminal(
        &client,
        &domain,
        &workflow_id,
        &run2,
        Duration::from_secs(150),
    )
    .await;
    assert_eq!(
        kind2,
        EventType::WorkflowExecutionContinuedAsNew,
        "cron run 2 should also continue as new (proving cron-string visibility on the second run)"
    );

    // Terminate the perpetual cron chain so it does not keep firing every minute.
    let _ = client
        .terminate_workflow_execution(TerminateWorkflowExecutionRequest {
            domain: domain.clone(),
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: String::new(),
            }),
            reason: Some("cron test finished".to_string()),
            details: None,
            identity: "smaller-scenarios-test".to_string(),
            first_execution_run_id: None,
        })
        .await;

    worker.stop();
}

// ============================================================================
// (3) side_effect replay stability
// ============================================================================

/// A workflow that mints a UUID via `ctx.side_effect` (recording every real
/// closure invocation into a shared sink so the test can prove the closure runs
/// exactly once), then blocks on a signal so the worker can be restarted to
/// force a full-history replay before it returns the UUID.
#[derive(Clone)]
struct SideEffectWorkflow {
    sink: Arc<Mutex<Vec<String>>>,
}

impl Workflow for SideEffectWorkflow {
    fn execute(
        &self,
        ctx: WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
        let sink = self.sink.clone();
        Box::pin(async move {
            let uuid = ctx
                .side_effect({
                    let sink = sink.clone();
                    move || {
                        let generated = Uuid::new_v4().to_string();
                        sink.lock().unwrap().push(generated.clone());
                        generated
                    }
                })
                .await;
            let mut go = ctx.get_signal_channel("go");
            go.recv().await;
            serde_json::to_vec(&uuid).map_err(WorkflowError::execution_failed_error)
        })
    }
}

#[tokio::test]
async fn test_side_effect_stable_across_worker_restart() {
    let domain = format!("side-effect-domain-{}", Uuid::new_v4());
    let task_list = format!("side-effect-tl-{}", Uuid::new_v4());
    let workflow_id = format!("side-effect-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    // The sink is shared by every worker instance so the test can see how many
    // times the side-effect closure actually ran across the restart.
    let sink = Arc::new(Mutex::new(Vec::<String>::new()));
    let make_worker = |identity: &str| {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "side_effect_target",
            Box::new(SideEffectWorkflow { sink: sink.clone() }),
        );
        CadenceWorker::new(
            &domain,
            &task_list,
            WorkerOptions {
                identity: identity.to_string(),
                disable_sticky_execution: true,
                ..Default::default()
            },
            registry,
            service.clone(),
        )
    };

    let worker1 = make_worker("side-effect-worker-1");
    worker1.start().expect("start worker 1");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            "side_effect_target",
            None,
        ))
        .await
        .unwrap();

    // The side-effect marker is recorded on the first decision task.
    assert!(
        wait_for_event(
            &client,
            &domain,
            &workflow_id,
            &response.run_id,
            EventType::MarkerRecorded,
            Duration::from_secs(30),
        )
        .await,
        "side-effect marker was never recorded"
    );

    // Restart the worker: worker 2 has no in-memory state, so the signal-driven
    // decision task forces a full-history replay of the recorded marker.
    worker1.stop();
    let worker2 = make_worker("side-effect-worker-2");
    worker2.start().expect("start worker 2");

    send_signal(&client, &domain, &workflow_id, &response.run_id, "go").await;
    let result = wait_for_completion(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(30),
    )
    .await
    .expect("side_effect workflow timed out");
    let returned: String = serde_json::from_slice(&result).expect("decode result");

    let recorded = sink.lock().unwrap().clone();
    assert_eq!(
        recorded.len(),
        1,
        "the side-effect closure must run exactly once (not on replay), ran {} times",
        recorded.len()
    );
    assert_eq!(
        returned, recorded[0],
        "the replayed run must return the same UUID the side effect first produced"
    );

    worker2.stop();
}

// ============================================================================
// (4) get_version replay
// ============================================================================

/// A workflow that pins a version via `get_version` (recording a version marker
/// on first execution), then blocks on a signal so the worker can be restarted
/// to force a replay across the versioned branch before it returns the version.
#[workflow(name = "get_version_target")]
async fn get_version_target(ctx: WorkflowContext) -> Result<i32, WorkflowError> {
    let version = ctx.get_version("add-step", DEFAULT_VERSION, 1);
    // A branch keyed off the version — replay must take the identical branch.
    let branch = if version >= 1 { "new" } else { "old" };
    let mut go = ctx.get_signal_channel("go");
    go.recv().await;
    if branch != "new" {
        return Err(WorkflowError::execution_failed(
            "get_version returned an unexpected branch",
        ));
    }
    Ok(version)
}

#[tokio::test]
async fn test_get_version_deterministic_across_worker_restart() {
    let domain = format!("get-version-domain-{}", Uuid::new_v4());
    let task_list = format!("get-version-tl-{}", Uuid::new_v4());
    let workflow_id = format!("get-version-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let make_worker = |identity: &str| {
        let registry = Arc::new(WorkflowRegistry::new());
        get_version_target_cadence::register(registry.as_ref());
        CadenceWorker::new(
            &domain,
            &task_list,
            WorkerOptions {
                identity: identity.to_string(),
                disable_sticky_execution: true,
                ..Default::default()
            },
            registry,
            service.clone(),
        )
    };

    let worker1 = make_worker("get-version-worker-1");
    worker1.start().expect("start worker 1");

    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            get_version_target_cadence::NAME,
            None,
        ))
        .await
        .unwrap();

    // The version marker is recorded on the first decision task.
    assert!(
        wait_for_event(
            &client,
            &domain,
            &workflow_id,
            &response.run_id,
            EventType::MarkerRecorded,
            Duration::from_secs(30),
        )
        .await,
        "version marker was never recorded"
    );

    // Restart the worker so the signal-driven decision task replays the recorded
    // version from full history.
    worker1.stop();
    let worker2 = make_worker("get-version-worker-2");
    worker2.start().expect("start worker 2");

    send_signal(&client, &domain, &workflow_id, &response.run_id, "go").await;
    let result = wait_for_completion(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(30),
    )
    .await
    .expect("get_version workflow timed out");
    let version: i32 = serde_json::from_slice(&result).expect("decode version");
    assert_eq!(
        version, 1,
        "get_version must replay the recorded version deterministically"
    );

    worker2.stop();
}
