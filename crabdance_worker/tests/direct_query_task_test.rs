//! Verifies that a *direct* (legacy) query task — a decision task the server
//! polls with the singular `query` field set — is answered via
//! `RespondQueryTaskCompleted` without emitting any decisions, mirroring Go's
//! `task.Query != nil` path in `internal_task_pollers.go` /
//! `internal_task_handlers.go` (#60).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use crabdance_core::TransportError;
use crabdance_proto::shared::{
    EventAttributes, EventType, History, HistoryEvent, WorkflowExecution,
    WorkflowExecutionStartedEventAttributes, WorkflowType,
};
use crabdance_proto::workflow_service::*;
use crabdance_proto::{QueryResultType, WorkflowQuery};
use crabdance_worker::executor::cache::WorkflowCache;
use crabdance_worker::executor::workflow::WorkflowExecutor;
use crabdance_worker::handlers::decision::StickyConfig;
use crabdance_worker::handlers::DecisionTaskHandler;
use crabdance_worker::local_activity_queue::LocalActivityQueue;
use crabdance_worker::registry::{Registry, Workflow, WorkflowErrorDefault, WorkflowRegistry};
use crabdance_worker::test_support::{Stubbed, WorkflowServiceStub};
use crabdance_worker::WorkerOptions;
use crabdance_workflow::context::WorkflowContext;

/// A workflow that registers query handlers and then blocks forever, so a query
/// task replays it and evaluates a query against the live handlers.
///
/// - `echo` answers with its (echoed) query args.
/// - `boom` fails with the message `"kaboom"`.
#[derive(Clone)]
struct QueryWorkflow;

impl Workflow for QueryWorkflow {
    fn execute(
        &self,
        ctx: WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowErrorDefault>> + Send>> {
        Box::pin(async move {
            ctx.set_query_handler("echo", Ok);
            ctx.set_query_handler("boom", |_args| Err("kaboom".to_string()));

            // Block forever so the workflow stays open for the query.
            let mut channel = ctx.get_signal_channel("never");
            channel.recv().await;
            Ok(vec![])
        })
    }
}

fn started_history() -> Vec<HistoryEvent> {
    let mut started = HistoryEvent {
        event_id: 1,
        timestamp: 0,
        event_type: EventType::WorkflowExecutionStarted,
        version: 0,
        task_id: 0,
        attributes: None,
    };
    started.attributes = Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
        Box::new(WorkflowExecutionStartedEventAttributes {
            workflow_type: Some(WorkflowType {
                name: "QueryWorkflow".to_string(),
            }),
            execution_start_to_close_timeout_seconds: 10,
            task_start_to_close_timeout_seconds: 10,
            identity: "test".to_string(),
            ..Default::default()
        }),
    ));

    let scheduled = HistoryEvent {
        event_id: 2,
        timestamp: 0,
        event_type: EventType::DecisionTaskScheduled,
        version: 0,
        task_id: 0,
        attributes: None,
    };
    let decision_started = HistoryEvent {
        event_id: 3,
        timestamp: 0,
        event_type: EventType::DecisionTaskStarted,
        version: 0,
        task_id: 0,
        attributes: None,
    };
    vec![started, scheduled, decision_started]
}

/// Build a poll response carrying ONLY a direct query (no `queries` map).
fn query_task(query_type: &str, query_args: Option<Vec<u8>>) -> PollForDecisionTaskResponse {
    PollForDecisionTaskResponse {
        task_token: b"query-token".to_vec(),
        workflow_execution: Some(WorkflowExecution {
            workflow_id: "w1".to_string(),
            run_id: "r1".to_string(),
        }),
        workflow_type: Some(WorkflowType {
            name: "QueryWorkflow".to_string(),
        }),
        history: Some(History {
            events: started_history(),
        }),
        previous_started_event_id: 0,
        started_event_id: 3,
        attempt: 0,
        backlog_count_hint: 0,
        next_page_token: None,
        query: Some(WorkflowQuery {
            query_type: query_type.to_string(),
            query_args,
        }),
        workflow_execution_task_list: None,
        scheduled_timestamp: None,
        started_timestamp: None,
        queries: None,
        next_event_id: 0,
        total_history_bytes: 0,
    }
}

/// A [`WorkflowService`] test double that records every
/// `RespondQueryTaskCompleted` request and counts `RespondDecisionTaskCompleted`
/// calls (which must never happen for a query task).
struct QueryRecordingService {
    query_completions: Mutex<Vec<RespondQueryTaskCompletedRequest>>,
    decision_completions: Mutex<usize>,
}

impl QueryRecordingService {
    fn new() -> Self {
        Self {
            query_completions: Mutex::new(Vec::new()),
            decision_completions: Mutex::new(0),
        }
    }

    fn query_completions(&self) -> Vec<RespondQueryTaskCompletedRequest> {
        self.query_completions.lock().unwrap().clone()
    }

    fn decision_completion_count(&self) -> usize {
        *self.decision_completions.lock().unwrap()
    }
}

#[async_trait::async_trait]
impl WorkflowServiceStub for QueryRecordingService {
    async fn respond_query_task_completed(
        &self,
        request: RespondQueryTaskCompletedRequest,
    ) -> Result<RespondQueryTaskCompletedResponse, TransportError> {
        self.query_completions.lock().unwrap().push(request);
        Ok(RespondQueryTaskCompletedResponse {})
    }

    async fn respond_decision_task_completed(
        &self,
        _request: RespondDecisionTaskCompletedRequest,
    ) -> Result<RespondDecisionTaskCompletedResponse, TransportError> {
        // A query task must never reach the decision-completion RPC.
        *self.decision_completions.lock().unwrap() += 1;
        Ok(RespondDecisionTaskCompletedResponse {
            decision_task: None,
        })
    }
}

/// Build the query handler along with the sticky [`WorkflowCache`] it uses, so a
/// test can assert the cache stays empty after answering a direct query (Go's
/// `TestRegression_QueriesDoNotLeakGoroutines`: query tasks must not populate the
/// sticky cache).
fn build_handler_with_cache(
    service: Arc<Stubbed<QueryRecordingService>>,
) -> (DecisionTaskHandler, Arc<WorkflowCache>) {
    let registry = WorkflowRegistry::new();
    registry.register_workflow("QueryWorkflow", Box::new(QueryWorkflow));
    let registry = Arc::new(registry);

    let cache = Arc::new(WorkflowCache::new(10));
    let executor = Arc::new(WorkflowExecutor::new(
        registry,
        cache.clone(),
        WorkerOptions::default(),
        "test-task-list".to_string(),
        LocalActivityQueue::new(),
        None,
    ));

    // Enable sticky to prove query tasks bypass the sticky/decision path entirely.
    let handler = DecisionTaskHandler::new(
        service,
        executor,
        "test-identity".to_string(),
        "cs".to_string(),
    )
    .with_sticky(StickyConfig {
        task_list: "test-task-list-sticky".to_string(),
        schedule_to_start_timeout: std::time::Duration::from_secs(5),
    });
    (handler, cache)
}

fn build_handler(service: Arc<Stubbed<QueryRecordingService>>) -> DecisionTaskHandler {
    build_handler_with_cache(service).0
}

#[tokio::test]
async fn test_direct_query_task_answered_via_query_rpc() {
    let service = Arc::new(Stubbed(QueryRecordingService::new()));
    let (handler, cache) = build_handler_with_cache(service.clone());

    handler
        .handle(query_task("echo", Some(b"hello".to_vec())))
        .await
        .expect("handle should succeed");

    // Answering a direct query must NOT populate the sticky cache (Go's
    // TestRegression_QueriesDoNotLeakGoroutines): query tasks rebuild transient
    // state and never leave a cached execution behind.
    assert!(
        cache.is_empty(),
        "a direct query must leave the sticky workflow cache empty"
    );

    // The query was answered through RespondQueryTaskCompleted, not the decision
    // completion RPC.
    assert_eq!(service.decision_completion_count(), 0);

    let completions = service.query_completions();
    assert_eq!(completions.len(), 1);
    let req = &completions[0];
    assert_eq!(req.task_token, b"query-token".to_vec());
    let result = req.result.as_ref().expect("query result present");
    assert_eq!(result.query_result_type, QueryResultType::Answered);
    assert_eq!(result.answer, Some(b"hello".to_vec()));
    assert!(result.error_message.is_none());
}

#[tokio::test]
async fn test_direct_query_task_handler_error_is_query_failed() {
    let service = Arc::new(Stubbed(QueryRecordingService::new()));
    let handler = build_handler(service.clone());

    handler
        .handle(query_task("boom", None))
        .await
        .expect("handle should succeed");

    assert_eq!(service.decision_completion_count(), 0);

    let completions = service.query_completions();
    assert_eq!(completions.len(), 1);
    let result = completions[0]
        .result
        .as_ref()
        .expect("query result present");
    assert_eq!(result.query_result_type, QueryResultType::Failed);
    assert_eq!(result.answer, None);
    assert_eq!(result.error_message.as_deref(), Some("kaboom"));
}

#[tokio::test]
async fn test_direct_query_task_unknown_type_is_query_failed() {
    let service = Arc::new(Stubbed(QueryRecordingService::new()));
    let handler = build_handler(service.clone());

    handler
        .handle(query_task("does-not-exist", None))
        .await
        .expect("handle should succeed");

    assert_eq!(service.decision_completion_count(), 0);

    let completions = service.query_completions();
    assert_eq!(completions.len(), 1);
    let result = completions[0]
        .result
        .as_ref()
        .expect("query result present");
    assert_eq!(result.query_result_type, QueryResultType::Failed);
    let msg = result.error_message.as_deref().unwrap_or_default();
    assert!(
        msg.contains("Unknown query type"),
        "unexpected error message: {msg}"
    );
}
