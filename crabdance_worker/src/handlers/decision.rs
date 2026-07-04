use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use tracing::{error, info, warn};

use crabdance_core::{CadenceError, TransportError};
use crabdance_proto::shared::{DecisionTaskFailedCause, TaskList, TaskListKind};
use crabdance_proto::workflow_service::*;

use crate::executor::workflow::WorkflowExecutor;

/// Map a decision-task execution error to the failure cause reported to the
/// server (#113).
///
/// Go's client reports most decision failures as
/// `WorkflowWorkerUnhandledFailure` (`errorToFailDecisionTask`). We additionally
/// distinguish non-determinism: a divergent replay means the worker's cached /
/// sticky state is unusable, so we report `ResetStickyTasklist` to drop the
/// sticky affinity and force a full-history replay on the next attempt. The
/// Cadence `DecisionTaskFailedCause` enum has no dedicated non-determinism value,
/// so this is the closest faithful remediation.
fn map_failure_cause(err: &CadenceError) -> DecisionTaskFailedCause {
    match err {
        CadenceError::NonDeterministic(_) => DecisionTaskFailedCause::ResetStickyTasklist,
        _ => DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure,
    }
}

/// Sticky execution parameters attached to decision completions when sticky
/// execution is enabled (Go's `StickyExecutionAttributes`). When present, the
/// server routes follow-up decision tasks for this execution to the worker's
/// sticky task list so it can resume from the cached dispatcher state instead of
/// replaying the full history.
#[derive(Clone, Debug)]
pub struct StickyConfig {
    /// The worker's sticky task list the server should route follow-up decision
    /// tasks to. Must match the task list the decision poller polls.
    pub task_list: String,
    /// Schedule-to-start timeout for tasks dispatched to the sticky task list.
    pub schedule_to_start_timeout: Duration,
}

impl StickyConfig {
    fn to_attributes(&self) -> StickyExecutionAttributes {
        StickyExecutionAttributes {
            worker_task_list: Some(TaskList {
                name: self.task_list.clone(),
                kind: TaskListKind::Sticky,
            }),
            // Round up to whole seconds like Go's `common.Int32Ceil`.
            schedule_to_start_timeout_seconds: self.schedule_to_start_timeout.as_secs_f64().ceil()
                as i32,
        }
    }
}

/// Build the `RespondDecisionTaskCompleted` request, threading the worker binary
/// checksum (#118) and, when sticky execution is enabled, the sticky execution
/// attributes (#117) into the response.
///
/// When sticky execution is enabled we set `return_new_decision_task` so the
/// server can piggyback the next decision task on the completion response,
/// avoiding a poll round-trip (Go's `internal_task_pollers.go`
/// `handleDecisionTaskCompletedRequest`: `newCompleteRequest` sets it `true` and
/// only the sticky-disabled branch flips it back to `false` — net: `true` iff
/// sticky is enabled). The inline task is consumed in
/// [`DecisionTaskHandler::handle`].
///
/// End-to-end sticky routing (server dispatching the next decision task to the
/// sticky task list) should be verified against a real Cadence server; this only
/// populates the request the client sends.
///
/// Direct/legacy query tasks (the singular `query` field on the poll response) do
/// not flow through this builder at all — they are answered via a separate
/// `RespondQueryTaskCompleted` RPC (see [`DecisionTaskHandler::handle_query_task`]),
/// matching Go's `task.Query == nil` guards in `internal_task_handlers.go`.
/// Consistent queries (the `queries` map) still ride along on a normal decision
/// completion here and keep sticky attributes.
fn build_completed_request(
    task_token: Vec<u8>,
    decisions: Vec<crabdance_proto::shared::Decision>,
    identity: String,
    binary_checksum: String,
    query_results: HashMap<String, WorkflowQueryResult>,
    sticky: Option<&StickyConfig>,
    force_create_new_decision_task: bool,
) -> RespondDecisionTaskCompletedRequest {
    // When the worker is force-completing this task to heartbeat while local
    // activities are still running (Go's `forceCreateNewDecisionTask`), it needs
    // the follow-up decision task returned so it can continue the execution —
    // even without sticky execution. Request the inline task whenever sticky is
    // enabled OR we are heartbeating.
    let return_new_decision_task = sticky.is_some() || force_create_new_decision_task;
    RespondDecisionTaskCompletedRequest {
        task_token,
        decisions,
        identity,
        execution_context: None,
        binary_checksum,
        query_results: Some(query_results),
        force_create_new_decision_task,
        sticky_attributes: sticky.map(StickyConfig::to_attributes),
        return_new_decision_task,
        complete_execution_signal_decision_task: false,
    }
}

/// Build the `RespondDecisionTaskFailed` request, threading the worker binary
/// checksum (#118) into the response.
fn build_failed_request(
    task_token: Vec<u8>,
    identity: String,
    binary_checksum: String,
    cause: DecisionTaskFailedCause,
    details: Option<Vec<u8>>,
) -> RespondDecisionTaskFailedRequest {
    RespondDecisionTaskFailedRequest {
        task_token,
        cause,
        details,
        identity,
        binary_checksum,
    }
}

/// Decision task handler
pub struct DecisionTaskHandler {
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    executor: Arc<WorkflowExecutor>,
    identity: String,
    /// Worker binary checksum sent on decision-task responses (Go's per-decision
    /// binary checksum).
    binary_checksum: String,
    /// Sticky execution parameters, `Some` when sticky execution is enabled.
    /// When set, decision completions carry `StickyExecutionAttributes` (#117).
    sticky: Option<StickyConfig>,
}

impl DecisionTaskHandler {
    pub fn new(
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
        executor: Arc<WorkflowExecutor>,
        identity: String,
        binary_checksum: String,
    ) -> Self {
        Self {
            service,
            executor,
            identity,
            binary_checksum,
            sticky: None,
        }
    }

    /// Enable sticky execution so decision completions carry
    /// `StickyExecutionAttributes` routing follow-up tasks to `config.task_list`.
    pub fn with_sticky(mut self, config: StickyConfig) -> Self {
        self.sticky = Some(config);
        self
    }

    pub async fn handle(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<RespondDecisionTaskCompletedResponse, CadenceError> {
        // Consume any decision task the server returns inline on the completion
        // response (`return_new_decision_task`, set when sticky execution is
        // enabled). Go's `workflowTaskPoller.processWorkflowTask` loops on
        // `response.DecisionTask`, re-processing the piggybacked task instead of
        // discarding it and polling again. We mirror that loop here so the sticky
        // fast-path is actually exercised.
        if task.task_token.is_empty() {
            return Err(CadenceError::Other("Empty task token received".into()));
        }

        // Direct (legacy) query task: the server polled with the singular `query`
        // field set. Answer it via `RespondQueryTaskCompleted` and return without
        // emitting decisions or touching sticky state, mirroring Go's
        // `task.Query != nil` path in `internal_task_pollers.go` /
        // `internal_task_handlers.go`. A query task is never piggybacked inline on
        // a completion response, so this only needs handling before the loop.
        if task.query.is_some() {
            self.handle_query_task(task).await?;
            return Ok(RespondDecisionTaskCompletedResponse {
                decision_task: None,
            });
        }

        let mut task = task;
        loop {
            if task.task_token.is_empty() {
                return Err(CadenceError::Other("Empty task token received".into()));
            }

            let execution_result = self.execute_with_panic_guard(task.clone()).await;

            match execution_result {
                Ok((decisions, query_results, force_create_new_decision_task)) => {
                    // Respond with decisions
                    info!(
                        decision_count = decisions.len(),
                        force_create_new_decision_task, "responding with decisions"
                    );
                    let response = self
                        .service
                        .respond_decision_task_completed(build_completed_request(
                            task.task_token,
                            decisions,
                            self.identity.clone(),
                            self.binary_checksum.clone(),
                            query_results,
                            self.sticky.as_ref(),
                            force_create_new_decision_task,
                        ))
                        .await;

                    match &response {
                        Ok(_) => {
                            info!("successfully responded to decision task")
                        }
                        Err(e) => error!(
                            error = %e,
                            "failed to respond to decision task"
                        ),
                    }

                    let response = response?;

                    // If the server piggybacked the next decision task on the
                    // response, execute it in-place rather than discarding it and
                    // waiting for the next poll (Go's `processWorkflowTask` loop).
                    if let Some(next_task) = response.decision_task {
                        info!("consuming decision task returned inline on completion");
                        task = next_task;
                        continue;
                    }

                    return Ok(response);
                }
                Err(e) => {
                    // Respond with failure, mapping the error to a specific cause
                    // (#113) instead of always reporting an unhandled failure.
                    let cause = map_failure_cause(&e);
                    let details = Some(format!("Workflow execution failed: {}", e).into_bytes());
                    if let Err(respond_err) = self
                        .service
                        .respond_decision_task_failed(build_failed_request(
                            task.task_token,
                            self.identity.clone(),
                            self.binary_checksum.clone(),
                            cause,
                            details,
                        ))
                        .await
                    {
                        // Do not silently drop the respond error (#113): log it so a
                        // failed RespondDecisionTaskFailed is observable.
                        warn!(
                            error = %respond_err,
                            "failed to respond decision task failed"
                        );
                    }

                    // Still return error to log/metrics
                    return Err(e);
                }
            }
        }
    }

    /// Answer a direct (legacy) query task via `RespondQueryTaskCompleted`.
    ///
    /// Rebuilds workflow state (replaying history or resuming the sticky cache),
    /// evaluates the singular `query`, and responds with the answer or, on any
    /// failure (unknown query type, handler error, replay/infra error, or a
    /// panic), a query-failed result carrying the error message. Emits no
    /// decisions and does not mutate sticky state, matching Go's `completeWorkflow`
    /// query branch in `internal_task_handlers.go`.
    async fn handle_query_task(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<(), CadenceError> {
        let task_token = task.task_token.clone();

        let query_result = match self.execute_query_with_panic_guard(task).await {
            Ok(result) => result,
            Err(e) => {
                // Surface any evaluation failure as a query-failed result rather
                // than failing the decision task (Go returns
                // QueryTaskCompletedTypeFailed with the error message).
                warn!(error = %e, "query task evaluation failed");
                WorkflowQueryResult {
                    query_type: None,
                    answer: None,
                    error_message: Some(format!("{}", e)),
                    query_result_type: QueryResultType::Failed,
                }
            }
        };

        let response = self
            .service
            .respond_query_task_completed(RespondQueryTaskCompletedRequest {
                task_token,
                result: Some(query_result),
            })
            .await;

        match &response {
            Ok(_) => info!("successfully responded to query task"),
            Err(e) => error!(error = %e, "failed to respond to query task"),
        }

        response?;
        Ok(())
    }

    /// Evaluate a query task under panic protection, translating a caught panic
    /// into a `CadenceError` so the caller can report a query-failed result
    /// instead of unwinding the worker loop.
    async fn execute_query_with_panic_guard(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<WorkflowQueryResult, CadenceError> {
        let executor = self.executor.clone();
        let result =
            std::panic::AssertUnwindSafe(async move { executor.execute_query_task(task).await })
                .catch_unwind()
                .await;

        match result {
            Ok(res) => res,
            Err(panic_info) => {
                let panic_msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                    s.to_string()
                } else {
                    "Unknown panic".to_string()
                };
                error!(panic_msg = %panic_msg, "workflow panicked during query");
                Err(CadenceError::Other(format!(
                    "Workflow panic: {}",
                    panic_msg
                )))
            }
        }
    }

    /// Execute a decision task under panic protection, translating a caught panic
    /// into a `CadenceError` so the caller can fail the decision task instead of
    /// unwinding the worker loop.
    async fn execute_with_panic_guard(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<
        (
            Vec<crabdance_proto::shared::Decision>,
            HashMap<String, WorkflowQueryResult>,
            bool,
        ),
        CadenceError,
    > {
        let executor = self.executor.clone();
        let result =
            std::panic::AssertUnwindSafe(async move { executor.execute_decision_task(task).await })
                .catch_unwind()
                .await;

        match result {
            Ok(res) => res,
            Err(panic_info) => {
                let panic_msg = if let Some(s) = panic_info.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = panic_info.downcast_ref::<&str>() {
                    s.to_string()
                } else {
                    "Unknown panic".to_string()
                };
                error!(panic_msg = %panic_msg, "workflow panicked");
                Err(CadenceError::Other(format!(
                    "Workflow panic: {}",
                    panic_msg
                )))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_completed_request_carries_binary_checksum() {
        let req = build_completed_request(
            vec![1, 2, 3],
            Vec::new(),
            "worker-identity".to_string(),
            "abc123checksum".to_string(),
            HashMap::new(),
            None,
            false,
        );
        assert_eq!(req.binary_checksum, "abc123checksum");
        assert_eq!(req.identity, "worker-identity");
    }

    #[test]
    fn test_completed_request_carries_sticky_attributes_when_enabled() {
        let sticky = StickyConfig {
            task_list: "tasklist-worker1-sticky".to_string(),
            schedule_to_start_timeout: Duration::from_secs(5),
        };
        let req = build_completed_request(
            vec![1],
            Vec::new(),
            "id".to_string(),
            "cs".to_string(),
            HashMap::new(),
            Some(&sticky),
            false,
        );
        let attrs = req
            .sticky_attributes
            .expect("sticky attributes should be set when sticky is enabled");
        let task_list = attrs.worker_task_list.expect("worker task list");
        assert_eq!(task_list.name, "tasklist-worker1-sticky");
        assert_eq!(task_list.kind, TaskListKind::Sticky);
        assert_eq!(attrs.schedule_to_start_timeout_seconds, 5);
    }

    #[test]
    fn test_sticky_schedule_to_start_timeout_rounds_up() {
        let sticky = StickyConfig {
            task_list: "sticky".to_string(),
            schedule_to_start_timeout: Duration::from_millis(2500),
        };
        assert_eq!(sticky.to_attributes().schedule_to_start_timeout_seconds, 3);
    }

    #[test]
    fn test_completed_request_omits_sticky_attributes_when_disabled() {
        let req = build_completed_request(
            vec![1],
            Vec::new(),
            "id".to_string(),
            "cs".to_string(),
            HashMap::new(),
            None,
            false,
        );
        assert!(req.sticky_attributes.is_none());
    }

    #[test]
    fn test_return_new_decision_task_set_when_sticky_enabled() {
        // Go sets `ReturnNewDecisionTask` true only when sticky execution is
        // enabled, so the server can piggyback the next task on the completion.
        let sticky = StickyConfig {
            task_list: "sticky".to_string(),
            schedule_to_start_timeout: Duration::from_secs(5),
        };
        let req = build_completed_request(
            vec![1],
            Vec::new(),
            "id".to_string(),
            "cs".to_string(),
            HashMap::new(),
            Some(&sticky),
            false,
        );
        assert!(req.return_new_decision_task);
    }

    #[test]
    fn test_return_new_decision_task_clear_when_sticky_disabled() {
        let req = build_completed_request(
            vec![1],
            Vec::new(),
            "id".to_string(),
            "cs".to_string(),
            HashMap::new(),
            None,
            false,
        );
        assert!(!req.return_new_decision_task);
    }

    #[test]
    fn test_force_create_new_decision_task_propagates_and_requests_inline_task() {
        // A decision-task heartbeat (local activities still running) sets
        // `force_create_new_decision_task` and asks the server to return the
        // follow-up task inline so the worker can continue — even without sticky.
        let req = build_completed_request(
            vec![1],
            Vec::new(),
            "id".to_string(),
            "cs".to_string(),
            HashMap::new(),
            None,
            true,
        );
        assert!(req.force_create_new_decision_task);
        assert!(
            req.return_new_decision_task,
            "heartbeat must request the follow-up decision task inline"
        );
    }

    #[test]
    fn test_failed_request_carries_binary_checksum() {
        let req = build_failed_request(
            vec![4, 5, 6],
            "worker-identity".to_string(),
            "abc123checksum".to_string(),
            DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure,
            Some(b"boom".to_vec()),
        );
        assert_eq!(req.binary_checksum, "abc123checksum");
        assert_eq!(
            req.cause,
            DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure
        );
    }

    #[test]
    fn test_non_determinism_maps_to_reset_sticky_tasklist() {
        let nd = crabdance_core::error::factory::non_deterministic_error(
            crabdance_core::NonDeterminismReason::Mismatch,
            "MyWorkflow",
            "wid",
            "rid",
            "tasklist",
            "domain",
            None,
            None,
        );
        let err: CadenceError = nd.into();
        assert_eq!(
            map_failure_cause(&err),
            DecisionTaskFailedCause::ResetStickyTasklist
        );
    }

    #[test]
    fn test_generic_error_maps_to_unhandled_failure() {
        let err = CadenceError::Other("boom".into());
        assert_eq!(
            map_failure_cause(&err),
            DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure
        );
    }

    #[test]
    fn test_deadlock_maps_to_unhandled_failure() {
        let err = CadenceError::PotentialDeadlock("stuck".to_string());
        assert_eq!(
            map_failure_cause(&err),
            DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure
        );
    }
}
