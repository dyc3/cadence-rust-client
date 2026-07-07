//! Behavior tests for `ctx.await_condition` / `ctx.await_condition_with_timeout`
//! (ADR 0005, issue #65), driven through the in-memory [`WorkflowDriver`].
//!
//! These pin the acceptance criteria: a parked condition resolves when its
//! predicate flips (via the dispatcher's quiescence re-arm), resolves
//! `Err(cancelled)` when the owning scope is cancelled, and the timeout variant
//! cancels its internal timer when the condition wins — leaving a
//! `StartTimer` + `CancelTimer` pair (and no stray fire) in the command stream.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use crabdance_core::{WorkflowExecution, WorkflowInfo, WorkflowType};

use crabdance_workflow::driver::{
    CommandRecord, CommandResolver, DelayedCallback, DriverOutcome, Resolution, WorkflowDriver,
};
use crabdance_workflow::{WorkflowCommand, WorkflowError};

fn test_workflow_info() -> WorkflowInfo {
    WorkflowInfo {
        workflow_execution: WorkflowExecution {
            workflow_id: "wf-cond".to_string(),
            run_id: "run-1".to_string(),
        },
        workflow_type: WorkflowType {
            name: "ConditionWorkflow".to_string(),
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

/// A predicate that is already true resolves on the first poll, without parking.
#[test]
fn test_condition_already_true_resolves_immediately() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let outcome = driver.run(async move {
        ctx.await_condition(|| true).await?;
        Ok(Vec::new())
    });

    outcome
        .into_completed()
        .expect("should complete")
        .expect("condition already true resolves Ok");
}

/// A parked condition resolves once workflow state flips its predicate — here
/// via a signal consumed by a spawned task; the condition waiter itself is only
/// re-polled by the dispatcher's quiescence re-arm.
#[test]
fn test_condition_resolves_when_signal_flips_state() {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, echo_resolver());
    let ctx = driver.context();

    let approved = Arc::new(AtomicBool::new(false));

    let flag = approved.clone();
    let wf_ctx = ctx.clone();
    let root = async move {
        // A separate task consumes the signal and mutates plain workflow state;
        // nothing wakes the condition below except the quiescence re-arm.
        let mut signal = wf_ctx.get_signal_channel("approve");
        let observed = flag.clone();
        wf_ctx.spawn(async move {
            signal.recv().await;
            observed.store(true, Ordering::SeqCst);
        });

        let pred_flag = flag.clone();
        wf_ctx
            .await_condition(move || pred_flag.load(Ordering::SeqCst))
            .await?;
        Ok(b"approved".to_vec())
    };

    let callbacks: Vec<DelayedCallback> = vec![(
        start_nanos + 1_000_000_000,
        Box::new(|ctx| ctx.add_signal("approve", Vec::new())),
    )];

    let outcome = driver.run_with_callbacks(root, callbacks);
    let result = outcome
        .into_completed()
        .expect("should complete")
        .expect("condition resolves Ok once the signal flips the flag");
    assert_eq!(result, b"approved".to_vec());
}

/// The quiescence re-arm converges across dependent predicates: a condition
/// resolved in one wake-pass mutates state another parked predicate depends on,
/// and the dispatcher keeps re-arming until a pass resolves nothing. The
/// dependent waiter is registered *first* (lower task id) so a single pass
/// cannot satisfy both.
#[test]
fn test_condition_cascade_converges_in_one_pump() {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, echo_resolver());
    let ctx = driver.context();

    let stage = Arc::new(AtomicU32::new(0));

    let wf_ctx = ctx.clone();
    let wf_stage = stage.clone();
    let root = async move {
        // Task A (spawned first): waits for stage 2, reached only via task B.
        let a_stage = wf_stage.clone();
        let a_ctx = wf_ctx.clone();
        let a = wf_ctx.spawn(async move {
            let pred_stage = a_stage.clone();
            a_ctx
                .await_condition(move || pred_stage.load(Ordering::SeqCst) >= 2)
                .await
        });

        // Task B (spawned second): waits for stage 1 (set by the delayed
        // callback), then advances to stage 2 — state task A's predicate needs.
        let b_stage = wf_stage.clone();
        let b_ctx = wf_ctx.clone();
        let b = wf_ctx.spawn(async move {
            let pred_stage = b_stage.clone();
            b_ctx
                .await_condition(move || pred_stage.load(Ordering::SeqCst) >= 1)
                .await
                .expect("stage-1 condition");
            b_stage.store(2, Ordering::SeqCst);
        });

        b.join().await.expect("task B");
        a.join().await.expect("task A").expect("stage-2 condition");
        Ok(Vec::new())
    };

    let cb_stage = stage.clone();
    let callbacks: Vec<DelayedCallback> = vec![(
        start_nanos + 1_000_000_000,
        Box::new(move |_ctx| cb_stage.store(1, Ordering::SeqCst)),
    )];

    let outcome = driver.run_with_callbacks(root, callbacks);
    outcome
        .into_completed()
        .expect("cascade should converge and complete")
        .expect("both conditions resolve");
}

/// A predicate that never becomes true parks the workflow: the pump must settle
/// (converge) rather than spin re-arming forever, and the driver reports the
/// run as blocked on external input.
#[test]
fn test_condition_never_true_blocks_without_spinning() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let outcome = driver.run(async move {
        ctx.await_condition(|| false).await?;
        Ok(Vec::new())
    });

    assert!(
        matches!(outcome, DriverOutcome::Blocked),
        "an unsatisfiable condition must settle as blocked, got {outcome:?}"
    );
}

/// AC: an `await_condition` parked on a scope resolves `Err(cancelled)` when
/// that scope is cancelled. The condition parks first (the root sleeps past a
/// timer before cancelling), so this exercises the parked-waiter wake path, not
/// the born-cancelled fail-fast.
#[test]
fn test_parked_condition_resolves_cancelled_on_scope_cancel() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let root = async move {
        let scope = wf_ctx.new_scope();
        let cond_scope = scope.clone();
        let waiter = wf_ctx.spawn(async move {
            // Rooted in the child scope; the predicate can never become true.
            cond_scope.await_condition(|| false).await
        });

        // Let the waiter park (the driver auto-fires this timer once the pump
        // settles — i.e. after the condition has parked and converged).
        wf_ctx.sleep(Duration::from_secs(1)).await;

        scope.cancel();

        let result = waiter.join().await.expect("waiter task");
        match result {
            Err(WorkflowError::Cancelled { .. }) => Ok(b"cancelled".to_vec()),
            other => Err(WorkflowError::message(format!(
                "expected Err(Cancelled), got {other:?}"
            ))),
        }
    };

    let outcome = driver.run(root);
    let result = outcome
        .into_completed()
        .expect("should complete")
        .expect("parked condition must resolve Err(cancelled) on scope cancel");
    assert_eq!(result, b"cancelled".to_vec());
}

/// A condition whose predicate is already true resolves `Ok` even on a
/// cancelled scope (Go checks `condition()` before the done channel).
#[test]
fn test_condition_true_wins_over_cancelled_scope() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let outcome = driver.run(async move {
        let scope = wf_ctx.new_scope();
        scope.cancel();
        scope.await_condition(|| true).await?;
        Ok(Vec::new())
    });

    outcome
        .into_completed()
        .expect("should complete")
        .expect("condition-true wins over cancellation");
}

/// `await_condition_with_timeout` resolves `Ok(false)` when the timer fires
/// first, and the timer's start decision is in the command stream.
#[test]
fn test_condition_with_timeout_times_out() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let outcome = driver.run(async move {
        let met = wf_ctx
            .await_condition_with_timeout(Duration::from_secs(30), || false)
            .await?;
        assert!(!met, "an unmet condition must time out as Ok(false)");
        Ok(Vec::new())
    });

    outcome
        .into_completed()
        .expect("should complete")
        .expect("timeout path resolves Ok(false)");

    let commands = driver.recorded_commands();
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, CommandRecord::StartTimer { .. })),
        "the timeout must be backed by a real timer: {commands:?}"
    );
    assert!(
        !commands
            .iter()
            .any(|c| matches!(c, CommandRecord::CancelTimer { .. })),
        "a fired timer must not also be cancelled: {commands:?}"
    );
}

/// AC: when the condition wins, the internal timer is cancelled — the command
/// stream shows the `StartTimer`/`CancelTimer` pair for the same timer id, so
/// histories do not accumulate stray timer-fired events.
#[test]
fn test_condition_with_timeout_condition_win_cancels_timer() {
    let info = test_workflow_info();
    let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
    let driver = WorkflowDriver::new(info, echo_resolver());
    let ctx = driver.context();

    let approved = Arc::new(AtomicBool::new(false));

    let wf_ctx = ctx.clone();
    let flag = approved.clone();
    let root = async move {
        let pred_flag = flag.clone();
        let met = wf_ctx
            .await_condition_with_timeout(Duration::from_secs(3600), move || {
                pred_flag.load(Ordering::SeqCst)
            })
            .await?;
        assert!(met, "the condition must win, not the timer");
        Ok(Vec::new())
    };

    // Flip the state at t+1s, far before the one-hour timeout. The predicate is
    // re-evaluated by the quiescence re-arm after the callback's pump.
    let cb_flag = approved.clone();
    let callbacks: Vec<DelayedCallback> = vec![(
        start_nanos + 1_000_000_000,
        Box::new(move |_ctx| cb_flag.store(true, Ordering::SeqCst)),
    )];

    let outcome = driver.run_with_callbacks(root, callbacks);
    outcome
        .into_completed()
        .expect("should complete")
        .expect("condition win resolves Ok(true)");

    let commands = driver.recorded_commands();
    let started: Vec<&String> = commands
        .iter()
        .filter_map(|c| match c {
            CommandRecord::StartTimer { timer_id, .. } => Some(timer_id),
            _ => None,
        })
        .collect();
    let cancelled: Vec<&String> = commands
        .iter()
        .filter_map(|c| match c {
            CommandRecord::CancelTimer { timer_id } => Some(timer_id),
            _ => None,
        })
        .collect();
    assert_eq!(started.len(), 1, "exactly one internal timer: {commands:?}");
    assert_eq!(
        cancelled, started,
        "the internal timer must be cancelled when the condition wins: {commands:?}"
    );
}

/// A condition that is already true at the first poll never schedules the
/// internal timer at all — zero timer decisions.
#[test]
fn test_condition_with_timeout_already_true_schedules_no_timer() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let outcome = driver.run(async move {
        let met = wf_ctx
            .await_condition_with_timeout(Duration::from_secs(3600), || true)
            .await?;
        assert!(met);
        Ok(Vec::new())
    });

    outcome
        .into_completed()
        .expect("should complete")
        .expect("already-true condition resolves Ok(true)");

    let commands = driver.recorded_commands();
    assert!(
        commands.is_empty(),
        "an already-true condition must emit no timer decisions: {commands:?}"
    );
}

/// Scope cancellation surfaces as `Err(cancelled)` from the timeout variant,
/// and the internal timer (a scoped operation) is cancelled by the cascade.
#[test]
fn test_condition_with_timeout_cancelled_scope() {
    let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
    let ctx = driver.context();

    let wf_ctx = ctx.clone();
    let root = async move {
        let scope = wf_ctx.new_scope();
        let cond_scope = scope.clone();
        let waiter = wf_ctx.spawn(async move {
            cond_scope
                .await_condition_with_timeout(Duration::from_secs(3600), || false)
                .await
        });

        wf_ctx.sleep(Duration::from_secs(1)).await;
        scope.cancel();

        let result = waiter.join().await.expect("waiter task");
        match result {
            Err(WorkflowError::Cancelled { .. }) => Ok(Vec::new()),
            other => Err(WorkflowError::message(format!(
                "expected Err(Cancelled), got {other:?}"
            ))),
        }
    };

    let outcome = driver.run(root);
    outcome
        .into_completed()
        .expect("should complete")
        .expect("cancelled scope surfaces Err(cancelled) from the timeout variant");

    // The cascade cancels the in-flight internal timer (one hour, never fired).
    let commands = driver.recorded_commands();
    assert!(
        commands
            .iter()
            .any(|c| matches!(c, CommandRecord::CancelTimer { .. })),
        "scope cancel must cancel the in-flight internal timer: {commands:?}"
    );
}

/// AC (#182): condition/timeout tie. When the predicate becomes true at the very
/// instant the timeout would fire, the predicate wins deterministically and
/// reproducibly — Go checks `condition()` before the timeout channel, and
/// `await_condition_with_timeout` polls the condition before the timer. The
/// driver fires the flag-setting callback ahead of the timer at the shared
/// deadline (callbacks win ties), so the condition resolves `Ok(true)` and the
/// timer is cancelled rather than fired.
#[test]
fn test_condition_with_timeout_tie_resolves_to_condition() {
    let run = || {
        let info = test_workflow_info();
        let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
        let driver = WorkflowDriver::new(info, echo_resolver());
        let ctx = driver.context();

        let approved = Arc::new(AtomicBool::new(false));

        let wf_ctx = ctx.clone();
        let flag = approved.clone();
        let root = async move {
            let pred_flag = flag.clone();
            let met = wf_ctx
                .await_condition_with_timeout(Duration::from_secs(30), move || {
                    pred_flag.load(Ordering::SeqCst)
                })
                .await?;
            assert!(met, "the predicate must win the tie, not the timeout");
            Ok(Vec::new())
        };

        // Flip the flag at exactly the timeout instant (t + 30s), the same
        // deadline as the internal timer.
        let cb_flag = approved.clone();
        let callbacks: Vec<DelayedCallback> = vec![(
            start_nanos + 30 * 1_000_000_000,
            Box::new(move |_ctx| cb_flag.store(true, Ordering::SeqCst)),
        )];

        let outcome = driver.run_with_callbacks(root, callbacks);
        outcome
            .into_completed()
            .expect("should complete")
            .expect("condition wins the tie -> Ok(true)");

        let commands = driver.recorded_commands();
        // Condition won: the timer was cancelled (no stray TimerFired accrues).
        assert!(
            commands
                .iter()
                .any(|c| matches!(c, CommandRecord::CancelTimer { .. })),
            "a condition win at the tie must cancel the timer: {commands:?}"
        );
        commands
    };

    let first = run();
    for _ in 0..8 {
        assert_eq!(
            first,
            run(),
            "the condition/timeout tie must resolve identically on every run"
        );
    }
}
