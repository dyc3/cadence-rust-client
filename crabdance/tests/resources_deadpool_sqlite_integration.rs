//! deadpool + SQLite resource-injection tests (issue #202).
//!
//! This file holds two tests exercising `FromResources`/`with_resources` at two
//! different depths:
//!
//! * [`test_deadpool_sqlite_resources_offline_wiring`] is an **offline** wiring
//!   test. It drives `Activity::execute` / `Workflow::execute` directly in
//!   process against an in-memory SQLite pool — no gRPC, no worker poll loop, no
//!   decision-task cycle — so it runs under plain `cargo test` and needs no
//!   external services. It proves the injection *wires* correctly.
//! * [`test_deadpool_sqlite_resource_through_real_worker`] is a **live**
//!   integration test (gated behind the `integration` feature). It runs a
//!   `FromResources`-guarded activity through a real registered worker's
//!   poll -> execute -> respond path against a running Cadence server, proving
//!   the injected resource survives the real worker cycle.
//!
//! ## Prerequisites (live test only)
//!
//! ```bash
//! docker compose up -d   # then wait ~2-3 min for readiness
//! ```
//!
//! ## Running
//!
//! ```bash
//! cargo test --test resources_deadpool_sqlite_integration                       # offline wiring test
//! cargo test -p crabdance --features integration \
//!     --test resources_deadpool_sqlite_integration -- --test-threads=1          # + live worker test
//! ```

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use deadpool_sqlite::{Config, Pool, Runtime};
use rusqlite::params;

use crabdance::activity::ActivityContext;
use crabdance::core::{
    FromResources, ResourceContext, ResourceError, WorkflowExecution, WorkflowInfo, WorkflowType,
};
use crabdance::macros::{activity, workflow};
use crabdance::worker::registry::{ActivityError, WorkflowError, WorkflowRegistry};
use crabdance::worker::Registry;
use crabdance::workflow::WorkflowContext;

#[cfg(feature = "integration")]
use std::collections::HashMap;

#[cfg(feature = "integration")]
use uuid::Uuid;

#[cfg(feature = "integration")]
use crabdance::client::error::TransportError;
#[cfg(feature = "integration")]
use crabdance::client::GrpcWorkflowServiceClient;
#[cfg(feature = "integration")]
use crabdance::core::ActivityOptions;
#[cfg(feature = "integration")]
use crabdance::proto::shared::{
    EventAttributes, EventType, HistoryEventFilterType, TaskList, TaskListKind,
    WorkflowExecution as ProtoWorkflowExecution, WorkflowType as ProtoWorkflowType,
};
#[cfg(feature = "integration")]
use crabdance::proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, RegisterDomainRequest, StartWorkflowExecutionRequest,
    WorkflowService,
};
#[cfg(feature = "integration")]
use crabdance::worker::{CadenceWorker, Worker, WorkerOptions};
#[cfg(feature = "integration")]
use crabdance::workflow::call_activity;

#[derive(Clone)]
struct Resources {
    pool: Pool,
}

struct DbConn(deadpool_sqlite::Object);

#[async_trait]
impl FromResources for DbConn {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        let pool = ctx
            .resources::<Resources>()
            .ok_or_else(|| ResourceError::new("resources not configured"))?
            .pool
            .clone();

        let conn = pool
            .get()
            .await
            .map_err(|e| ResourceError::new(format!("pool error: {e}")))?;
        Ok(DbConn(conn))
    }
}

#[activity(name = "insert_value")]
async fn insert_value(
    _ctx: &ActivityContext,
    conn: DbConn,
    value: i64,
) -> Result<i64, ActivityError> {
    let conn = conn.0;
    let inserted = conn
        .interact(move |conn| -> Result<i64, rusqlite::Error> {
            conn.execute("INSERT INTO items(value) VALUES (?1)", params![value])?;
            Ok(value)
        })
        .await
        .map_err(|e| ActivityError::execution_failed(format!("join error: {e}")))?
        .map_err(|e| ActivityError::execution_failed(format!("sqlite error: {e}")))?;
    Ok(inserted)
}

#[workflow(name = "check_pool")]
async fn check_pool(ctx: WorkflowContext, conn: DbConn, input: i64) -> Result<i64, WorkflowError> {
    let conn = conn.0;
    let existing = conn
        .interact(|conn| -> Result<i64, rusqlite::Error> {
            let mut stmt = conn.prepare("SELECT COUNT(*) FROM items")?;
            let count: i64 = stmt.query_row([], |row| row.get(0))?;
            Ok(count)
        })
        .await
        .map_err(|e| WorkflowError::execution_failed(format!("join error: {e}")))?
        .map_err(|e| WorkflowError::execution_failed(format!("sqlite error: {e}")))?;
    ctx.sleep(Duration::from_millis(1)).await;
    Ok(existing + input)
}

/// Offline wiring test: drives `Activity::execute` / `Workflow::execute`
/// directly, with no worker poll loop or gRPC. Proves `FromResources` injection
/// wires correctly; it does not prove it survives a real worker cycle (that is
/// [`test_deadpool_sqlite_resource_through_real_worker`]).
#[tokio::test(flavor = "multi_thread")]
async fn test_deadpool_sqlite_resources_offline_wiring() {
    let mut config = Config::new("file:memdb1?mode=memory&cache=shared");
    config.pool = Some(deadpool_sqlite::PoolConfig::new(4));
    let pool = config.create_pool(Runtime::Tokio1).expect("pool");

    let conn = pool.get().await.expect("conn");
    conn.interact(|conn| conn.execute("CREATE TABLE items(value INTEGER)", []))
        .await
        .expect("create")
        .expect("create2");

    let resources = Resources { pool: pool.clone() };

    let registry = Arc::new(WorkflowRegistry::new());
    insert_value_cadence::register(registry.as_ref());
    check_pool_cadence::register(registry.as_ref());

    let activity = registry.get_activity("insert_value").expect("activity");
    let activity_ctx = ActivityContext::with_resources(
        crabdance_activity::ActivityInfo {
            activity_id: "activity-1".to_string(),
            activity_type: "insert_value".to_string(),
            task_token: vec![],
            workflow_execution: crabdance_activity::WorkflowExecution::new("wf", "run"),
            attempt: 1,
            scheduled_time: Utc::now(),
            started_time: Utc::now(),
            deadline: None,
            heartbeat_timeout: Duration::from_secs(0),
            heartbeat_details: None,
        },
        None,
        Arc::new(resources.clone()),
    );

    let input = serde_json::to_vec(&41_i64).expect("input");
    let result = activity
        .execute(&activity_ctx, Some(input))
        .await
        .expect("activity ok");
    let inserted: i64 = serde_json::from_slice(&result).expect("output");
    assert_eq!(inserted, 41);

    let workflow = registry.get_workflow("check_pool").expect("workflow");
    let workflow_input = serde_json::to_vec(&1_i64).expect("workflow input");
    let ctx = WorkflowContext::new(WorkflowInfo {
        workflow_execution: WorkflowExecution::new("wf", "run"),
        workflow_type: WorkflowType {
            name: "check_pool".to_string(),
        },
        task_list: "test-task-list".to_string(),
        start_time: Utc::now(),
        execution_start_to_close_timeout: Duration::from_secs(10),
        task_start_to_close_timeout: Duration::from_secs(10),
        attempt: 1,
        continued_execution_run_id: None,
        parent_workflow_execution: None,
        cron_schedule: None,
        memo: None,
        search_attributes: None,
        domain: String::new(),
        original_run_id: None,
        parent_workflow_domain: None,
        retry_policy: None,
        first_execution_run_id: None,
        binary_checksum: None,
        decision_started_event_id: 0,
        history_bytes_server: 0,
        history_count: 0,
        total_history_bytes: 0,
        last_completion_result: None,
    })
    .with_resources(Some(Arc::new(resources)));

    let output = workflow
        .execute(ctx, Some(workflow_input))
        .await
        .expect("workflow run");
    let result: i64 = serde_json::from_slice(&output).expect("workflow output");
    assert_eq!(result, 2);
}

// ============================================================================
// Live through-the-worker test (issue #202)
// ============================================================================

/// A workflow that schedules the `FromResources`-guarded `insert_value` activity
/// through the worker and returns its result. Used only by the live test.
#[cfg(feature = "integration")]
#[workflow(name = "insert_via_worker")]
async fn insert_via_worker(ctx: WorkflowContext, value: i64) -> Result<i64, WorkflowError> {
    let options = ActivityOptions {
        schedule_to_close_timeout: Duration::from_secs(30),
        schedule_to_start_timeout: Duration::from_secs(30),
        start_to_close_timeout: Duration::from_secs(30),
        heartbeat_timeout: Duration::from_secs(0),
        ..Default::default()
    };
    let inserted: i64 = call_activity!(ctx, insert_value, value, options).await?;
    Ok(inserted)
}

#[cfg(feature = "integration")]
const CADENCE_GRPC_ENDPOINT: &str = "http://localhost:7833";

#[cfg(feature = "integration")]
async fn register_domain_and_wait(
    client: &GrpcWorkflowServiceClient,
    domain_name: &str,
) -> Result<(), TransportError> {
    let request = RegisterDomainRequest {
        name: domain_name.to_string(),
        description: Some("deadpool-sqlite resources live test domain".to_string()),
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

/// Wait for the workflow to complete and return its result payload, panicking if
/// it fails.
#[cfg(feature = "integration")]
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
            execution: Some(ProtoWorkflowExecution {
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
                let mut activity_completed = false;
                for event in &history.events {
                    if event.event_type == EventType::ActivityTaskCompleted {
                        activity_completed = true;
                    }
                }
                for event in history.events {
                    if event.event_type == EventType::WorkflowExecutionCompleted {
                        // The activity must have completed through the worker
                        // path before the workflow could complete.
                        assert!(
                            activity_completed,
                            "workflow completed without an ActivityTaskCompleted event"
                        );
                        if let Some(EventAttributes::WorkflowExecutionCompletedEventAttributes(
                            attr,
                        )) = event.attributes
                        {
                            return Some(attr.result.unwrap_or_default());
                        }
                    }
                    if event.event_type == EventType::WorkflowExecutionFailed {
                        panic!("insert_via_worker workflow failed unexpectedly");
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[cfg(feature = "integration")]
#[tokio::test(flavor = "multi_thread")]
async fn test_deadpool_sqlite_resource_through_real_worker() {
    let domain_name = format!("sqlite-resources-domain-{}", Uuid::new_v4());
    let task_list = format!("sqlite-resources-tl-{}", Uuid::new_v4());
    let workflow_id = format!("sqlite-resources-wf-{}", Uuid::new_v4());

    // In-memory SQLite pool shared with the worker as resources. The same pool
    // handle is kept here so the test can verify the row the activity inserts.
    let mut config = Config::new(format!(
        "file:memdb-live-{}?mode=memory&cache=shared",
        Uuid::new_v4()
    ));
    config.pool = Some(deadpool_sqlite::PoolConfig::new(4));
    let pool = config.create_pool(Runtime::Tokio1).expect("pool");
    let keepalive = pool.get().await.expect("keepalive conn");
    keepalive
        .interact(|conn| conn.execute("CREATE TABLE items(value INTEGER)", []))
        .await
        .expect("create")
        .expect("create2");

    let resources = Resources { pool: pool.clone() };

    let client = GrpcWorkflowServiceClient::connect(CADENCE_GRPC_ENDPOINT, &domain_name, None)
        .await
        .expect("connect to Cadence gRPC server");
    register_domain_and_wait(&client, &domain_name)
        .await
        .expect("register domain");
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(client.clone());

    let registry = Arc::new(WorkflowRegistry::new());
    insert_via_worker_cadence::register(registry.as_ref());
    insert_value_cadence::register(registry.as_ref());

    let worker = CadenceWorker::new(
        &domain_name,
        &task_list,
        WorkerOptions {
            identity: "sqlite-resources-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service.clone(),
    )
    .with_resources(resources);
    worker.start().expect("start worker");

    let value: i64 = 7;
    let start_request = StartWorkflowExecutionRequest {
        domain: domain_name.clone(),
        workflow_id: workflow_id.clone(),
        workflow_type: Some(ProtoWorkflowType {
            name: insert_via_worker_cadence::NAME.to_string(),
        }),
        task_list: Some(TaskList {
            name: task_list.clone(),
            kind: TaskListKind::Normal,
        }),
        input: Some(serde_json::to_vec(&value).unwrap()),
        execution_start_to_close_timeout_seconds: Some(120),
        task_start_to_close_timeout_seconds: Some(10),
        identity: "sqlite-resources-test".to_string(),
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
        .expect("start workflow");

    let result = wait_for_completion(
        &client,
        &domain_name,
        &workflow_id,
        &response.run_id,
        Duration::from_secs(60),
    )
    .await
    .expect("insert_via_worker timed out");
    let returned: i64 = serde_json::from_slice(&result).expect("decode result");
    assert_eq!(
        returned, value,
        "activity returned through the worker should echo the inserted value"
    );

    // The injected resource actually did its work: the row is in the DB the test
    // shares with the worker's activity.
    let verify_conn = pool.get().await.expect("verify conn");
    let count: i64 = verify_conn
        .interact(move |conn| -> Result<i64, rusqlite::Error> {
            conn.query_row(
                "SELECT COUNT(*) FROM items WHERE value = ?1",
                params![value],
                |row| row.get(0),
            )
        })
        .await
        .expect("interact")
        .expect("query");
    assert_eq!(
        count, 1,
        "the FromResources-guarded activity should have inserted exactly one row through the worker"
    );

    worker.stop();
}
