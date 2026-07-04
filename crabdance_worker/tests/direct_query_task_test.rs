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
            parent_workflow_execution: None,
            task_list: None,
            input: vec![],
            execution_start_to_close_timeout_seconds: 10,
            task_start_to_close_timeout_seconds: 10,
            identity: "test".to_string(),
            continued_execution_run_id: None,
            initiator: None,
            continued_failure_details: None,
            last_completion_result: None,
            parent_workflow_domain: None,
            original_execution_run_id: None,
            first_execution_run_id: None,
            retry_policy: None,
            attempt: 0,
            expiration_timestamp: None,
            cron_schedule: None,
            first_decision_task_backoff_seconds: 0,
            memo: None,
            search_attributes: None,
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
impl WorkflowService for QueryRecordingService {
    type Error = TransportError;

    async fn respond_query_task_completed(
        &self,
        request: RespondQueryTaskCompletedRequest,
    ) -> Result<RespondQueryTaskCompletedResponse, Self::Error> {
        self.query_completions.lock().unwrap().push(request);
        Ok(RespondQueryTaskCompletedResponse {})
    }

    async fn respond_decision_task_completed(
        &self,
        _r: RespondDecisionTaskCompletedRequest,
    ) -> Result<RespondDecisionTaskCompletedResponse, Self::Error> {
        // A query task must never reach the decision-completion RPC.
        *self.decision_completions.lock().unwrap() += 1;
        Ok(RespondDecisionTaskCompletedResponse {
            decision_task: None,
        })
    }

    // Everything below is unused by these tests.
    async fn start_workflow_execution(
        &self,
        _r: StartWorkflowExecutionRequest,
    ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn signal_workflow_execution(
        &self,
        _r: SignalWorkflowExecutionRequest,
    ) -> Result<SignalWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn signal_with_start_workflow_execution(
        &self,
        _r: SignalWithStartWorkflowExecutionRequest,
    ) -> Result<StartWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn request_cancel_workflow_execution(
        &self,
        _r: RequestCancelWorkflowExecutionRequest,
    ) -> Result<RequestCancelWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn terminate_workflow_execution(
        &self,
        _r: TerminateWorkflowExecutionRequest,
    ) -> Result<TerminateWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn query_workflow(
        &self,
        _r: QueryWorkflowRequest,
    ) -> Result<QueryWorkflowResponse, Self::Error> {
        unimplemented!()
    }
    async fn poll_for_decision_task(
        &self,
        _r: PollForDecisionTaskRequest,
    ) -> Result<PollForDecisionTaskResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_decision_task_failed(
        &self,
        _r: RespondDecisionTaskFailedRequest,
    ) -> Result<RespondDecisionTaskFailedResponse, Self::Error> {
        unimplemented!()
    }
    async fn poll_for_activity_task(
        &self,
        _r: PollForActivityTaskRequest,
    ) -> Result<PollForActivityTaskResponse, Self::Error> {
        unimplemented!()
    }
    async fn record_activity_task_heartbeat(
        &self,
        _r: RecordActivityTaskHeartbeatRequest,
    ) -> Result<RecordActivityTaskHeartbeatResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_completed(
        &self,
        _r: RespondActivityTaskCompletedRequest,
    ) -> Result<RespondActivityTaskCompletedResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_failed(
        &self,
        _r: RespondActivityTaskFailedRequest,
    ) -> Result<RespondActivityTaskFailedResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_canceled(
        &self,
        _r: RespondActivityTaskCanceledRequest,
    ) -> Result<RespondActivityTaskCanceledResponse, Self::Error> {
        unimplemented!()
    }
    async fn get_workflow_execution_history(
        &self,
        _r: GetWorkflowExecutionHistoryRequest,
    ) -> Result<GetWorkflowExecutionHistoryResponse, Self::Error> {
        unimplemented!()
    }
    async fn describe_workflow_execution(
        &self,
        _r: DescribeWorkflowExecutionRequest,
    ) -> Result<DescribeWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn list_open_workflow_executions(
        &self,
        _r: ListOpenWorkflowExecutionsRequest,
    ) -> Result<ListOpenWorkflowExecutionsResponse, Self::Error> {
        unimplemented!()
    }
    async fn list_closed_workflow_executions(
        &self,
        _r: ListClosedWorkflowExecutionsRequest,
    ) -> Result<ListClosedWorkflowExecutionsResponse, Self::Error> {
        unimplemented!()
    }
    async fn register_domain(&self, _r: RegisterDomainRequest) -> Result<(), Self::Error> {
        unimplemented!()
    }
    async fn describe_domain(
        &self,
        _r: DescribeDomainRequest,
    ) -> Result<DescribeDomainResponse, Self::Error> {
        unimplemented!()
    }
    async fn update_domain(
        &self,
        _r: UpdateDomainRequest,
    ) -> Result<UpdateDomainResponse, Self::Error> {
        unimplemented!()
    }
    async fn failover_domain(
        &self,
        _r: FailoverDomainRequest,
    ) -> Result<FailoverDomainResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_completed_by_id(
        &self,
        _r: RespondActivityTaskCompletedByIdRequest,
    ) -> Result<RespondActivityTaskCompletedByIdResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_failed_by_id(
        &self,
        _r: RespondActivityTaskFailedByIdRequest,
    ) -> Result<RespondActivityTaskFailedByIdResponse, Self::Error> {
        unimplemented!()
    }
    async fn respond_activity_task_canceled_by_id(
        &self,
        _r: RespondActivityTaskCanceledByIdRequest,
    ) -> Result<RespondActivityTaskCanceledByIdResponse, Self::Error> {
        unimplemented!()
    }
    async fn record_activity_task_heartbeat_by_id(
        &self,
        _r: RecordActivityTaskHeartbeatByIdRequest,
    ) -> Result<RecordActivityTaskHeartbeatByIdResponse, Self::Error> {
        unimplemented!()
    }
    async fn scan_workflow_executions(
        &self,
        _r: ScanWorkflowExecutionsRequest,
    ) -> Result<ScanWorkflowExecutionsResponse, Self::Error> {
        unimplemented!()
    }
    async fn count_workflow_executions(
        &self,
        _r: CountWorkflowExecutionsRequest,
    ) -> Result<CountWorkflowExecutionsResponse, Self::Error> {
        unimplemented!()
    }
    async fn get_search_attributes(
        &self,
        _r: GetSearchAttributesRequest,
    ) -> Result<GetSearchAttributesResponse, Self::Error> {
        unimplemented!()
    }
    async fn reset_workflow_execution(
        &self,
        _r: ResetWorkflowExecutionRequest,
    ) -> Result<ResetWorkflowExecutionResponse, Self::Error> {
        unimplemented!()
    }
    async fn describe_task_list(
        &self,
        _r: DescribeTaskListRequest,
    ) -> Result<DescribeTaskListResponse, Self::Error> {
        unimplemented!()
    }
    async fn refresh_workflow_tasks(
        &self,
        _r: RefreshWorkflowTasksRequest,
    ) -> Result<RefreshWorkflowTasksResponse, Self::Error> {
        unimplemented!()
    }
}

fn build_handler(service: Arc<QueryRecordingService>) -> DecisionTaskHandler {
    let registry = WorkflowRegistry::new();
    registry.register_workflow("QueryWorkflow", Box::new(QueryWorkflow));
    let registry = Arc::new(registry);

    let executor = Arc::new(WorkflowExecutor::new(
        registry,
        Arc::new(WorkflowCache::new(10)),
        WorkerOptions::default(),
        "test-task-list".to_string(),
        LocalActivityQueue::new(),
        None,
    ));

    // Enable sticky to prove query tasks bypass the sticky/decision path entirely.
    DecisionTaskHandler::new(
        service,
        executor,
        "test-identity".to_string(),
        "cs".to_string(),
    )
    .with_sticky(StickyConfig {
        task_list: "test-task-list-sticky".to_string(),
        schedule_to_start_timeout: std::time::Duration::from_secs(5),
    })
}

#[tokio::test]
async fn test_direct_query_task_answered_via_query_rpc() {
    let service = Arc::new(QueryRecordingService::new());
    let handler = build_handler(service.clone());

    handler
        .handle(query_task("echo", Some(b"hello".to_vec())))
        .await
        .expect("handle should succeed");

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
    let service = Arc::new(QueryRecordingService::new());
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
    let service = Arc::new(QueryRecordingService::new());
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
