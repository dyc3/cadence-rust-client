//! Decision-task heartbeat while local activities are running (issue #56).
//!
//! A workflow whose local activities collectively outlive the decision task's
//! start-to-close timeout must not fail its decision tasks. Instead the worker
//! force-completes the current task (Go's `forceCreateNewDecisionTask`) carrying
//! the markers recorded so far and continues on a follow-up (heartbeated)
//! decision task, until the workflow completes.
//!
//! This test drives the whole flow against a mock `WorkflowService` that plays
//! the server's role: on a force-completed task it records the markers, appends
//! them to the history as `MarkerRecorded` events, and returns the follow-up
//! decision task inline (as a `return_new_decision_task` server would). The
//! `DecisionTaskHandler` consumes that inline task, so a single `handle()` call
//! runs the workflow to completion across several heartbeats.
//!
//! Virtual time (`tokio::test(start_paused = true)`) makes the timing exact and
//! fast: the heartbeat fires at 80% of the 5s decision timeout (4s) while a 3s
//! local activity is still running, never at a fixed wall-clock interval.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crabdance_activity::ActivityContext;
use crabdance_core::TransportError;
use crabdance_proto::shared::{
    Decision, DecisionType, EventAttributes, EventType, History, HistoryEvent,
    MarkerRecordedEventAttributes, WorkflowExecution, WorkflowExecutionStartedEventAttributes,
    WorkflowType,
};
use crabdance_proto::workflow_service::*;
use crabdance_worker::executor::cache::WorkflowCache;
use crabdance_worker::executor::local_activity::LocalActivityExecutor;
use crabdance_worker::executor::workflow::WorkflowExecutor;
use crabdance_worker::handlers::DecisionTaskHandler;
use crabdance_worker::local_activity_queue::LocalActivityQueue;
use crabdance_worker::registry::{
    Activity, Registry, Workflow, WorkflowErrorDefault, WorkflowRegistry,
};
use crabdance_worker::{ActivityError, WorkerOptions};
use crabdance_workflow::context::WorkflowContext;
use crabdance_workflow::local_activity::{
    decode_local_activity_marker, LOCAL_ACTIVITY_MARKER_NAME,
};
use crabdance_workflow::LocalActivityOptions;

/// Decision task start-to-close timeout. The heartbeat deadline is 80% of this.
const DECISION_TIMEOUT_SECS: i32 = 5;
/// How long each local activity runs. Two of them back to back already exceed
/// the 4s (80% of 5s) heartbeat deadline, forcing at least one heartbeat.
const ACTIVITY_DURATION: Duration = Duration::from_secs(3);
/// Local activity types, scheduled in this order by the workflow.
const ACTIVITY_TYPES: [&str; 3] = ["la_first", "la_second", "la_third"];

/// A local activity that sleeps for [`ACTIVITY_DURATION`] (in virtual time) and
/// echoes its type name back.
#[derive(Clone)]
struct SleeperActivity(&'static str);

impl Activity for SleeperActivity {
    fn execute(
        &self,
        _ctx: &ActivityContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
        let name = self.0.to_string();
        Box::pin(async move {
            tokio::time::sleep(ACTIVITY_DURATION).await;
            Ok(name.into_bytes())
        })
    }
}

/// A workflow that runs three local activities sequentially. Their combined
/// runtime (3 x 3s = 9s) far exceeds the 5s decision timeout, so completing
/// requires the decision task to be heartbeated.
#[derive(Clone)]
struct SequentialLocalActivityWorkflow;

impl Workflow for SequentialLocalActivityWorkflow {
    fn execute(
        &self,
        ctx: WorkflowContext,
        _input: Option<Vec<u8>>,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowErrorDefault>> + Send>> {
        Box::pin(async move {
            let options = LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(300),
                retry_policy: None,
            };
            for activity_type in ACTIVITY_TYPES {
                ctx.execute_local_activity(activity_type, None, options.clone())
                    .await?;
            }
            Ok(Vec::new())
        })
    }
}

fn started_event() -> HistoryEvent {
    HistoryEvent {
        event_id: 1,
        timestamp: 0,
        event_type: EventType::WorkflowExecutionStarted,
        version: 0,
        task_id: 0,
        attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
            Box::new(WorkflowExecutionStartedEventAttributes {
                workflow_type: Some(WorkflowType {
                    name: "SequentialLocalActivityWorkflow".to_string(),
                }),
                parent_workflow_execution: None,
                task_list: None,
                input: vec![],
                execution_start_to_close_timeout_seconds: 300,
                task_start_to_close_timeout_seconds: DECISION_TIMEOUT_SECS,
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
        )),
    }
}

fn bare_event(event_id: i64, event_type: EventType) -> HistoryEvent {
    HistoryEvent {
        event_id,
        timestamp: 0,
        event_type,
        version: 0,
        task_id: 0,
        attributes: None,
    }
}

/// The mock server's evolving history plus the counters needed to append
/// heartbeat markers and mint the follow-up decision task.
struct ServerHistory {
    events: Vec<HistoryEvent>,
    next_event_id: i64,
    /// The `DecisionTaskStarted` event id of the most recently started task.
    prev_started_event_id: i64,
    token_counter: u64,
}

/// What the worker sent on one `RespondDecisionTaskCompleted` call.
#[derive(Debug)]
struct Completion {
    force_create_new_decision_task: bool,
    /// Local-activity marker types recorded on this task, in decision order.
    marker_activity_types: Vec<String>,
    has_complete_workflow: bool,
}

/// Mock `WorkflowService` that plays the server for a heartbeated execution.
struct HeartbeatServer {
    history: Mutex<ServerHistory>,
    completions: Mutex<Vec<Completion>>,
}

impl HeartbeatServer {
    fn new() -> Self {
        let events = vec![
            started_event(),
            bare_event(2, EventType::DecisionTaskScheduled),
            bare_event(3, EventType::DecisionTaskStarted),
        ];
        Self {
            history: Mutex::new(ServerHistory {
                events,
                next_event_id: 4,
                prev_started_event_id: 3,
                token_counter: 0,
            }),
            completions: Mutex::new(Vec::new()),
        }
    }

    fn initial_task(&self) -> PollForDecisionTaskResponse {
        let history = self.history.lock().unwrap();
        build_task(
            b"token-1".to_vec(),
            &history.events,
            0,
            3,
            history.next_event_id,
        )
    }

    fn completions(&self) -> std::sync::MutexGuard<'_, Vec<Completion>> {
        self.completions.lock().unwrap()
    }

    /// Extract the local-activity marker types from a batch of decisions, in
    /// order (mirrors what the server would persist as `MarkerRecorded` events).
    fn marker_activity_types(decisions: &[Decision]) -> Vec<String> {
        decisions
            .iter()
            .filter_map(local_activity_marker)
            .filter_map(|details| decode_local_activity_marker(&details).ok())
            .map(|marker| marker.activity_type)
            .collect()
    }
}

/// If `decision` is a local-activity `RecordMarker`, return its marker details.
fn local_activity_marker(decision: &Decision) -> Option<Vec<u8>> {
    if decision.decision_type != DecisionType::RecordMarker {
        return None;
    }
    let crabdance_proto::shared::DecisionAttributes::RecordMarkerDecisionAttributes(attrs) =
        decision.attributes.as_ref()?
    else {
        return None;
    };
    if attrs.marker_name != LOCAL_ACTIVITY_MARKER_NAME {
        return None;
    }
    attrs.details.clone()
}

fn build_task(
    token: Vec<u8>,
    events: &[HistoryEvent],
    previous_started_event_id: i64,
    started_event_id: i64,
    next_event_id: i64,
) -> PollForDecisionTaskResponse {
    PollForDecisionTaskResponse {
        task_token: token,
        workflow_execution: Some(WorkflowExecution {
            workflow_id: "wf-heartbeat".to_string(),
            run_id: "run-heartbeat".to_string(),
        }),
        workflow_type: Some(WorkflowType {
            name: "SequentialLocalActivityWorkflow".to_string(),
        }),
        history: Some(History {
            events: events.to_vec(),
        }),
        previous_started_event_id,
        started_event_id,
        attempt: 0,
        backlog_count_hint: 0,
        next_page_token: None,
        query: None,
        workflow_execution_task_list: None,
        scheduled_timestamp: None,
        started_timestamp: None,
        queries: None,
        next_event_id,
        total_history_bytes: 0,
    }
}

#[async_trait::async_trait]
impl WorkflowService for HeartbeatServer {
    type Error = TransportError;

    async fn respond_decision_task_completed(
        &self,
        request: RespondDecisionTaskCompletedRequest,
    ) -> Result<RespondDecisionTaskCompletedResponse, Self::Error> {
        let force = request.force_create_new_decision_task;
        let marker_activity_types = HeartbeatServer::marker_activity_types(&request.decisions);
        let has_complete_workflow = request
            .decisions
            .iter()
            .any(|d| d.decision_type == DecisionType::CompleteWorkflowExecution);

        // Local-activity markers the worker recorded, kept to persist as
        // `MarkerRecorded` events on a heartbeat so the follow-up task's replay
        // resolves them from history (and never re-runs the activity).
        let recorded_markers: Vec<(String, Vec<u8>)> = request
            .decisions
            .iter()
            .filter_map(|d| local_activity_marker(d).map(|details| (marker_name(d), details)))
            .collect();

        self.completions.lock().unwrap().push(Completion {
            force_create_new_decision_task: force,
            marker_activity_types,
            has_complete_workflow,
        });

        if !force {
            // Terminal (or non-heartbeat) completion: no follow-up task.
            return Ok(RespondDecisionTaskCompletedResponse {
                decision_task: None,
            });
        }

        // Heartbeat: persist the markers and mint the follow-up decision task.
        let mut history = self.history.lock().unwrap();
        let old_prev_started = history.prev_started_event_id;

        let dt_completed_id = history.next_event_id;
        history.events.push(bare_event(
            dt_completed_id,
            EventType::DecisionTaskCompleted,
        ));
        history.next_event_id += 1;

        for (marker_name, details) in recorded_markers {
            let id = history.next_event_id;
            history.events.push(HistoryEvent {
                event_id: id,
                timestamp: 0,
                event_type: EventType::MarkerRecorded,
                version: 0,
                task_id: 0,
                attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                    MarkerRecordedEventAttributes {
                        marker_name,
                        details: Some(details),
                        decision_task_completed_event_id: dt_completed_id,
                        header: None,
                    },
                ))),
            });
            history.next_event_id += 1;
        }

        let dt_scheduled_id = history.next_event_id;
        history.events.push(bare_event(
            dt_scheduled_id,
            EventType::DecisionTaskScheduled,
        ));
        history.next_event_id += 1;

        let dt_started_id = history.next_event_id;
        history
            .events
            .push(bare_event(dt_started_id, EventType::DecisionTaskStarted));
        history.next_event_id += 1;
        history.prev_started_event_id = dt_started_id;

        history.token_counter += 1;
        let token = format!("token-{}", history.token_counter + 1).into_bytes();
        let task = build_task(
            token,
            &history.events,
            old_prev_started,
            dt_started_id,
            history.next_event_id,
        );

        Ok(RespondDecisionTaskCompletedResponse {
            decision_task: Some(task),
        })
    }

    async fn respond_query_task_completed(
        &self,
        _request: RespondQueryTaskCompletedRequest,
    ) -> Result<RespondQueryTaskCompletedResponse, Self::Error> {
        panic!("query task completion is not expected in the heartbeat test");
    }

    async fn respond_decision_task_failed(
        &self,
        request: RespondDecisionTaskFailedRequest,
    ) -> Result<RespondDecisionTaskFailedResponse, Self::Error> {
        let details = request
            .details
            .map(|d| String::from_utf8_lossy(&d).into_owned())
            .unwrap_or_default();
        panic!("decision task must not fail while local activities heartbeat: {details}");
    }

    // ---- Unused by this test ------------------------------------------------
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

/// Marker name of a `RecordMarker` decision (empty for non-markers).
fn marker_name(decision: &Decision) -> String {
    if let Some(crabdance_proto::shared::DecisionAttributes::RecordMarkerDecisionAttributes(
        attrs,
    )) = decision.attributes.as_ref()
    {
        attrs.marker_name.clone()
    } else {
        String::new()
    }
}

#[tokio::test(start_paused = true)]
async fn test_local_activities_exceeding_decision_timeout_complete_via_heartbeats() {
    // Registry with the workflow and its three local activities.
    let registry = WorkflowRegistry::new();
    registry.register_workflow(
        "SequentialLocalActivityWorkflow",
        Box::new(SequentialLocalActivityWorkflow),
    );
    for activity_type in ACTIVITY_TYPES {
        registry.register_activity(activity_type, Box::new(SleeperActivity(activity_type)));
    }
    let registry = Arc::new(registry);

    // Local activity executor draining the shared queue in the background.
    let queue = LocalActivityQueue::new();
    let executor_registry = registry.clone();
    let la_queue = queue.clone();
    tokio::spawn(async move {
        LocalActivityExecutor::new(executor_registry, la_queue, None)
            .run()
            .await;
    });

    // Disable deadlock detection so the dispatcher pump runs inline: under a
    // paused clock the detached-thread detector would race the virtual timer.
    let options = WorkerOptions {
        deadlock_detection_timeout: Duration::ZERO,
        ..Default::default()
    };

    let executor = Arc::new(WorkflowExecutor::new(
        registry,
        Arc::new(WorkflowCache::new(10)),
        options,
        "test-task-list".to_string(),
        queue,
        None,
    ));

    let service = Arc::new(HeartbeatServer::new());
    let initial_task = service.initial_task();

    let handler = DecisionTaskHandler::new(
        service.clone(),
        executor,
        "test-identity".to_string(),
        "checksum".to_string(),
    );

    // Runs the workflow to completion across heartbeated decision tasks.
    handler
        .handle(initial_task)
        .await
        .expect("workflow with long local activities should complete via heartbeats");

    let completions = service.completions();

    // Deadline-derived timing (not a fixed interval): with a 5s decision timeout
    // the heartbeat fires at 4s. The three 3s activities run at [0,3], [3,6],
    // [6,9]; the first two straddle a 4s deadline boundary, so exactly two
    // heartbeats occur before the workflow completes on the third task.
    assert_eq!(
        completions
            .iter()
            .map(|c| c.force_create_new_decision_task)
            .collect::<Vec<_>>(),
        vec![true, true, false],
        "expected two heartbeats then a final completion: {completions:?}"
    );
    // Each heartbeat records exactly the single marker that completed on it — no
    // marker is re-recorded on a follow-up task.
    assert_eq!(completions[0].marker_activity_types, vec!["la_first"]);
    assert_eq!(completions[1].marker_activity_types, vec!["la_second"]);
    assert_eq!(completions[2].marker_activity_types, vec!["la_third"]);

    let heartbeats = completions
        .iter()
        .filter(|c| c.force_create_new_decision_task)
        .count();
    assert!(
        heartbeats >= 1,
        "expected at least one heartbeat, got completions: {completions:?}"
    );
    let last = completions.last().expect("at least one completion");
    assert!(
        !last.force_create_new_decision_task,
        "the final completion must not request another heartbeat: {completions:?}"
    );
    assert!(
        last.has_complete_workflow,
        "the final completion must complete the workflow: {completions:?}"
    );

    // Every local-activity marker, concatenated across all decision tasks in the
    // order the server received them.
    let recorded_markers: Vec<String> = completions
        .iter()
        .flat_map(|c| c.marker_activity_types.iter().cloned())
        .collect();

    // 1) Markers appear in program order across the heartbeats.
    assert_eq!(
        recorded_markers,
        ACTIVITY_TYPES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
        "local-activity markers must be recorded in program order across heartbeats"
    );

    // 2) No duplicate markers on any follow-up task: each activity is recorded
    //    exactly once even though the workflow re-executes from the start on
    //    every heartbeated decision task.
    let mut sorted = recorded_markers.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(
        sorted.len(),
        recorded_markers.len(),
        "no local-activity marker may be recorded twice: {recorded_markers:?}"
    );
}
