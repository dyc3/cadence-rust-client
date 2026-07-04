use std::collections::HashMap;
use std::sync::Arc;

use futures::FutureExt;
use tracing::{error, info};

use crabdance_core::{CadenceError, TransportError};
use crabdance_proto::shared::DecisionTaskFailedCause;
use crabdance_proto::workflow_service::*;

use crate::executor::workflow::WorkflowExecutor;

/// Build the `RespondDecisionTaskCompleted` request, threading the worker binary
/// checksum (#118) into the response.
fn build_completed_request(
    task_token: Vec<u8>,
    decisions: Vec<crabdance_proto::shared::Decision>,
    identity: String,
    binary_checksum: String,
    query_results: HashMap<String, WorkflowQueryResult>,
) -> RespondDecisionTaskCompletedRequest {
    RespondDecisionTaskCompletedRequest {
        task_token,
        decisions,
        identity,
        execution_context: None,
        binary_checksum,
        query_results: Some(query_results),
        force_create_new_decision_task: false,
        sticky_attributes: None,
        return_new_decision_task: false,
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
        }
    }

    pub async fn handle(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<RespondDecisionTaskCompletedResponse, CadenceError> {
        if task.task_token.is_empty() {
            return Err(CadenceError::Other("Empty task token received".into()));
        }

        // Execute workflow logic with panic protection
        let executor = self.executor.clone();
        let task_clone = task.clone();

        let result = std::panic::AssertUnwindSafe(async move {
            executor.execute_decision_task(task_clone).await
        })
        .catch_unwind()
        .await;

        let execution_result = match result {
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
        };

        match execution_result {
            Ok((decisions, query_results)) => {
                // Respond with decisions
                info!(
                    decision_count = decisions.len(),
                    "responding with decisions"
                );
                let response = self
                    .service
                    .respond_decision_task_completed(build_completed_request(
                        task.task_token,
                        decisions,
                        self.identity.clone(),
                        self.binary_checksum.clone(),
                        query_results,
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

                Ok(response?)
            }
            Err(e) => {
                // Respond with failure
                let details = Some(format!("Workflow execution failed: {}", e).into_bytes());
                let _ = self
                    .service
                    .respond_decision_task_failed(build_failed_request(
                        task.task_token,
                        self.identity.clone(),
                        self.binary_checksum.clone(),
                        DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure,
                        details,
                    ))
                    .await;

                // Still return error to log/metrics
                Err(e)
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
        );
        assert_eq!(req.binary_checksum, "abc123checksum");
        assert_eq!(req.identity, "worker-identity");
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
}
