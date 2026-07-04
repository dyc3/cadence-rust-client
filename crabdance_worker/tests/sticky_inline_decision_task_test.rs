//! Verifies that a decision task the server piggybacks on a completion response
//! (`return_new_decision_task`, enabled with sticky execution) is executed by the
//! worker instead of discarded — mirroring Go's
//! `workflowTaskPoller.processWorkflowTask` loop (#124).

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
use crabdance_worker::executor::cache::WorkflowCache;
use crabdance_worker::executor::workflow::WorkflowExecutor;
use crabdance_worker::handlers::decision::StickyConfig;
use crabdance_worker::handlers::DecisionTaskHandler;
use crabdance_worker::local_activity_queue::LocalActivityQueue;
use crabdance_worker::registry::{Registry, Workflow, WorkflowErrorDefault, WorkflowRegistry};
use crabdance_worker::test_support::{Stubbed, WorkflowServiceStub};
use crabdance_worker::WorkerOptions;
use crabdance_workflow::context::WorkflowContext;

/// A workflow that completes immediately, producing a single
/// `CompleteWorkflowExecution` decision.
#[derive(Clone)]
struct ImmediateWorkflow;

impl Workflow for ImmediateWorkflow {
    fn execute(
        &self,
        _ctx: WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowErrorDefault>> + Send>> {
        Box::pin(async move { Ok(vec![]) })
    }
}

/// Minimal history that drives one decision task for `ImmediateWorkflow`:
/// started → decision scheduled → decision started.
fn immediate_history() -> Vec<HistoryEvent> {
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
                name: "ImmediateWorkflow".to_string(),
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

fn decision_task(token: &[u8]) -> PollForDecisionTaskResponse {
    PollForDecisionTaskResponse {
        task_token: token.to_vec(),
        workflow_execution: Some(WorkflowExecution {
            workflow_id: "w1".to_string(),
            run_id: "r1".to_string(),
        }),
        workflow_type: Some(WorkflowType {
            name: "ImmediateWorkflow".to_string(),
        }),
        history: Some(History {
            events: immediate_history(),
        }),
        previous_started_event_id: 0,
        started_event_id: 3,
        attempt: 0,
        backlog_count_hint: 0,
        next_page_token: None,
        query: None,
        workflow_execution_task_list: None,
        scheduled_timestamp: None,
        started_timestamp: None,
        queries: None,
        next_event_id: 0,
        total_history_bytes: 0,
    }
}

/// A [`WorkflowService`] test double that returns an inline decision task on the
/// first completion and records every completion token it observes.
struct InlineTaskService {
    /// Token of the decision task to piggyback on the first completion response.
    inline_task_token: Vec<u8>,
    /// Task tokens seen on each `RespondDecisionTaskCompleted` call, in order.
    completed_tokens: Mutex<Vec<Vec<u8>>>,
}

impl InlineTaskService {
    fn new(inline_task_token: Vec<u8>) -> Self {
        Self {
            inline_task_token,
            completed_tokens: Mutex::new(Vec::new()),
        }
    }

    fn completed_tokens(&self) -> Vec<Vec<u8>> {
        self.completed_tokens.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl WorkflowServiceStub for InlineTaskService {
    async fn respond_decision_task_completed(
        &self,
        request: RespondDecisionTaskCompletedRequest,
    ) -> Result<RespondDecisionTaskCompletedResponse, TransportError> {
        let mut tokens = self.completed_tokens.lock().unwrap();
        let is_first = tokens.is_empty();
        tokens.push(request.task_token);
        drop(tokens);

        // Piggyback the follow-up decision task on the first completion only, as a
        // sticky-enabled server would when `return_new_decision_task` is set.
        let decision_task = if is_first {
            Some(decision_task(&self.inline_task_token))
        } else {
            None
        };
        Ok(RespondDecisionTaskCompletedResponse { decision_task })
    }
}

fn build_handler(service: Arc<Stubbed<InlineTaskService>>) -> DecisionTaskHandler {
    let registry = WorkflowRegistry::new();
    registry.register_workflow("ImmediateWorkflow", Box::new(ImmediateWorkflow));
    let registry = Arc::new(registry);

    let executor = Arc::new(WorkflowExecutor::new(
        registry,
        Arc::new(WorkflowCache::new(10)),
        WorkerOptions::default(),
        "test-task-list".to_string(),
        LocalActivityQueue::new(),
        None,
    ));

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
async fn test_inline_decision_task_returned_on_completion_is_executed() {
    let service = Arc::new(Stubbed(InlineTaskService::new(b"token-2".to_vec())));
    let handler = build_handler(service.clone());

    let response = handler
        .handle(decision_task(b"token-1"))
        .await
        .expect("handle should succeed");

    // The final response has no further inline task — the loop terminated.
    assert!(response.decision_task.is_none());

    // Both the original task and the piggybacked task were completed, in order —
    // proving the inline task was executed rather than discarded.
    assert_eq!(
        service.completed_tokens(),
        vec![b"token-1".to_vec(), b"token-2".to_vec()],
    );
}

#[tokio::test]
async fn test_completion_request_sets_return_new_decision_task_when_sticky() {
    // A sticky-enabled handler asks the server to piggyback the next task by
    // setting `return_new_decision_task`; capture the flag via a recording service.
    struct FlagService(Mutex<Option<bool>>);

    impl FlagService {
        fn recorded(&self) -> Option<bool> {
            *self.0.lock().unwrap()
        }
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for FlagService {
        async fn respond_decision_task_completed(
            &self,
            request: RespondDecisionTaskCompletedRequest,
        ) -> Result<RespondDecisionTaskCompletedResponse, TransportError> {
            *self.0.lock().unwrap() = Some(request.return_new_decision_task);
            Ok(RespondDecisionTaskCompletedResponse {
                decision_task: None,
            })
        }
    }

    let service = Arc::new(Stubbed(FlagService(Mutex::new(None))));

    let registry = WorkflowRegistry::new();
    registry.register_workflow("ImmediateWorkflow", Box::new(ImmediateWorkflow));
    let registry = Arc::new(registry);
    let executor = Arc::new(WorkflowExecutor::new(
        registry,
        Arc::new(WorkflowCache::new(10)),
        WorkerOptions::default(),
        "test-task-list".to_string(),
        LocalActivityQueue::new(),
        None,
    ));

    let handler = DecisionTaskHandler::new(
        service.clone(),
        executor,
        "id".to_string(),
        "cs".to_string(),
    )
    .with_sticky(StickyConfig {
        task_list: "sticky".to_string(),
        schedule_to_start_timeout: std::time::Duration::from_secs(5),
    });

    handler
        .handle(decision_task(b"token-1"))
        .await
        .expect("handle should succeed");

    assert_eq!(service.recorded(), Some(true));
}
