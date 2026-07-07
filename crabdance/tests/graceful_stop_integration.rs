#![cfg(feature = "integration")]
// The activity below uses `tokio::select!` to race its work against the
// worker-stop signal — the idiomatic analogue of Go's `select` on
// `Context.Done`. That is *activity* code, not workflow code, so the randomized
// select is correct; opt this test target out of the workflow-determinism lint
// (ADR 0005) as the lint itself suggests for non-workflow code.
#![allow(clippy::disallowed_methods)]

//! Graceful `worker.stop()` mid-flight integration test (issue #203).
//!
//! Every other live test stops its worker only as teardown, after the workflow
//! already completed. These tests stop the worker while an activity is *in
//! flight* and assert the drain semantics governed by `worker_stop_timeout`:
//!
//! * [`test_graceful_stop_lets_in_flight_activity_finish`] — with a non-zero
//!   `worker_stop_timeout` the in-flight activity observes the stop (via
//!   [`ActivityContext::worker_stopping`]), finishes, and reports its result
//!   before shutdown completes (an `ActivityTaskCompleted` event appears).
//! * [`test_stop_aborts_activity_exceeding_timeout`] — an activity that ignores
//!   the stop and outlives `worker_stop_timeout` is aborted at the deadline and
//!   never reports a result (no `ActivityTaskCompleted` event).
//!
//! Note `worker_stop_timeout`'s default is `Duration::ZERO` (hard stop); both
//! tests set it explicitly, otherwise the first assertion would be vacuous.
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
//! cargo test -p crabdance --features integration --test graceful_stop_integration -- --test-threads=1 --nocapture
//! ```

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use uuid::Uuid;

use crabdance::activity::{activity, ActivityContext};
use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::ActivityOptions;
use crabdance::proto::shared::{
    EventType, HistoryEvent, HistoryEventFilterType, TaskList, TaskListKind, WorkflowExecution,
    WorkflowType,
};
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, StartWorkflowExecutionRequest,
    WorkflowService,
};
use crabdance::worker::registry::{ActivityError, WorkflowError, WorkflowRegistry};
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
use crabdance::workflow::{call_activity, workflow, WorkflowContext};

const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";
const SENTINEL: &str = "slow-task-reported";

/// Input for [`slow_task`]: how long to sleep and whether to observe the
/// worker-stopping signal and finish promptly.
type SlowInput = (u64, bool);

/// A long activity. When `react_to_stop` is set it finishes as soon as the
/// worker begins stopping (Go's activity `Context.Done` on `WorkerStopTimeout`
/// drain); otherwise it sleeps the full duration regardless of shutdown.
#[activity(name = "slow_task")]
async fn slow_task(ctx: &ActivityContext, input: SlowInput) -> Result<String, ActivityError> {
    let (sleep_ms, react_to_stop) = input;
    if react_to_stop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(sleep_ms)) => {}
            _ = ctx.worker_stopping() => {}
        }
    } else {
        tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
    }
    Ok(SENTINEL.to_string())
}

#[workflow(name = "slow_workflow")]
async fn slow_workflow(ctx: WorkflowContext, input: SlowInput) -> Result<String, WorkflowError> {
    let options = ActivityOptions {
        schedule_to_close_timeout: Duration::from_secs(60),
        schedule_to_start_timeout: Duration::from_secs(60),
        start_to_close_timeout: Duration::from_secs(60),
        heartbeat_timeout: Duration::from_secs(0),
        ..Default::default()
    };
    let result: String = call_activity!(ctx, slow_task, input, options).await?;
    Ok(result)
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
        description: Some("graceful-stop integration test domain".to_string()),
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

async fn has_event(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    event_type: EventType,
) -> bool {
    fetch_history(client, domain, workflow_id, run_id)
        .await
        .iter()
        .any(|e| e.event_type == event_type)
}

/// Wait until the activity is in flight (an `ActivityTaskStarted` event exists).
async fn wait_for_activity_started(
    client: &GrpcWorkflowServiceClient,
    domain: &str,
    workflow_id: &str,
    run_id: &str,
    timeout: Duration,
) {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if has_event(
            client,
            domain,
            workflow_id,
            run_id,
            EventType::ActivityTaskStarted,
        )
        .await
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("activity never started");
}

fn start_request(
    domain: &str,
    task_list: &str,
    workflow_id: &str,
    input: SlowInput,
) -> StartWorkflowExecutionRequest {
    StartWorkflowExecutionRequest {
        domain: domain.to_string(),
        workflow_id: workflow_id.to_string(),
        workflow_type: Some(WorkflowType {
            name: slow_workflow_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.to_string(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(&input).unwrap()),
        execution_start_to_close_timeout_seconds: Some(120),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "graceful-stop-test".to_string(),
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

#[tokio::test(flavor = "multi_thread")]
async fn test_graceful_stop_lets_in_flight_activity_finish() {
    let domain = format!("graceful-stop-domain-{}", Uuid::new_v4());
    let task_list = format!("graceful-stop-tl-{}", Uuid::new_v4());
    let workflow_id = format!("graceful-stop-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    slow_workflow_cadence::register(registry.as_ref());
    slow_task_cadence::register(registry.as_ref());

    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "graceful-stop-worker".to_string(),
            disable_sticky_execution: true,
            // Ample drain window so the (promptly-finishing) activity reports in.
            worker_stop_timeout: Duration::from_secs(10),
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("start worker");

    // Long sleep, but the activity reacts to the stop and finishes promptly.
    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            (30_000, true),
        ))
        .await
        .unwrap();

    wait_for_activity_started(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(30),
    )
    .await;

    // Graceful stop: blocks while draining the in-flight activity, which observes
    // the stop and reports its result within worker_stop_timeout.
    let stop_started = std::time::Instant::now();
    worker.stop();
    let drain_elapsed = stop_started.elapsed();
    assert!(
        drain_elapsed < Duration::from_secs(10),
        "graceful drain should finish well within worker_stop_timeout, took {drain_elapsed:?}"
    );

    // The in-flight activity finished and reported before shutdown completed.
    assert!(
        has_event(
            &client,
            &domain,
            &workflow_id,
            &response.run_id,
            EventType::ActivityTaskCompleted,
        )
        .await,
        "the drained activity should have reported its result (ActivityTaskCompleted)"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn test_stop_aborts_activity_exceeding_timeout() {
    let domain = format!("abort-stop-domain-{}", Uuid::new_v4());
    let task_list = format!("abort-stop-tl-{}", Uuid::new_v4());
    let workflow_id = format!("abort-stop-wf-{}", Uuid::new_v4());

    let client = create_grpc_client(&domain).await.unwrap();
    register_domain_and_wait(&client, &domain).await.unwrap();
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    slow_workflow_cadence::register(registry.as_ref());
    slow_task_cadence::register(registry.as_ref());

    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "abort-stop-worker".to_string(),
            disable_sticky_execution: true,
            // Short drain window; the activity ignores the stop and outlives it.
            worker_stop_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        registry,
        service.clone(),
    );
    worker.start().expect("start worker");

    // Sleeps far longer than the drain window and does NOT react to the stop.
    let response = client
        .start_workflow_execution(start_request(
            &domain,
            &task_list,
            &workflow_id,
            (10_000, false),
        ))
        .await
        .unwrap();

    wait_for_activity_started(
        &client,
        &domain,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(30),
    )
    .await;

    // Stop aborts the activity at the 2s deadline; the drain returns near then.
    let stop_started = std::time::Instant::now();
    worker.stop();
    let drain_elapsed = stop_started.elapsed();
    assert!(
        drain_elapsed < Duration::from_secs(7),
        "abort should occur near worker_stop_timeout, not after the full activity sleep, took {drain_elapsed:?}"
    );

    // The aborted activity must never report a result — poll a window well short
    // of the 10s sleep to confirm no completion arrives.
    let watch_until = std::time::Instant::now() + Duration::from_secs(4);
    while std::time::Instant::now() < watch_until {
        assert!(
            !has_event(
                &client,
                &domain,
                &workflow_id,
                &response.run_id,
                EventType::ActivityTaskCompleted,
            )
            .await,
            "an aborted activity must not report ActivityTaskCompleted"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Sanity: it really was in flight (started) when we aborted it.
    assert!(
        has_event(
            &client,
            &domain,
            &workflow_id,
            &response.run_id,
            EventType::ActivityTaskStarted,
        )
        .await,
        "the activity should have started before being aborted"
    );
}
