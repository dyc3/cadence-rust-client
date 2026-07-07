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

// NOTE: The no-op `WorkflowReplayer` / `WorkflowShadower` / `WorkflowHistory`
// stubs that used to live here were removed (issue #173). Their methods returned
// `Ok(())` without doing any work, so replaying a divergent history through them
// gave a false green pass. The real, working replay entry point for this crate is
// [`crate::replay::replay_workflow`] (re-exported from the crate root), which drives
// the workflow against a `RecordedHistory` and fails on any command-sequence or
// terminal-outcome divergence. For history-driven replay/shadowing against a live
// domain, use `crabdance_worker::replayer::{WorkflowReplayer, WorkflowShadower}`.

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
