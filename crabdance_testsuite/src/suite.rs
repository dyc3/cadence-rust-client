//! Testing framework for Cadence workflows and activities.
//!
//! This module provides utilities for testing workflows and activities
//! without requiring a running Cadence server.
//!
//! Workflow tests should use [`WorkflowTestEnv`](crate::env::WorkflowTestEnv), which
//! drives the *real* [`WorkflowContext`](crabdance_workflow::context::WorkflowContext).
//! The legacy `TestWorkflowContext` mimic that used to live here has been removed.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crabdance_activity::{ActivityInfo, WorkflowExecution as ActivityWorkflowExecution};

/// Test suite for running workflow and activity tests
pub struct TestSuite;

impl TestSuite {
    /// Create a new test suite
    pub fn new() -> Self {
        Self
    }
}

impl Default for TestSuite {
    fn default() -> Self {
        Self::new()
    }
}

/// Test activity environment for running activity tests
pub struct TestActivityEnvironment {
    /// Shared cancellation flag observed by every activity this environment
    /// executes — the standalone analogue of the server's activity cancel
    /// request (delivered through heartbeat responses in production).
    cancelled: Arc<AtomicBool>,
}

impl TestActivityEnvironment {
    /// Create a new test activity environment
    pub fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Request cancellation: activities executed by this environment observe
    /// [`TestActivityContext::is_cancelled`]` == true` from this point on.
    /// Idempotent. For cancelling from another thread while an activity runs,
    /// take a [`cancel_handle`](Self::cancel_handle) first.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    /// A cheap, cloneable handle that cancels this environment's activities —
    /// usable from another thread while an activity is executing.
    pub fn cancel_handle(&self) -> TestActivityCancelHandle {
        TestActivityCancelHandle {
            cancelled: self.cancelled.clone(),
        }
    }

    /// Execute an activity in the test environment
    pub async fn execute_activity<F, R>(&self, activity: F) -> R
    where
        F: FnOnce(&mut TestActivityContext) -> R,
    {
        let mut ctx = TestActivityContext::new(
            ActivityInfo {
                activity_id: format!("test-activity-{}", uuid::Uuid::new_v4()),
                activity_type: "test".to_string(),
                task_token: vec![],
                workflow_execution: ActivityWorkflowExecution::new("test-workflow", "test-run"),
                attempt: 1,
                scheduled_time: chrono::Utc::now(),
                started_time: chrono::Utc::now(),
                deadline: None,
                heartbeat_timeout: Duration::from_secs(0),
                heartbeat_details: None,
            },
            self.cancelled.clone(),
        );
        activity(&mut ctx)
    }
}

impl Default for TestActivityEnvironment {
    fn default() -> Self {
        Self::new()
    }
}

/// A cheap, cloneable handle that cancels a [`TestActivityEnvironment`]'s
/// activities (see [`TestActivityEnvironment::cancel_handle`]).
#[derive(Clone)]
pub struct TestActivityCancelHandle {
    cancelled: Arc<AtomicBool>,
}

impl TestActivityCancelHandle {
    /// Request cancellation; the running (and any future) activity's
    /// [`TestActivityContext::is_cancelled`] flips to `true`. Idempotent.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// Test activity context that mimics ActivityContext API
pub struct TestActivityContext {
    activity_info: ActivityInfo,
    recorded_heartbeats: Vec<Option<Vec<u8>>>,
    cancelled: Arc<AtomicBool>,
}

impl TestActivityContext {
    fn new(activity_info: ActivityInfo, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            activity_info,
            recorded_heartbeats: Vec::new(),
            cancelled,
        }
    }

    /// Get activity information
    pub fn get_info(&self) -> &ActivityInfo {
        &self.activity_info
    }

    /// Record a heartbeat with optional details
    pub fn record_heartbeat(&mut self, details: Option<&[u8]>) {
        self.recorded_heartbeats.push(details.map(|d| d.to_vec()));
    }

    /// Check if heartbeat details exist from previous attempts
    pub fn has_heartbeat_details(&self) -> bool {
        self.activity_info.heartbeat_details.is_some()
    }

    /// Get heartbeat details from previous attempts
    pub fn get_heartbeat_details(&self) -> Option<&[u8]> {
        self.activity_info.heartbeat_details.as_deref()
    }

    /// Check if the activity has been cancelled (via
    /// [`TestActivityEnvironment::cancel`] or a
    /// [`TestActivityCancelHandle`]) — the test analogue of the production
    /// [`ActivityContext::is_cancelled`](crabdance_activity::ActivityContext)
    /// flag delivered through heartbeat responses.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Get the deadline for activity completion
    pub fn get_deadline(&self) -> Option<Instant> {
        self.activity_info.deadline
    }

    /// Get the remaining time before deadline
    pub fn get_remaining_time(&self) -> Option<Duration> {
        self.activity_info.deadline.map(|d| {
            let now = Instant::now();
            if d > now {
                d - now
            } else {
                Duration::from_secs(0)
            }
        })
    }

    /// Get recorded heartbeats (for assertions)
    pub fn get_recorded_heartbeats(&self) -> &[Option<Vec<u8>>] {
        &self.recorded_heartbeats
    }
}

/// Workflow replayer for backwards compatibility testing
pub struct WorkflowReplayer;

impl WorkflowReplayer {
    /// Create a new workflow replayer
    pub fn new() -> Self {
        Self
    }

    /// Replay workflow history
    pub async fn replay_workflow_history(
        &self,
        _history: WorkflowHistory,
    ) -> Result<(), ReplayError> {
        // TODO: Implement history replay
        Ok(())
    }

    /// Replay workflow history from JSON
    pub async fn replay_workflow_history_from_json(&self, _json: &str) -> Result<(), ReplayError> {
        // TODO: Implement JSON history replay
        Ok(())
    }

    /// Replay partial workflow history
    pub async fn replay_partial_workflow_history(
        &self,
        _history: WorkflowHistory,
        _last_event_id: i64,
    ) -> Result<(), ReplayError> {
        // TODO: Implement partial history replay
        Ok(())
    }
}

impl Default for WorkflowReplayer {
    fn default() -> Self {
        Self::new()
    }
}

/// Workflow history for replay
pub struct WorkflowHistory {
    pub events: Vec<HistoryEvent>,
}

/// History event for replay
pub struct HistoryEvent {
    pub event_id: i64,
    pub event_type: String,
    pub timestamp: i64,
}

/// Replay error
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("Non-deterministic workflow detected: {0}")]
    NonDeterministic(String),
    #[error("Invalid history: {0}")]
    InvalidHistory(String),
    #[error("Replay failed: {0}")]
    ReplayFailed(String),
}

/// Workflow shadower for detecting non-deterministic changes
pub struct WorkflowShadower;

impl WorkflowShadower {
    /// Create a new workflow shadower
    pub fn new() -> Self {
        Self
    }

    /// Run the shadower
    pub async fn run(&self) -> Result<(), ShadowerError> {
        // TODO: Implement shadowing
        Ok(())
    }
}

impl Default for WorkflowShadower {
    fn default() -> Self {
        Self::new()
    }
}

/// Shadower error
#[derive(Debug, thiserror::Error)]
pub enum ShadowerError {
    #[error("Shadowing failed: {0}")]
    ShadowingFailed(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_activity_context_not_cancelled_by_default() {
        let env = TestActivityEnvironment::new();
        let observed = futures::executor::block_on(env.execute_activity(|ctx| ctx.is_cancelled()));
        assert!(!observed);
    }

    #[test]
    fn test_env_cancel_is_observed_by_activity() {
        let env = TestActivityEnvironment::new();
        env.cancel();
        let observed = futures::executor::block_on(env.execute_activity(|ctx| ctx.is_cancelled()));
        assert!(observed, "a cancelled environment's activities observe it");
    }

    #[test]
    fn test_cancel_handle_flips_is_cancelled_mid_run() {
        let env = TestActivityEnvironment::new();
        let handle = env.cancel_handle();
        let observed = futures::executor::block_on(env.execute_activity(move |ctx| {
            // A cooperative activity loop: not cancelled at first, then a
            // cancel arrives (here from the handle; in a real test, from
            // another thread) and the next check observes it.
            let before = ctx.is_cancelled();
            handle.cancel();
            (before, ctx.is_cancelled())
        }));
        assert_eq!(observed, (false, true));
    }
}
