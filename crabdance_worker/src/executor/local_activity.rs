//! Local activity executor for running local activities in-process.
//!
//! This module provides the executor for local activities, which runs
//! activities synchronously in the workflow worker process without
//! scheduling through the Cadence server.

use crate::local_activity_queue::{LocalActivityQueue, LocalActivityTask};
use crate::registry::{ActivityError, Registry};
use crabdance_activity::ActivityContext;
use crabdance_core::{DataConverter, JsonDataConverter, RetryPolicy};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tracing::{debug, error, info, warn};

/// Local activity executor
///
/// Polls local activity tasks from the queue and executes them using
/// the activity registry. Results are sent back to the workflow via
/// the task's result channel.
pub struct LocalActivityExecutor {
    registry: Arc<dyn Registry>,
    queue: LocalActivityQueue,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    data_converter: Arc<dyn DataConverter>,
}

impl LocalActivityExecutor {
    /// Create a new local activity executor
    pub fn new(
        registry: Arc<dyn Registry>,
        queue: LocalActivityQueue,
        resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        Self {
            registry,
            queue,
            resources,
            data_converter: Arc::new(JsonDataConverter),
        }
    }

    /// Inject the worker's configured payload converter, threaded into every
    /// local `ActivityContext` this executor builds.
    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.data_converter = converter;
        self
    }

    /// Run the executor loop
    ///
    /// This method continuously polls for local activity tasks and executes them.
    /// It runs until the queue is closed (all senders dropped).
    pub async fn run(&self) {
        info!("starting local activity executor loop");

        while let Some(task) = self.queue.recv().await {
            info!(
                activity_id = %task.activity_id,
                activity_type = %task.activity_type,
                attempt = task.attempt,
                "received local activity task"
            );

            // Execute with retry - result is sent directly to the workflow via task.result_sender
            let _ = self.execute_with_retry(task).await;
        }

        info!("local activity executor loop ended");
    }

    /// Execute a local activity with retry logic
    async fn execute_with_retry(
        &self,
        mut task: LocalActivityTask,
    ) -> Result<Vec<u8>, ActivityError> {
        let mut attempt = task.attempt;
        let retry_policy = task.options.retry_policy.clone();
        let deadline = task.scheduled_time + task.options.schedule_to_close_timeout;

        loop {
            // Check timeout before attempting execution
            if SystemTime::now() >= deadline {
                warn!(
                    activity_type = %task.activity_type,
                    activity_id = %task.activity_id,
                    attempt,
                    "local activity timed out"
                );
                let error =
                    ActivityError::Timeout(crabdance_proto::shared::TimeoutType::ScheduleToClose);
                let _ = task.result_sender.send(Err(error.clone()));
                return Err(error);
            }

            // Execute the activity
            let result = self.execute_once(&task, attempt).await;

            match result {
                Ok(output) => {
                    info!(
                        activity_type = %task.activity_type,
                        activity_id = %task.activity_id,
                        attempt,
                        "local activity succeeded"
                    );
                    let _ = task.result_sender.send(Ok(output.clone()));
                    return Ok(output);
                }
                Err(err) if !should_retry(&err, &retry_policy, attempt) => {
                    error!(
                        activity_type = %task.activity_type,
                        activity_id = %task.activity_id,
                        error = %err,
                        "local activity failed permanently"
                    );
                    let _ = task.result_sender.send(Err(err.clone()));
                    return Err(err);
                }
                Err(err) => {
                    warn!(
                        activity_type = %task.activity_type,
                        activity_id = %task.activity_id,
                        attempt,
                        error = %err,
                        "local activity failed, may retry"
                    );

                    // Calculate backoff and check if we have time to retry
                    let backoff = calculate_backoff(&retry_policy, attempt);
                    let backoff_deadline = SystemTime::now() + backoff;

                    if backoff_deadline >= deadline {
                        warn!(
                            backoff_ms = backoff.as_millis(),
                            "no time for backoff, failing activity"
                        );
                        let timeout_error = ActivityError::Timeout(
                            crabdance_proto::shared::TimeoutType::ScheduleToClose,
                        );
                        let _ = task.result_sender.send(Err(timeout_error.clone()));
                        return Err(timeout_error);
                    }

                    info!(
                        activity_type = %task.activity_type,
                        backoff_ms = backoff.as_millis(),
                        "retrying local activity after backoff"
                    );

                    // Wait for backoff
                    tokio::time::sleep(backoff).await;
                    attempt += 1;
                    task.attempt = attempt;
                }
            }
        }
    }

    /// Execute a single attempt of a local activity task
    async fn execute_once(
        &self,
        task: &LocalActivityTask,
        attempt: i32,
    ) -> Result<Vec<u8>, ActivityError> {
        // Get activity from registry
        let activity = self
            .registry
            .get_activity(&task.activity_type)
            .ok_or_else(|| {
                ActivityError::execution_failed(format!(
                    "Activity '{}' not registered",
                    task.activity_type
                ))
            })?;

        // Create activity context for local activity
        let ctx = match &self.resources {
            Some(resources) => ActivityContext::new_for_local_activity_with_resources(
                task.workflow_info.clone(),
                task.activity_type.clone(),
                task.activity_id.clone(),
                attempt,
                task.scheduled_time,
                resources.clone(),
            ),
            None => ActivityContext::new_for_local_activity(
                task.workflow_info.clone(),
                task.activity_type.clone(),
                task.activity_id.clone(),
                attempt,
                task.scheduled_time,
            ),
        }
        .with_converter(self.data_converter.clone());

        info!(
            activity_type = %task.activity_type,
            activity_id = %task.activity_id,
            attempt,
            "executing local activity"
        );

        // Calculate remaining time until deadline
        let deadline = task.scheduled_time + task.options.schedule_to_close_timeout;
        let now = SystemTime::now();
        let remaining = deadline
            .duration_since(now)
            .unwrap_or(Duration::from_secs(0));

        // Clone args before moving into spawn
        let args = task.args.clone();
        let ctx_ref = &ctx;
        let future = activity.execute(ctx_ref, args);

        // Execute with timeout
        match tokio::time::timeout(remaining, async move {
            tokio::spawn(future).await.map_err(|e| {
                ActivityError::Panic(crabdance_workflow::future::boxed_error(format!(
                    "Activity panicked: {}",
                    e
                )))
            })?
        })
        .await
        {
            Ok(result) => result,
            Err(_) => Err(ActivityError::Timeout(
                crabdance_proto::shared::TimeoutType::ScheduleToClose,
            )),
        }
    }
}

/// Check if an activity error should be retried
fn should_retry(error: &ActivityError, retry_policy: &Option<RetryPolicy>, attempt: i32) -> bool {
    let Some(policy) = retry_policy else {
        return false;
    };

    // Check max attempts (0 means unlimited)
    if policy.maximum_attempts > 0 && attempt >= policy.maximum_attempts - 1 {
        warn!(
            attempt = attempt + 1,
            max_attempts = policy.maximum_attempts,
            "max attempts reached, not retrying"
        );
        return false;
    }

    // An error whose Go-scheme reason is declared non-retryable by the policy is
    // never retried, regardless of variant. Mirrors the Go client's
    // `getRetryBackoffWithNowTime` `NonRetriableErrorReasons` check, where the
    // reason is derived from `getErrorDetails`.
    if !policy.non_retryable_error_types.is_empty() {
        let reason = error_reason(error);
        if policy.non_retryable_error_types.contains(&reason) {
            debug!(%reason, "error reason listed as non-retryable in policy");
            return false;
        }
    }

    // Check error type - non-retryable errors should not be retried
    match error {
        ActivityError::NonRetryable(_) => {
            debug!("error is explicitly non-retryable");
            false
        }
        ActivityError::Cancelled => {
            debug!("activity was cancelled, not retrying");
            false
        }
        ActivityError::Timeout(_) => {
            debug!("timeout error, not retrying");
            false
        }
        ActivityError::ResultPending => {
            // Async completion is not a failure; never retry.
            false
        }
        ActivityError::Retryable(_) | ActivityError::RetryableWithDelay(_, _) => {
            debug!("error is retryable");
            true
        }
        ActivityError::ExecutionFailed(_)
        | ActivityError::Panic(_)
        | ActivityError::Application(_)
        | ActivityError::Custom { .. } => {
            debug!("execution error, will retry");
            true
        }
    }
}

/// Compute the Go-scheme failure reason for an activity error, used to match
/// against the retry policy's `non_retryable_error_types`.
///
/// Mirrors the Go client's `getErrorDetails`: a custom error yields its
/// caller-chosen reason, while every other variant collapses to an
/// SDK-internal reason (`cadenceInternal:Generic`, `:Panic`, `:Canceled`, or a
/// `:Timeout <type>`). The mapping is delegated to the single canonical bridge
/// so this stays in lockstep with the wire encoding.
fn error_reason(error: &ActivityError) -> String {
    let cadence_error = crate::error_encoding_bridge::activity_error_to_cadence(error);
    crabdance_core::encode_error_details(&cadence_error)
        .map(|(reason, _)| reason)
        .unwrap_or_else(|_| crabdance_core::ERR_REASON_GENERIC.to_string())
}

/// Calculate backoff duration for a retry attempt
fn calculate_backoff(retry_policy: &Option<RetryPolicy>, attempt: i32) -> Duration {
    let Some(policy) = retry_policy else {
        return Duration::from_secs(1);
    };

    // Calculate exponential backoff: initial_interval * (backoff_coefficient ^ attempt)
    let backoff_millis =
        policy.initial_interval.as_millis() as f64 * policy.backoff_coefficient.powi(attempt);

    let backoff = Duration::from_millis(backoff_millis as u64);

    // Cap at maximum interval
    if backoff > policy.maximum_interval {
        debug!(
            max_interval_ms = policy.maximum_interval.as_millis(),
            "backoff capped at maximum"
        );
        policy.maximum_interval
    } else {
        backoff
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{Activity, WorkflowRegistry};
    use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};
    use crabdance_workflow::LocalActivityOptions;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::time::{Duration, SystemTime};
    use tokio::sync::oneshot;

    // Test activity that returns success
    #[derive(Clone)]
    struct SuccessActivity;
    impl Activity for SuccessActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            Box::pin(async move { Ok(input.unwrap_or_else(|| b"success".to_vec())) })
        }
    }

    // Test activity that returns an error
    #[derive(Clone)]
    struct FailActivity;
    impl Activity for FailActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            Box::pin(async move { Err(ActivityError::execution_failed("test error")) })
        }
    }

    fn create_test_workflow_info() -> WorkflowInfo {
        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: "test-workflow".to_string(),
                run_id: "test-run".to_string(),
            },
            workflow_type: WorkflowType {
                name: "TestWorkflow".to_string(),
            },
            task_list: "test-task-list".to_string(),
            start_time: chrono::Utc::now(),
            execution_start_to_close_timeout: Duration::from_secs(3600),
            task_start_to_close_timeout: Duration::from_secs(10),
            attempt: 1,
            continued_execution_run_id: None,
            parent_workflow_execution: None,
            cron_schedule: None,
            memo: None,
            search_attributes: None,
        }
    }

    #[tokio::test]
    async fn test_execute_success() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("SuccessActivity", Box::new(SuccessActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-1".to_string(),
            activity_type: "SuccessActivity".to_string(),
            args: Some(b"test input".to_vec()),
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            // Run executor but limit how long it runs
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result");
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"test input");

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_failure() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_activity("FailActivity", Box::new(FailActivity));

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-2".to_string(),
            activity_type: "FailActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result");
        assert!(result.is_err());

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_not_registered() {
        let registry = Arc::new(WorkflowRegistry::new());
        // Don't register any activity

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-3".to_string(),
            activity_type: "UnknownActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: None,
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result");
        assert!(result.is_err());
        if let Err(ActivityError::ExecutionFailed(msg)) = result {
            assert!(msg.to_string().contains("not registered"));
        }

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    // Test activity that fails twice then succeeds
    #[derive(Clone)]
    struct RetryableActivity {
        attempts: Arc<AtomicI32>,
    }
    impl Activity for RetryableActivity {
        fn execute(
            &self,
            ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempt = ctx.get_info().attempt;
            let attempts = self.attempts.clone();

            Box::pin(async move {
                let prev_attempts = attempts.fetch_add(1, Ordering::SeqCst);

                if prev_attempts < 2 {
                    Err(ActivityError::retryable(format!(
                        "Temporary failure on attempt {}",
                        attempt
                    )))
                } else {
                    Ok(b"success after retries".to_vec())
                }
            })
        }
    }

    fn retry_policy_with_non_retryable(non_retryable: Vec<String>) -> RetryPolicy {
        RetryPolicy {
            initial_interval: Duration::from_millis(10),
            backoff_coefficient: 2.0,
            maximum_interval: Duration::from_secs(1),
            maximum_attempts: 5,
            non_retryable_error_types: non_retryable,
            expiration_interval: Duration::from_secs(0),
        }
    }

    #[test]
    fn test_should_retry_custom_error_reason_not_in_list_is_retried() {
        let policy = Some(retry_policy_with_non_retryable(vec![
            "OtherReason".to_string()
        ]));
        let err = ActivityError::custom_with_details("BizFailure", Vec::new());
        assert!(
            should_retry(&err, &policy, 0),
            "custom error whose reason is not listed should be retried"
        );
    }

    #[test]
    fn test_should_retry_custom_error_reason_in_list_is_not_retried() {
        let policy = Some(retry_policy_with_non_retryable(vec![
            "BizFailure".to_string()
        ]));
        let err = ActivityError::custom_with_details("BizFailure", Vec::new());
        assert!(
            !should_retry(&err, &policy, 0),
            "custom error whose reason is listed as non-retryable must not be retried"
        );
    }

    #[test]
    fn test_should_retry_generic_error_matches_internal_generic_reason() {
        // Non-custom variants collapse to `cadenceInternal:Generic`, so listing
        // that reason makes an execution failure non-retryable (Go parity).
        let policy = Some(retry_policy_with_non_retryable(vec![
            crabdance_core::ERR_REASON_GENERIC.to_string(),
        ]));
        let err = ActivityError::execution_failed("boom");
        assert!(
            !should_retry(&err, &policy, 0),
            "generic failure should not be retried when its internal reason is listed"
        );

        // Without the reason listed, the same error is retryable.
        let policy = Some(retry_policy_with_non_retryable(vec![]));
        assert!(should_retry(&err, &policy, 0));
    }

    // Test activity that always fails with a custom error, counting attempts.
    #[derive(Clone)]
    struct CustomFailActivity {
        attempts: Arc<AtomicI32>,
        reason: String,
    }
    impl Activity for CustomFailActivity {
        fn execute(
            &self,
            _ctx: &ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
            let attempts = self.attempts.clone();
            let reason = self.reason.clone();
            Box::pin(async move {
                attempts.fetch_add(1, Ordering::SeqCst);
                Err(ActivityError::custom_with_details(reason, Vec::new()))
            })
        }
    }

    #[tokio::test]
    async fn test_non_retryable_custom_error_runs_once() {
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "CustomFailActivity",
            Box::new(CustomFailActivity {
                attempts: attempts.clone(),
                reason: "BizFailure".to_string(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-nonretry".to_string(),
            activity_type: "CustomFailActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: Some(retry_policy_with_non_retryable(vec![
                    "BizFailure".to_string()
                ])),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        let result = result_rx.await.expect("Failed to receive result");
        assert!(
            result.is_err(),
            "non-retryable error should surface as failure"
        );
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "activity with non-retryable reason must run exactly once"
        );

        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }

    #[tokio::test]
    async fn test_execute_with_retry() {
        let registry = Arc::new(WorkflowRegistry::new());
        let attempts = Arc::new(AtomicI32::new(0));
        registry.register_activity(
            "RetryableActivity",
            Box::new(RetryableActivity {
                attempts: attempts.clone(),
            }),
        );

        let queue = LocalActivityQueue::new();
        let executor = LocalActivityExecutor::new(registry, queue.clone(), None);

        let (result_tx, result_rx) = oneshot::channel();
        let task = LocalActivityTask {
            activity_id: "test-4".to_string(),
            activity_type: "RetryableActivity".to_string(),
            args: None,
            options: LocalActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(10),
                retry_policy: Some(crabdance_core::RetryPolicy {
                    initial_interval: Duration::from_millis(10),
                    backoff_coefficient: 2.0,
                    maximum_interval: Duration::from_secs(1),
                    maximum_attempts: 5,
                    non_retryable_error_types: vec![],
                    expiration_interval: Duration::from_secs(0),
                }),
            },
            workflow_info: create_test_workflow_info(),
            header: None,
            attempt: 0,
            scheduled_time: SystemTime::now(),
            result_sender: result_tx,
        };

        queue.send(task).expect("Failed to send task");

        // Run executor in background for limited time
        let executor_handle = tokio::spawn(async move {
            tokio::select! {
                _ = executor.run() => {},
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
            }
        });

        // Wait for result
        let result = result_rx.await.expect("Failed to receive result");
        assert!(result.is_ok(), "Expected success after retries");
        assert_eq!(result.unwrap(), b"success after retries");

        // Verify it actually retried
        let total_attempts = attempts.load(Ordering::SeqCst);
        assert_eq!(total_attempts, 3, "Should have made 3 attempts total");

        // Close queue to stop executor
        drop(queue);
        let _ = tokio::time::timeout(Duration::from_secs(1), executor_handle).await;
    }
}
