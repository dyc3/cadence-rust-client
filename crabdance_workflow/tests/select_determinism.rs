//! Determinism tests for `workflow_select!` (ADR 0005, issue #65), driven
//! through the in-memory [`WorkflowDriver`].
//!
//! The macro forces `biased;`, so when several branches are ready in the same
//! dispatcher pump pass the winner is the first *listed* ready branch — a pure
//! function of workflow state, independent of the order events arrived in.
//! These tests pin that: scrambled delivery orders produce the same winner and
//! the same decision stream, and a `default` arm both schedules a fresh
//! operation and takes the default deterministically.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};

use crabdance_workflow::driver::{
    CommandRecord, CommandResolver, DelayedCallback, Resolution, WorkflowDriver,
};
use crabdance_workflow::{workflow_select, WorkflowCommand, WorkflowContext};

fn test_workflow_info() -> WorkflowInfo {
    WorkflowInfo {
        workflow_execution: WorkflowExecution {
            workflow_id: "wf-select".to_string(),
            run_id: "run-1".to_string(),
        },
        workflow_type: WorkflowType {
            name: "SelectWorkflow".to_string(),
        },
        task_list: "test-tl".to_string(),
        start_time: Utc::now(),
        execution_start_to_close_timeout: Duration::from_secs(3600),
        task_start_to_close_timeout: Duration::from_secs(10),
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

/// A resolver that echoes activity types and blocks everything else.
fn echo_resolver() -> Arc<dyn CommandResolver> {
    Arc::new(|command: &WorkflowCommand| match command {
        WorkflowCommand::ScheduleActivity(c) => {
            Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
        }
        _ => Resolution::Blocked,
    })
}

/// A resolver that blocks the named activity forever and echoes the rest.
fn parked_resolver(parked_type: &'static str) -> Arc<dyn CommandResolver> {
    Arc::new(move |command: &WorkflowCommand| match command {
        WorkflowCommand::ScheduleActivity(c) if c.activity_type == parked_type => {
            Resolution::Blocked
        }
        WorkflowCommand::ScheduleActivity(c) => {
            Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
        }
        _ => Resolution::Blocked,
    })
}

/// Selects over two signal channels and records the winning branch as an
/// activity type, so the decision stream carries the choice.
async fn signal_race_workflow(
    ctx: WorkflowContext,
) -> Result<Vec<u8>, crabdance_workflow::DefaultWorkflowError> {
    let mut first = ctx.get_signal_channel("first");
    let mut second = ctx.get_signal_channel("second");

    let winner = workflow_select! {
        _ = first.recv() => "won_first",
        _ = second.recv() => "won_second",
    };

    ctx.execute_activity(winner, None, Default::default())
        .await?;
    Ok(winner.as_bytes().to_vec())
}

/// Run [`signal_race_workflow`] delivering both signals in one pump, in the
/// given order, and return the winner plus the recorded decisions.
fn run_signal_race(delivery_order: [&'static str; 2]) -> (Vec<u8>, Vec<CommandRecord>) {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, echo_resolver());
    let ctx = driver.context();

    // One callback delivers BOTH signals before the workflow is re-pumped, so
    // both select branches are ready in the same pass — the situation where an
    // unbiased select would pick a random winner.
    let callbacks: Vec<DelayedCallback> = vec![(
        start_nanos + 1_000_000_000,
        Box::new(move |cb_ctx| {
            for name in delivery_order {
                cb_ctx.add_signal(name, Vec::new());
            }
        }),
    )];

    let outcome = driver.run_with_callbacks(signal_race_workflow(ctx), callbacks);
    let winner = outcome
        .into_completed()
        .expect("should complete")
        .expect("race workflow succeeds");
    (winner, driver.recorded_commands())
}

/// AC: the selection winner is deterministic under reordered event arrival —
/// with both branches ready in one pass, the first *listed* branch wins no
/// matter which event arrived first, and the decision streams are identical.
#[test]
fn test_same_winner_and_decisions_under_reordered_arrival() {
    let (winner_a, commands_a) = run_signal_race(["first", "second"]);
    let (winner_b, commands_b) = run_signal_race(["second", "first"]);

    assert_eq!(
        winner_a, b"won_first",
        "with both branches ready, the first listed branch must win"
    );
    assert_eq!(
        winner_a, winner_b,
        "the winner must not depend on event arrival order"
    );
    assert_eq!(
        commands_a, commands_b,
        "the decision stream must not depend on event arrival order"
    );
}

/// Re-running the identical workload yields a byte-identical decision stream —
/// the replay property at driver granularity (an unbiased select would flake
/// here at 50% per run).
#[test]
fn test_repeated_runs_emit_identical_decisions() {
    let (_, first) = run_signal_race(["second", "first"]);
    for _ in 0..16 {
        let (_, again) = run_signal_race(["second", "first"]);
        assert_eq!(first, again, "decision stream must be reproducible");
    }
}

/// AC: `workflow_select!` composes with signal channels, timers and activity
/// futures in one select. The signal is queued before the pump while the other
/// branches stay pending, so the signal branch wins deterministically.
#[test]
fn test_composes_with_signals_timers_and_activities() {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, parked_resolver("slow"));
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let root = async move {
        let mut go = wf_ctx.get_signal_channel("go");
        let activity = wf_ctx.execute_activity("slow", None, Default::default());
        let timer = wf_ctx.sleep(Duration::from_secs(3600));

        let winner = workflow_select! {
            _ = go.recv() => "signal",
            r = activity => {
                let _ = r?;
                "activity"
            }
            _ = timer => "timer",
        };
        Ok(winner.as_bytes().to_vec())
    };

    let callbacks: Vec<DelayedCallback> = vec![(
        start_nanos + 1_000_000_000,
        Box::new(|cb_ctx| cb_ctx.add_signal("go", Vec::new())),
    )];

    let outcome = driver.run_with_callbacks(root, callbacks);
    let winner = outcome
        .into_completed()
        .expect("should complete")
        .expect("composed select succeeds");
    assert_eq!(winner, b"signal");

    // Losing branches scheduled their operations (first poll) but were not
    // cancelled by losing (ADR 0004: drop never talks to the server).
    let commands = driver.recorded_commands();
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, CommandRecord::ScheduleActivity { .. })),
        "the losing activity branch still schedules: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, CommandRecord::StartTimer { .. })),
        "the losing timer branch still starts: {commands:?}"
    );
    assert!(
        !commands.iter().any(|c| matches!(
            c,
            CommandRecord::RequestCancelActivity { .. } | CommandRecord::CancelTimer { .. }
        )),
        "losers are not cancelled by losing: {commands:?}"
    );
}

/// AC: the default arm. A select over a fresh activity future takes the
/// default branch (nothing is ready at first poll) *and* still submits the
/// activity's schedule decision — the documented Go-parity quirk — and does so
/// identically on every run.
#[test]
fn test_default_arm_schedules_fresh_activity_and_is_deterministic() {
    let run = || {
        let driver = WorkflowDriver::new(test_workflow_info(), parked_resolver("slow"));
        let ctx = driver.context();

        let took_default = Arc::new(AtomicBool::new(false));
        let observed = took_default.clone();
        let wf_ctx = ctx.clone();
        let root = async move {
            let activity = wf_ctx.execute_activity("slow", None, Default::default());
            workflow_select! {
                r = activity => {
                    let _ = r?;
                }
                default => observed.store(true, Ordering::SeqCst),
            }
            Ok(Vec::new())
        };

        let outcome = driver.run(root);
        outcome
            .into_completed()
            .expect("should complete")
            .expect("default-armed select completes");
        (
            took_default.load(Ordering::SeqCst),
            driver.recorded_commands(),
        )
    };

    let (took_default, commands) = run();
    assert!(
        took_default,
        "with nothing ready at first poll, the default arm must be taken"
    );
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, CommandRecord::ScheduleActivity { .. })),
        "the fresh activity future's first poll must still schedule it: {commands:?}"
    );

    for _ in 0..16 {
        let (again_default, again_commands) = run();
        assert!(again_default, "default choice must be deterministic");
        assert_eq!(
            commands, again_commands,
            "decision stream must be reproducible"
        );
    }
}

/// The default arm loses to a branch that is ready at first poll (a queued
/// signal), Go's non-blocking receive.
#[test]
fn test_default_arm_loses_to_ready_signal() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    // Queue the signal before the workflow runs, so the branch is ready at the
    // select's first poll.
    ctx.add_signal("go", b"payload".to_vec());

    let wf_ctx = ctx.clone();
    let root = async move {
        let mut go = wf_ctx.get_signal_channel("go");
        let winner = workflow_select! {
            sig = go.recv() => sig.map(|_| "signal").unwrap_or("closed"),
            default => "default",
        };
        Ok(winner.as_bytes().to_vec())
    };

    let outcome = driver.run(root);
    let winner = outcome
        .into_completed()
        .expect("should complete")
        .expect("select completes");
    assert_eq!(winner, b"signal", "a ready branch beats the default arm");
}

/// AC (#182): a `workflow_select!` branch over a *closed* channel resolves
/// immediately with `None` (Go's `TestSelectOnClosedChannel`). Here the closed
/// recv is ready at first poll, so it beats the default arm.
#[test]
fn test_select_branch_over_closed_channel_recv_returns_none() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let outcome = driver.run(async move {
        let (tx, rx) = wf_ctx.new_channel::<i32>(1);
        tx.close();
        let winner = workflow_select! {
            v = rx.recv() => match v {
                Some(_) => "value",
                None => "closed",
            },
            default => "default",
        };
        Ok(winner.as_bytes().to_vec())
    });

    let winner = outcome
        .into_completed()
        .expect("should complete")
        .expect("select completes");
    assert_eq!(
        winner, b"closed",
        "a closed channel's recv is immediately ready with None, beating the default"
    );
}

/// AC (#182): an `await_condition(|| false)` branch that loses a
/// `workflow_select!` is dropped while parked. Its `ConditionFuture::Drop`
/// prunes the registry entry, so the quiescence re-arm stops waking a dead
/// waiter — the workflow continues (a second, satisfiable condition) and the
/// pump settles rather than spinning until the driver's iteration guard trips.
#[test]
fn test_losing_await_condition_branch_is_pruned_and_settles() {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, echo_resolver());
    let ctx = driver.context();

    let flag = Arc::new(AtomicBool::new(false));

    let wf_ctx = ctx.clone();
    let wf_flag = flag.clone();
    let root = async move {
        let mut go = wf_ctx.get_signal_channel("go");
        // The signal branch (listed first) wins; the never-true condition loses
        // and its future is dropped.
        let first = workflow_select! {
            _ = go.recv() => "signal",
            _ = wf_ctx.await_condition(|| false) => "condition",
        };

        // Keep running after the loser was dropped: a second condition, flipped
        // by a later callback, forces more quiescence re-arms. A stale, un-pruned
        // loser entry would keep waking a dead waiter across these re-arms.
        let pred_flag = wf_flag.clone();
        wf_ctx
            .await_condition(move || pred_flag.load(Ordering::SeqCst))
            .await?;

        Ok(first.as_bytes().to_vec())
    };

    let cb_flag = flag.clone();
    let callbacks: Vec<DelayedCallback> = vec![
        (
            start_nanos + 1_000_000_000,
            Box::new(|cb_ctx| cb_ctx.add_signal("go", Vec::new())),
        ),
        (
            start_nanos + 2_000_000_000,
            Box::new(move |_ctx| cb_flag.store(true, Ordering::SeqCst)),
        ),
    ];

    let outcome = driver.run_with_callbacks(root, callbacks);
    let winner = outcome
        .into_completed()
        .expect("should complete without spinning")
        .expect("select and follow-on condition resolve");
    assert_eq!(
        winner, b"signal",
        "the signal branch wins; the never-true condition loses and is pruned"
    );
}
