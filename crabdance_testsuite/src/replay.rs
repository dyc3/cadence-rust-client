//! Replay harness: re-run a workflow against a recorded history and assert it
//! reproduces the same sequence of commands (decisions).
//!
//! This is the workflow-code determinism gate. It builds on the in-memory
//! [`WorkflowDriver`], where a `ReplayResolver`
//! resolves activity/child-workflow commands from recorded results, deterministic
//! markers (side effects, versions) are seeded into the context's replay caches, and
//! timers auto-fire on the mock clock. Running the workflow in replay mode must emit
//! the exact recorded sequence of *schedulable* commands — any divergence is
//! non-determinism.
//!
//! In replay mode the workflow's deterministic side-channels that this harness seeds —
//! side effects and versions — are served from the seeded caches and do **not** re-emit
//! marker commands, so the asserted command sequence contains only the schedulable
//! commands: activities, timers, child workflows, and external signal/cancel requests.
//! (Mutable side effects and local activities are not yet encoded in the history model;
//! a workflow using them will block during replay rather than diverge silently.)
//!
//! The same `CommandSink` seam powers the production replay path (the worker's
//! `ReplayCommandSink`, which resolves from real Cadence history) and the unit-test
//! suite (which resolves by running or mocking activities). This harness is the
//! lightweight, in-process form used to gate determinism in CI.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};
use crabdance_workflow::commands::WorkflowCommand;
use crabdance_workflow::context::WorkflowContext;
use crabdance_workflow::future::{DefaultWorkflowError, WorkflowError};
use crabdance_workflow::{
    CommandRecord, CommandResolver, DriverOutcome, Resolution, WorkflowDriver,
};
use serde::{Deserialize, Serialize};

/// A recorded workflow history sufficient to replay a workflow and assert its
/// determinism. Serializable so golden fixtures can be checked into the repo.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedHistory {
    /// Deterministic workflow start time (unix-epoch nanoseconds) the original run saw.
    #[serde(default)]
    pub start_time_nanos: i64,
    /// Results the workflow observed during the original run, seeded so the replay can
    /// make the same progress.
    pub events: Vec<RecordedEvent>,
    /// The exact sequence of schedulable commands the workflow must emit on replay.
    pub expected_commands: Vec<CommandRecord>,
    /// The recorded terminal outcome. When set, replay also asserts the workflow's
    /// final completion/failure matches — so a changed terminal *decision* (different
    /// returned bytes, or success vs failure) is caught even if the schedulable command
    /// sequence is unchanged. Optional for backward compatibility.
    #[serde(default)]
    pub expected_outcome: Option<RecordedOutcome>,
}

/// A workflow's recorded terminal outcome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum RecordedOutcome {
    /// Completed successfully with these result bytes.
    Completed(Vec<u8>),
    /// Failed (returned an error).
    Failed,
}

/// A single recorded outcome the workflow observed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RecordedEvent {
    /// An activity (by deterministic id) completed with this result.
    ActivityCompleted {
        activity_id: String,
        result: Vec<u8>,
    },
    /// An activity failed with this reason.
    ActivityFailed { activity_id: String, reason: String },
    /// A child workflow (by id) completed with this result.
    ChildWorkflowCompleted {
        workflow_id: String,
        result: Vec<u8>,
    },
    /// A child workflow failed with this reason.
    ChildWorkflowFailed { workflow_id: String, reason: String },
    /// A recorded side-effect result (replayed from cache).
    SideEffect {
        side_effect_id: u64,
        result: Vec<u8>,
    },
    /// A recorded version marker (replayed from cache).
    Version { change_id: String, version: i32 },
}

/// An error from replaying a workflow against a recorded history.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// The workflow emitted a different command than history recorded — non-determinism.
    #[error(
        "non-deterministic workflow at command {index}: expected {expected:?}, got {actual:?}"
    )]
    NonDeterministic {
        index: usize,
        expected: Option<CommandRecord>,
        actual: Option<CommandRecord>,
    },
    /// The workflow blocked during replay: a recorded result was missing or the
    /// workflow diverged onto a path with no recorded outcome.
    #[error("workflow blocked during replay (missing recorded result or divergent path)")]
    BlockedDuringReplay,
    /// The replayed workflow's terminal outcome differs from the recorded one (a changed
    /// completion/failure decision), even though the command sequence matched.
    #[error("terminal-outcome mismatch on replay: expected {expected:?}")]
    OutcomeMismatch { expected: RecordedOutcome },
}

impl ReplayError {
    /// Convert to a workflow [`WorkflowError::NonDeterministic`] for surfacing through
    /// the normal workflow-error channel (used by the worker's replay path / CI gate).
    pub fn into_workflow_error(self) -> DefaultWorkflowError {
        WorkflowError::NonDeterministic(self.to_string())
    }
}

/// Resolves activity and child-workflow commands from recorded results.
struct ReplayResolver {
    activity_results: HashMap<String, Result<Vec<u8>, String>>,
    child_results: HashMap<String, Result<Vec<u8>, String>>,
}

impl CommandResolver for ReplayResolver {
    fn resolve(&self, command: &WorkflowCommand) -> Resolution {
        match command {
            WorkflowCommand::ScheduleActivity(c) => match self.activity_results.get(&c.activity_id)
            {
                Some(Ok(bytes)) => Resolution::Done(Ok(bytes.clone())),
                Some(Err(reason)) => Resolution::Done(Err(WorkflowError::message(reason.clone()))),
                None => Resolution::Blocked,
            },
            WorkflowCommand::StartChildWorkflow(c) => {
                match self.child_results.get(&c.workflow_id) {
                    Some(Ok(bytes)) => Resolution::Done(Ok(bytes.clone())),
                    Some(Err(reason)) => {
                        Resolution::Done(Err(WorkflowError::message(reason.clone())))
                    }
                    None => Resolution::Blocked,
                }
            }
            // External signal / cancel are fire-and-forget acknowledgements.
            WorkflowCommand::SignalExternalWorkflow(_)
            | WorkflowCommand::RequestCancelExternalWorkflow(_)
            | WorkflowCommand::ContinueAsNewWorkflow(_) => Resolution::Done(Ok(Vec::new())),
            _ => Resolution::Blocked,
        }
    }
}

fn workflow_info(name: &str, start_time_nanos: i64) -> WorkflowInfo {
    let start_time = chrono::DateTime::from_timestamp(
        start_time_nanos.div_euclid(1_000_000_000),
        start_time_nanos.rem_euclid(1_000_000_000) as u32,
    )
    .unwrap_or_default();

    WorkflowInfo {
        workflow_execution: WorkflowExecution {
            workflow_id: format!("replay-{name}"),
            run_id: "replay-run".to_string(),
        },
        workflow_type: WorkflowType {
            name: name.to_string(),
        },
        task_list: "replay".to_string(),
        start_time,
        execution_start_to_close_timeout: std::time::Duration::from_secs(3600),
        task_start_to_close_timeout: std::time::Duration::from_secs(10),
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
    }
}

/// Replay `build`'s workflow against `history` and assert it reproduces the recorded
/// command sequence deterministically.
///
/// `build` receives a fresh, replay-configured [`WorkflowContext`] and returns the
/// workflow's root future (typically `your_workflow(ctx, args)`).
#[expect(
    clippy::result_large_err,
    reason = "ReplayError carries the diverging commands for diagnostics; this is a \
              cold test-harness path where the ergonomic by-value API is preferable to \
              boxing every command record"
)]
pub fn replay_workflow<F, Fut>(
    history: &RecordedHistory,
    workflow_name: &str,
    build: F,
) -> Result<(), ReplayError>
where
    F: FnOnce(WorkflowContext) -> Fut,
    Fut: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
{
    // Build the resolver and the seedable caches from recorded events.
    let mut activity_results = HashMap::new();
    let mut child_results = HashMap::new();
    let mut side_effect_results: HashMap<u64, Vec<u8>> = HashMap::new();
    let mut change_versions: HashMap<String, i32> = HashMap::new();

    for event in &history.events {
        match event {
            RecordedEvent::ActivityCompleted {
                activity_id,
                result,
            } => {
                activity_results.insert(activity_id.clone(), Ok(result.clone()));
            }
            RecordedEvent::ActivityFailed {
                activity_id,
                reason,
            } => {
                activity_results.insert(activity_id.clone(), Err(reason.clone()));
            }
            RecordedEvent::ChildWorkflowCompleted {
                workflow_id,
                result,
            } => {
                child_results.insert(workflow_id.clone(), Ok(result.clone()));
            }
            RecordedEvent::ChildWorkflowFailed {
                workflow_id,
                reason,
            } => {
                child_results.insert(workflow_id.clone(), Err(reason.clone()));
            }
            RecordedEvent::SideEffect {
                side_effect_id,
                result,
            } => {
                side_effect_results.insert(*side_effect_id, result.clone());
            }
            RecordedEvent::Version { change_id, version } => {
                change_versions.insert(change_id.clone(), *version);
            }
        }
    }

    let resolver = Arc::new(ReplayResolver {
        activity_results,
        child_results,
    });

    let driver = WorkflowDriver::new(
        workflow_info(workflow_name, history.start_time_nanos),
        resolver,
    );
    let ctx = driver.context();

    // Configure the context for replay: seed deterministic caches and flip replay mode.
    ctx.set_replay_mode(true);
    ctx.set_current_time_nanos(history.start_time_nanos);
    ctx.set_side_effect_results(side_effect_results);
    ctx.set_change_versions(change_versions);

    let outcome = driver.run(build(ctx));

    // Assert the emitted schedulable-command sequence matches history. A divergence is
    // non-determinism even if the workflow then blocked, so check this first. When the
    // workflow blocked, only compare the prefix it actually emitted: a clean prefix
    // that simply ran out of recorded results is BlockedDuringReplay, not divergence.
    let actual = driver.recorded_commands();
    let expected = &history.expected_commands;
    let blocked = matches!(outcome, DriverOutcome::Blocked);
    let compare_len = if blocked {
        actual.len()
    } else {
        actual.len().max(expected.len())
    };
    for index in 0..compare_len {
        let a = actual.get(index);
        let e = expected.get(index);
        if a != e {
            return Err(ReplayError::NonDeterministic {
                index,
                expected: e.cloned(),
                actual: a.cloned(),
            });
        }
    }

    if blocked {
        return Err(ReplayError::BlockedDuringReplay);
    }

    // Assert the terminal outcome too, so a changed completion/failure decision is
    // caught even when the schedulable command sequence is unchanged.
    if let Some(expected) = &history.expected_outcome {
        let matches = match (expected, &outcome) {
            (RecordedOutcome::Completed(bytes), DriverOutcome::Completed(Ok(actual))) => {
                actual == bytes
            }
            (RecordedOutcome::Failed, DriverOutcome::Completed(Err(_))) => true,
            _ => false,
        };
        if !matches {
            return Err(ReplayError::OutcomeMismatch {
                expected: expected.clone(),
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crabdance_workflow::context::DEFAULT_VERSION;

    use super::*;

    /// The golden workflow: version-gate, timer, then an activity. In replay the
    /// version and any side effects come from the seeded caches; the timer and
    /// activity are the schedulable commands asserted against history.
    async fn order_workflow(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
        let _version = ctx.get_version("charge-v1", DEFAULT_VERSION, 1);
        ctx.sleep(Duration::from_secs(60)).await;
        let charged = ctx
            .execute_activity("charge", None, Default::default())
            .await?;
        Ok(charged)
    }

    fn golden_history() -> RecordedHistory {
        RecordedHistory {
            start_time_nanos: 0,
            events: vec![
                RecordedEvent::Version {
                    change_id: "charge-v1".to_string(),
                    version: 1,
                },
                RecordedEvent::ActivityCompleted {
                    activity_id: "1".to_string(),
                    result: b"charged".to_vec(),
                },
            ],
            expected_commands: vec![
                CommandRecord::StartTimer {
                    timer_id: "0".to_string(),
                    duration_millis: 60_000,
                },
                CommandRecord::ScheduleActivity {
                    activity_id: "1".to_string(),
                    activity_type: "charge".to_string(),
                },
            ],
            // The golden workflow returns the activity result verbatim.
            expected_outcome: Some(RecordedOutcome::Completed(b"charged".to_vec())),
        }
    }

    #[test]
    fn replays_deterministically() {
        let history = golden_history();
        replay_workflow(&history, "order_workflow", order_workflow)
            .expect("workflow should replay deterministically");
    }

    #[test]
    fn golden_fixture_json_round_trips_and_replays() {
        let json = include_str!("../fixtures/replay/order_workflow.json");
        let history: RecordedHistory =
            serde_json::from_str(json).expect("golden fixture should deserialize");
        replay_workflow(&history, "order_workflow", order_workflow)
            .expect("golden fixture should replay deterministically");
    }

    #[test]
    fn detects_nondeterminism() {
        // History expects a timer then an activity, but this workflow skips the timer
        // and schedules a *different* activity — a non-deterministic change.
        async fn diverged(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.execute_activity("refund", None, Default::default())
                .await
        }

        let history = golden_history();
        let err = replay_workflow(&history, "order_workflow", diverged)
            .expect_err("divergent workflow must be detected as non-deterministic");
        match err {
            ReplayError::NonDeterministic {
                index, expected, ..
            } => {
                assert_eq!(index, 0);
                assert!(matches!(expected, Some(CommandRecord::StartTimer { .. })));
            }
            other => panic!("expected NonDeterministic, got {other:?}"),
        }
    }

    #[test]
    fn upsert_search_attributes_is_not_re_emitted_on_replay() {
        // On replay the upsert decision is already in history, so the workflow must not
        // re-emit it — the only schedulable command is the activity. The attribute is
        // still visible to the workflow from the updated local set.
        async fn upsert_then_activity(
            ctx: WorkflowContext,
        ) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.upsert_search_attributes(vec![("CustomKeyword".to_string(), b"\"x\"".to_vec())]);
            assert!(ctx.get_search_attributes().contains_key("CustomKeyword"));
            ctx.execute_activity("charge", None, Default::default())
                .await
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![RecordedEvent::ActivityCompleted {
                activity_id: "0".to_string(),
                result: b"ok".to_vec(),
            }],
            expected_commands: vec![CommandRecord::ScheduleActivity {
                activity_id: "0".to_string(),
                activity_type: "charge".to_string(),
            }],
            expected_outcome: None,
        };

        replay_workflow(&history, "upsert_workflow", upsert_then_activity)
            .expect("upsert must not be re-emitted on replay");
    }

    #[test]
    fn detects_changed_terminal_outcome() {
        // Same schedulable command sequence as the golden, but a different terminal
        // decision (different returned bytes). The command-sequence check passes; the
        // terminal-outcome assertion must catch it.
        async fn wrong_output(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            let _version = ctx.get_version("charge-v1", DEFAULT_VERSION, 1);
            ctx.sleep(Duration::from_secs(60)).await;
            let _charged = ctx
                .execute_activity("charge", None, Default::default())
                .await?;
            Ok(b"different".to_vec())
        }

        let history = golden_history();
        let err = replay_workflow(&history, "order_workflow", wrong_output)
            .expect_err("changed terminal output must be detected");
        assert!(matches!(err, ReplayError::OutcomeMismatch { .. }));
    }

    #[test]
    fn version_gated_workflow_replays_recorded_version() {
        // A workflow that branches on get_version. On replay the recorded version (1)
        // is returned from the seeded cache, so the "new path" activity is scheduled
        // deterministically — proving versioning replay correctness end-to-end.
        async fn versioned(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            let version = ctx.get_version("add-step", DEFAULT_VERSION, 2);
            if version >= 1 {
                ctx.execute_activity("new_path", None, Default::default())
                    .await
            } else {
                ctx.execute_activity("old_path", None, Default::default())
                    .await
            }
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![
                RecordedEvent::Version {
                    change_id: "add-step".to_string(),
                    version: 1,
                },
                RecordedEvent::ActivityCompleted {
                    activity_id: "0".to_string(),
                    result: b"done".to_vec(),
                },
            ],
            expected_commands: vec![CommandRecord::ScheduleActivity {
                activity_id: "0".to_string(),
                activity_type: "new_path".to_string(),
            }],
            expected_outcome: Some(RecordedOutcome::Completed(b"done".to_vec())),
        };

        replay_workflow(&history, "versioned", versioned)
            .expect("version-gated workflow must replay the recorded version deterministically");
    }

    #[test]
    fn continue_as_new_replays_without_blocking() {
        // A continue-as-new workflow parks its root task forever after emitting the
        // terminal command. Replay must treat that as a terminal outcome, not as
        // BlockedDuringReplay.
        async fn cron_like(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.execute_activity("work", None, Default::default())
                .await?;
            ctx.continue_as_new("cron_like", None, Default::default())
                .await
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![RecordedEvent::ActivityCompleted {
                activity_id: "0".to_string(),
                result: b"ok".to_vec(),
            }],
            expected_commands: vec![
                CommandRecord::ScheduleActivity {
                    activity_id: "0".to_string(),
                    activity_type: "work".to_string(),
                },
                CommandRecord::ContinueAsNewWorkflow {
                    workflow_type: "cron_like".to_string(),
                },
            ],
            expected_outcome: None,
        };

        replay_workflow(&history, "cron_like", cron_like)
            .expect("continue-as-new must replay without blocking");
    }

    #[test]
    fn blocks_when_recorded_result_missing() {
        // History records no result for the activity, so replay cannot make progress.
        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![],
            expected_commands: vec![CommandRecord::ScheduleActivity {
                activity_id: "0".to_string(),
                activity_type: "charge".to_string(),
            }],
            expected_outcome: None,
        };

        async fn just_activity(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.execute_activity("charge", None, Default::default())
                .await
        }

        let err = replay_workflow(&history, "order_workflow", just_activity)
            .expect_err("missing recorded result should block replay");
        assert!(matches!(err, ReplayError::BlockedDuringReplay));
    }

    #[test]
    fn replays_child_workflow_from_recorded_completion() {
        // A workflow whose only schedulable command is a child workflow. On replay the
        // recorded `ChildWorkflowCompleted` resolves the `StartChildWorkflow` command, so
        // the parent makes progress and reproduces the recorded command sequence.
        async fn parent(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("process_order", None, options)
                .await
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![RecordedEvent::ChildWorkflowCompleted {
                workflow_id: "child-1".to_string(),
                result: b"child-done".to_vec(),
            }],
            expected_commands: vec![CommandRecord::StartChildWorkflow {
                workflow_id: "child-1".to_string(),
                workflow_type: "process_order".to_string(),
            }],
            expected_outcome: Some(RecordedOutcome::Completed(b"child-done".to_vec())),
        };

        replay_workflow(&history, "parent", parent)
            .expect("child-workflow completion must replay deterministically");
    }

    #[test]
    fn replays_workflow_branching_on_recorded_activity_failure() {
        // The first activity is recorded as *failed*; the workflow catches that error and
        // compensates with a second activity. This exercises the resolver's
        // `Some(Err(reason))` arm — the failure must resolve (not block) and drive the
        // recorded compensation branch.
        async fn with_compensation(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            match ctx
                .execute_activity("charge", None, Default::default())
                .await
            {
                Ok(charged) => Ok(charged),
                Err(_) => {
                    ctx.execute_activity("refund", None, Default::default())
                        .await
                }
            }
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![
                RecordedEvent::ActivityFailed {
                    activity_id: "0".to_string(),
                    reason: "card declined".to_string(),
                },
                RecordedEvent::ActivityCompleted {
                    activity_id: "1".to_string(),
                    result: b"refunded".to_vec(),
                },
            ],
            expected_commands: vec![
                CommandRecord::ScheduleActivity {
                    activity_id: "0".to_string(),
                    activity_type: "charge".to_string(),
                },
                CommandRecord::ScheduleActivity {
                    activity_id: "1".to_string(),
                    activity_type: "refund".to_string(),
                },
            ],
            expected_outcome: Some(RecordedOutcome::Completed(b"refunded".to_vec())),
        };

        replay_workflow(&history, "with_compensation", with_compensation)
            .expect("recorded activity failure must replay through the compensation branch");
    }

    #[test]
    fn detects_recorded_failure_now_succeeding() {
        // History recorded the workflow as `Failed`; the current code returns `Ok`. The
        // schedulable command sequence is unchanged (empty), so only the terminal-outcome
        // assertion can catch the flipped decision.
        async fn now_succeeds(_ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            Ok(b"ok".to_vec())
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![],
            expected_commands: vec![],
            expected_outcome: Some(RecordedOutcome::Failed),
        };

        let err = replay_workflow(&history, "now_succeeds", now_succeeds)
            .expect_err("a recorded failure that now succeeds must be flagged");
        assert!(matches!(
            err,
            ReplayError::OutcomeMismatch {
                expected: RecordedOutcome::Failed
            }
        ));
    }

    #[test]
    fn detects_recorded_completion_now_failing() {
        // The inverse: history recorded a successful completion, the current code now
        // returns an error. The terminal-outcome assertion must catch it.
        async fn now_fails(_ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            Err(WorkflowError::message("boom"))
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![],
            expected_commands: vec![],
            expected_outcome: Some(RecordedOutcome::Completed(b"ok".to_vec())),
        };

        let err = replay_workflow(&history, "now_fails", now_fails)
            .expect_err("a recorded completion that now fails must be flagged");
        assert!(matches!(
            err,
            ReplayError::OutcomeMismatch {
                expected: RecordedOutcome::Completed(_)
            }
        ));
    }

    #[test]
    fn detects_short_command_prefix_against_completed_recording() {
        // The workflow completes cleanly after a single activity, but history recorded a
        // *second* activity. The emitted prefix matches, but the workflow ran out of
        // commands before the recording did — a divergence flagged at the trailing index
        // with `actual: None` (not `BlockedDuringReplay`, since the workflow completed).
        async fn only_one(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.execute_activity("charge", None, Default::default())
                .await
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![RecordedEvent::ActivityCompleted {
                activity_id: "0".to_string(),
                result: b"charged".to_vec(),
            }],
            expected_commands: vec![
                CommandRecord::ScheduleActivity {
                    activity_id: "0".to_string(),
                    activity_type: "charge".to_string(),
                },
                CommandRecord::ScheduleActivity {
                    activity_id: "1".to_string(),
                    activity_type: "notify".to_string(),
                },
            ],
            expected_outcome: None,
        };

        let err = replay_workflow(&history, "only_one", only_one)
            .expect_err("a short command prefix against a longer recording must diverge");
        match err {
            ReplayError::NonDeterministic {
                index,
                expected,
                actual,
            } => {
                assert_eq!(index, 1, "divergence is at the trailing (missing) command");
                assert!(matches!(
                    expected,
                    Some(CommandRecord::ScheduleActivity { .. })
                ));
                assert!(actual.is_none(), "the workflow emitted no command there");
            }
            other => panic!("expected NonDeterministic, got {other:?}"),
        }
    }

    #[test]
    fn replays_fire_and_forget_signal_and_cancel_external() {
        // Signalling and cancelling an external workflow are fire-and-forget: the resolver
        // acknowledges them immediately. Both commands must be emitted in order and the
        // workflow completes without blocking.
        async fn notifier(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            ctx.signal_external_workflow("other-wf", None, "wake_up", None)
                .await?;
            ctx.request_cancel_external_workflow("stale-wf", None)
                .await?;
            Ok(b"notified".to_vec())
        }

        let history = RecordedHistory {
            start_time_nanos: 0,
            events: vec![],
            expected_commands: vec![
                CommandRecord::SignalExternalWorkflow {
                    workflow_id: "other-wf".to_string(),
                    signal_name: "wake_up".to_string(),
                },
                CommandRecord::RequestCancelExternalWorkflow {
                    workflow_id: "stale-wf".to_string(),
                },
            ],
            expected_outcome: Some(RecordedOutcome::Completed(b"notified".to_vec())),
        };

        replay_workflow(&history, "notifier", notifier)
            .expect("fire-and-forget signal/cancel-external must replay without blocking");
    }

    #[test]
    fn replays_recorded_non_zero_start_time() {
        // A workflow that reads its (deterministic) start time. Replay must serve the
        // recorded `start_time_nanos`, not wall-clock time, so the returned timestamp is
        // exactly what history recorded.
        const START: i64 = 1_600_000_000_000_000_000; // 2020-09-13T12:26:40Z
        async fn reads_time(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
            let nanos = ctx
                .now()
                .timestamp_nanos_opt()
                .expect("timestamp within representable range");
            Ok(nanos.to_le_bytes().to_vec())
        }

        let history = RecordedHistory {
            start_time_nanos: START,
            events: vec![],
            expected_commands: vec![],
            expected_outcome: Some(RecordedOutcome::Completed(START.to_le_bytes().to_vec())),
        };

        replay_workflow(&history, "reads_time", reads_time)
            .expect("recorded non-zero start time must be served deterministically on replay");
    }

    #[test]
    fn replay_error_converts_to_non_deterministic_workflow_error() {
        // `into_workflow_error` is the bridge from a replay divergence to the normal
        // workflow-error channel used by the worker's replay/CI gate.
        let err = ReplayError::NonDeterministic {
            index: 3,
            expected: Some(CommandRecord::StartTimer {
                timer_id: "0".to_string(),
                duration_millis: 1000,
            }),
            actual: None,
        };
        let message = err.to_string();
        match err.into_workflow_error() {
            WorkflowError::NonDeterministic(m) => assert_eq!(m, message),
            other => panic!("expected NonDeterministic workflow error, got {other:?}"),
        }
    }
}
