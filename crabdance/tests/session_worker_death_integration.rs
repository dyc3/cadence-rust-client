#![cfg(feature = "integration")]

//! Session worker-death integration test (issue #150, item 5).
//!
//! Verifies worker-death detection end-to-end against a live Cadence server with
//! a two-worker, single-process setup:
//!
//! 1. Worker A hosts only the workflow (decision) side.
//! 2. Worker B is a session worker running on its **own Tokio runtime**; the
//!    workflow establishes a session on it (long-running, heartbeating creation
//!    activity).
//! 3. The test *kills* worker B by shutting its runtime down abruptly
//!    (`shutdown_background`), dropping the creation-activity task mid-flight —
//!    no cancel/failure response is sent, exactly like a process kill. The
//!    server then fails the creation activity with a heartbeat timeout.
//! 4. The workflow observes the session transition to Failed,
//!    `execute_activity_in_session` surfaces the session-failed error without
//!    scheduling anything, and — the slot having been freed server-side — a
//!    replacement session worker C can establish a fresh session that runs an
//!    activity and completes.
//! 5. After completion, the built-in `__open_sessions` query answers with an
//!    empty list (the failed session is pruned, the completed one removed).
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
//! cargo test -p crabdance --features integration --test session_worker_death_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crabdance::activity::{activity, ActivityContext};
use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::{ActivityOptions, QUERY_TYPE_OPEN_SESSIONS};
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution,
    WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, QueryWorkflowRequest, RegisterDomainRequest,
    StartWorkflowExecutionRequest, WorkflowQuery, WorkflowService,
};
use crabdance::worker::registry::{ActivityError, WorkflowError};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{
    is_session_failed_error, workflow, SessionOptions, SessionState, WorkflowContext,
};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionInput {
    payload: String,
}

#[activity(name = "process_in_session")]
async fn process_in_session(
    _ctx: &ActivityContext,
    input: SessionInput,
) -> Result<String, ActivityError> {
    Ok(format!("processed: {}", input.payload))
}

fn session_options() -> SessionOptions {
    SessionOptions {
        execution_timeout: Duration::from_secs(300),
        creation_timeout: Duration::from_secs(60),
        // Short heartbeat timeout so the server detects the killed worker fast.
        heartbeat_timeout: Duration::from_secs(5),
    }
}

fn in_session_activity_options() -> ActivityOptions {
    ActivityOptions {
        start_to_close_timeout: Duration::from_secs(30),
        schedule_to_start_timeout: Duration::from_secs(30),
        ..Default::default()
    }
}

#[workflow(name = "session_worker_death_workflow")]
async fn session_worker_death_workflow(
    ctx: WorkflowContext,
    input: SessionInput,
) -> Result<String, WorkflowError> {
    // Session 1: established on worker B, which the test then kills.
    let session = ctx
        .create_session("", session_options())
        .await
        .map_err(|e| WorkflowError::message(format!("create_session failed: {e}")))?;

    // Wait for worker death to surface: the creation activity stops
    // heartbeating, the server fails it with a heartbeat timeout, and the
    // session transitions Open -> Failed at the next state observation.
    let mut failed = false;
    for _ in 0..45 {
        ctx.sleep(Duration::from_secs(2)).await;
        if session.state() == SessionState::Failed {
            failed = true;
            break;
        }
    }
    if !failed {
        return Err(WorkflowError::message(
            "session did not fail after its worker was killed",
        ));
    }

    // The failed session refuses new work with the typed session-failed error
    // (Go's ErrSessionFailed) without scheduling anything.
    let err = match ctx
        .execute_activity_in_session(
            &session,
            "process_in_session",
            Some(serde_json::to_vec(&input).unwrap()),
            in_session_activity_options(),
        )
        .await
    {
        Ok(_) => {
            return Err(WorkflowError::message(
                "activity must not run on a failed session",
            ))
        }
        Err(e) => e,
    };
    if !is_session_failed_error(&err) {
        return Err(WorkflowError::message(format!(
            "expected the session-failed error, got: {err}"
        )));
    }

    // Session 2: the dead worker's slot is free server-side, so the replacement
    // session worker C establishes a fresh session that works end-to-end.
    let session2 = ctx
        .create_session("", session_options())
        .await
        .map_err(|e| WorkflowError::message(format!("recreate after worker death failed: {e}")))?;
    let result_bytes = ctx
        .execute_activity_in_session(
            &session2,
            "process_in_session",
            Some(serde_json::to_vec(&input).unwrap()),
            in_session_activity_options(),
        )
        .await
        .map_err(|e| WorkflowError::message(format!("second session activity failed: {e}")))?;
    ctx.complete_session(&session2).await;

    let result: String = serde_json::from_slice(&result_bytes)
        .map_err(|e| WorkflowError::message(format!("decode session activity result: {e}")))?;
    Ok(format!("failed-then-recovered:{result}"))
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
        description: Some("Session worker-death integration test domain".to_string()),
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

fn registry_with_session_workflow() -> Arc<crabdance::worker::registry::WorkflowRegistry> {
    let registry = Arc::new(crabdance::worker::registry::WorkflowRegistry::new());
    session_worker_death_workflow_cadence::register(registry.as_ref());
    process_in_session_cadence::register(registry.as_ref());
    registry
}

/// Fetch the workflow's history events (single page is plenty here).
async fn fetch_history(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
) -> Vec<crabdance::proto::shared::HistoryEvent> {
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

/// Wait until the session-creation response signal reaches the workflow — the
/// session is established on the session worker.
async fn wait_for_session_established(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        let events = fetch_history(client, domain, workflow_id, run_id).await;
        if events
            .iter()
            .any(|e| e.event_type == EventType::WorkflowExecutionSignaled)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    panic!("session was never established (no creation-response signal observed)");
}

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
                if let Some(EventAttributes::WorkflowExecutionFailedEventAttributes(attr)) =
                    event.attributes
                {
                    panic!(
                        "session worker-death workflow failed: {:?} {:?}",
                        attr.reason,
                        attr.details
                            .as_deref()
                            .map(String::from_utf8_lossy)
                            .unwrap_or_default()
                    );
                }
                panic!("session worker-death workflow failed");
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test]
async fn test_session_fails_when_session_worker_is_killed() {
    let domain_name = format!("session-death-domain-{}", Uuid::new_v4());
    let task_list = format!("session-death-tl-{}", Uuid::new_v4());
    let workflow_id = format!("session-death-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain_name).await.unwrap();
    register_domain_and_wait(&client, &domain_name)
        .await
        .unwrap();

    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    // Worker A: workflow (decision) side only — no activity pollers, no session
    // worker — so the session can only live on worker B.
    let worker_a = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "death-test-workflow-worker".to_string(),
            disable_sticky_execution: true,
            disable_activity_worker: true,
            ..Default::default()
        },
        registry_with_session_workflow(),
        service.clone(),
    );
    worker_a.start().expect("failed to start workflow worker");

    // Worker B: the killable session worker, on its own runtime so the test can
    // drop all of its tasks abruptly (a single-process stand-in for `kill -9`).
    let rt_b = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build session worker runtime");
    let worker_b = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "death-test-session-worker-b".to_string(),
            disable_workflow_worker: true,
            enable_session_worker: true,
            max_concurrent_session_execution_size: 2,
            ..Default::default()
        },
        registry_with_session_workflow(),
        service.clone(),
    );
    {
        // Enter runtime B so the worker's tasks are spawned onto it.
        let _guard = rt_b.enter();
        worker_b.start().expect("failed to start session worker B");
    }

    let input = SessionInput {
        payload: "hello".to_string(),
    };
    let start_request = StartWorkflowExecutionRequest {
        domain: domain_name.clone(),
        workflow_id: workflow_id.clone(),
        workflow_type: Some(WorkflowType {
            name: session_worker_death_workflow_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.clone(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(&input).unwrap()),
        execution_start_to_close_timeout_seconds: Some(3600),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "session-death-test".to_string(),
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
    println!(
        "started: domain={domain_name} workflow_id={workflow_id} run_id={}",
        response.run_id
    );

    // Wait until the session is established on worker B (the creation activity
    // signalled the workflow), then kill B: drop its runtime without letting any
    // in-flight task respond, so the creation activity simply stops heartbeating.
    wait_for_session_established(
        &client,
        &domain_name,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await;
    rt_b.shutdown_background();
    drop(worker_b);

    // Worker C: the replacement session worker the second session lands on.
    let worker_c = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "death-test-session-worker-c".to_string(),
            disable_workflow_worker: true,
            enable_session_worker: true,
            max_concurrent_session_execution_size: 2,
            ..Default::default()
        },
        registry_with_session_workflow(),
        service.clone(),
    );
    worker_c
        .start()
        .expect("failed to start replacement session worker C");

    // The workflow observes the heartbeat-timed-out creation activity, marks the
    // session failed, verifies the session-failed error, then recovers on C.
    let result = wait_for_completion(
        &client,
        &domain_name,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(180),
    )
    .await
    .expect("session worker-death workflow timed out");
    let output: String = serde_json::from_slice(&result).unwrap();
    assert_eq!(output, "failed-then-recovered:processed: hello");

    // The built-in __open_sessions query: the failed session is pruned and the
    // completed one removed, so the answer is an empty list.
    let query_response = client
        .query_workflow(QueryWorkflowRequest {
            domain: domain_name.clone(),
            execution: Some(WorkflowExecution {
                workflow_id: workflow_id.clone(),
                run_id: response.run_id.clone(),
            }),
            query: Some(WorkflowQuery {
                query_type: QUERY_TYPE_OPEN_SESSIONS.to_string(),
                query_args: None,
            }),
            query_reject_condition: None,
            query_consistency_level: None,
        })
        .await
        .expect("__open_sessions query answers");
    let open: Vec<serde_json::Value> =
        serde_json::from_slice(&query_response.query_result.unwrap_or_default())
            .expect("decode __open_sessions answer");
    assert!(
        open.is_empty(),
        "no session may remain open after failure + completion, got {open:?}"
    );

    worker_a.stop();
    worker_c.stop();
}
