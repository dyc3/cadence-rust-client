//! # Durable long-running timers: a reminder that races a timeout against a signal
//!
//! This example teaches the single most important primitive for "wait a long
//! time, but let something interrupt the wait" workflows: the **durable,
//! server-side timer**.
//!
//! The scenario is a *trial-expiry reminder*. When a user starts a free trial we
//! kick off a workflow that waits until the trial is about to expire and then
//! emails them a reminder — UNLESS they upgrade first, in which case a
//! `user_confirmed` signal cancels the reminder. We model this as a race:
//!
//! ```text
//!            ┌─ ctx.sleep(deadline) ──────────────► timer fires ─► send_reminder
//!   race ────┤
//!            └─ get_signal_channel("user_confirmed").recv() ─► signal ─► skip it
//! ```
//!
//! ## Why `ctx.sleep`, and never `tokio::time::sleep`
//!
//! `ctx.sleep(d)` does **not** block a thread for `d`. It records a *StartTimer*
//! decision in the workflow's history and suspends the workflow. The Cadence
//! server owns the clock: when `d` elapses it schedules a new decision task and
//! the worker resumes the workflow exactly where it left off. This is what makes
//! the timer **durable** — the wait survives worker restarts, deploys, and
//! crashes, and can span days or months without holding any local resources.
//!
//! `tokio::time::sleep` (or `std::thread::sleep`, or reading the wall clock)
//! does the opposite: it ties the wait to *this* process and produces a
//! different result every replay. Using it inside a workflow is a determinism
//! bug that corrupts replay. **Rule: inside a workflow, always `ctx.sleep`;
//! never `tokio::time::sleep`.**
//!
//! ## Unbounded / periodic timers need `continue_as_new`
//!
//! Every timer, signal, and activity appends events to the workflow's history.
//! A workflow that waits once and finishes (like the runnable demo below) has a
//! tiny, bounded history. But a workflow that loops *forever* — "email a
//! reminder every day until the account closes" — grows its history without
//! bound, and eventually the server rejects it. The fix is
//! [`WorkflowContext::continue_as_new`]: finish the current run and atomically
//! start a fresh run of the same workflow type with new input and an **empty
//! history**, carrying forward whatever state you need as the new input.
//!
//! ```ignore
//! // pseudocode — a reminder that repeats forever, resetting history each cycle:
//! loop {
//!     ctx.sleep(Duration::from_days(1)).await;   // durable daily wait
//!     send_reminder(...).await?;
//!     iterations += 1;
//!     if iterations >= REMINDERS_PER_RUN {
//!         // hand off to a brand-new run so history stays bounded:
//!         let next = serde_json::to_vec(&carried_state).unwrap();
//!         ctx.continue_as_new("trial_expiry_reminder", Some(next), opts).await; // never returns
//!     }
//! }
//! ```
//!
//! The [`periodic_reminder_forever`] function further down shows the exact
//! `continue_as_new` call with a real [`ContinueAsNewOptions`]; it is *not*
//! registered or run, it exists only to compile-check the snippet.
//!
//! ## Running against a real server
//!
//! Start Cadence first (`docker compose up -d`, then wait ~2-3 min), then:
//!
//! ```bash
//! cargo run -p crabdance_examples --bin long_running_timers
//! ```
//!
//! `main` exercises BOTH branches of the race in-process and asserts the
//! outcome, so a green run is proof the timer and signal wiring both work.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::prelude::*;
use crabdance::proto::workflow_service::{RegisterDomainRequest, WorkflowService};
// `ContinueAsNewOptions` lives in the workflow crate; it is not part of the
// prelude because most workflows never continue-as-new.
use crabdance::workflow::ContinueAsNewOptions;

const CADENCE_ENDPOINT: &str = "http://localhost:7833";
const SIGNAL_USER_CONFIRMED: &str = "user_confirmed";

// ============================================================================
// Data models
// ============================================================================

/// Input to the workflow: who is on trial and where to reach them.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrialInput {
    user_id: String,
    user_email: String,
}

/// What the workflow decided. Serialized as the workflow result so the caller
/// can assert on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum ReminderOutcome {
    /// The user confirmed (upgraded) before the deadline — no reminder sent.
    Confirmed,
    /// The deadline arrived first — the reminder activity ran.
    Reminded,
}

/// Input to the reminder activity.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReminderEmail {
    user_email: String,
}

// ============================================================================
// Shared observation resource (so `main` can verify what the worker did)
// ============================================================================

/// A test double for "the outside world". In a real system `send_reminder`
/// would call an email provider; here it appends the recipient to this shared
/// log so `main` can assert exactly which reminders were (and were not) sent.
///
/// It is handed to the worker via [`CadenceWorker::with_resources`] and injected
/// into the activity as a typed guard argument through [`FromResources`].
#[derive(Clone, Default)]
struct SentReminders(Arc<Mutex<Vec<String>>>);

impl SentReminders {
    fn record(&self, email: &str) {
        // Short critical section, no `.await` held across the lock — safe to use
        // a std Mutex from async code.
        self.0.lock().unwrap().push(email.to_string());
    }

    fn contains(&self, email: &str) -> bool {
        self.0.lock().unwrap().iter().any(|e| e == email)
    }
}

/// Resource injection: pull `SentReminders` out of the worker's resource bag.
#[async_trait]
impl FromResources for SentReminders {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<SentReminders>()
            .cloned()
            .ok_or_else(|| ResourceError::new("SentReminders resource not configured on worker"))
    }
}

// ============================================================================
// Activity
// ============================================================================

/// "Sends" the trial-expiry reminder. The `sent` argument is injected from the
/// worker's resources (see [`FromResources`]); the caller in the workflow only
/// passes the [`ReminderEmail`] input.
#[activity(name = "send_reminder")]
async fn send_reminder(
    _ctx: &ActivityContext,
    sent: SentReminders,
    input: ReminderEmail,
) -> Result<(), ActivityError> {
    println!("[activity] send_reminder -> {}", input.user_email);
    sent.record(&input.user_email);
    Ok(())
}

// ============================================================================
// Workflow: race a durable timer against a signal
// ============================================================================

/// Wait up to a deadline for the user to confirm; if they don't, send a
/// reminder. The wait is a durable server-side timer, so it survives worker
/// restarts and could just as easily be two weeks as three seconds.
#[workflow(name = "trial_expiry_reminder")]
async fn trial_expiry_reminder(
    ctx: WorkflowContext,
    input: TrialInput,
) -> Result<ReminderOutcome, WorkflowError> {
    ctx.log_info(&format!(
        "trial started for {}; waiting for confirmation or deadline",
        input.user_id
    ));

    // The signal channel must be created BEFORE we start waiting so that a
    // signal delivered while the timer is pending is not missed.
    let mut confirmed = ctx.get_signal_channel(SIGNAL_USER_CONFIRMED);

    // The durable timer. `ctx.sleep` returns a future backed by a server-side
    // timer — awaiting it suspends the workflow until Cadence fires the timer.
    //
    // In production this would be `Duration::from_days(14)`; shortened here so
    // the example finishes quickly.
    //
    // NEVER write `tokio::time::sleep(...)` here: it is not durable and is
    // non-deterministic, which breaks workflow replay. Always use `ctx.sleep`.
    let deadline = ctx.sleep(Duration::from_secs(3));

    // Race the two: the first ready branch wins. `workflow_select!` (from the
    // prelude) is `tokio::select!` with fixed top-to-bottom branch priority, so
    // when both branches are ready in the same scheduler pass the winner is
    // the same on the original run and on replay. NEVER use bare
    // `tokio::select!` in workflow code: it polls from a random branch, which
    // silently breaks replay determinism.
    let outcome = workflow_select! {
        // Branch A: the user confirmed before the deadline.
        _signal = async { confirmed.recv().await } => {
            ctx.log_info("user_confirmed signal arrived before deadline — skipping reminder");
            ReminderOutcome::Confirmed
        }

        // Branch B: the deadline fired first — send the reminder.
        _ = deadline => {
            ctx.log_info("deadline reached with no confirmation — sending reminder");

            let options = ActivityOptions {
                schedule_to_close_timeout: Duration::from_secs(30),
                schedule_to_start_timeout: Duration::from_secs(30),
                start_to_close_timeout: Duration::from_secs(30),
                heartbeat_timeout: Duration::from_secs(0),
                ..Default::default()
            };

            let email = ReminderEmail {
                user_email: input.user_email.clone(),
            };
            let _: () = call_activity!(ctx, send_reminder, email, options).await?;
            ReminderOutcome::Reminded
        }
    };

    ctx.log_info(&format!("workflow complete: {outcome:?}"));
    Ok(outcome)
}

/// NOT registered and NOT run — this exists purely to show, and compile-check,
/// the `continue_as_new` pattern for an **unbounded, periodic** reminder.
///
/// A workflow like this would otherwise accumulate history forever (one timer +
/// one activity per cycle). After a fixed number of cycles it hands off to a
/// fresh run of the same workflow type, resetting history to empty while
/// carrying its state forward as the next run's input.
#[allow(dead_code)]
async fn periodic_reminder_forever(
    ctx: WorkflowContext,
    input: TrialInput,
) -> Result<(), WorkflowError> {
    // Keep history bounded: after this many reminders, start a fresh run.
    const REMINDERS_PER_RUN: u32 = 30;

    let options = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(30),
        ..Default::default()
    };

    let mut iterations = 0u32;
    loop {
        // Durable wait — in production perhaps `Duration::from_days(1)`.
        ctx.sleep(Duration::from_secs(3)).await;

        let email = ReminderEmail {
            user_email: input.user_email.clone(),
        };
        let _: () = call_activity!(ctx, send_reminder, email, options.clone()).await?;

        iterations += 1;
        if iterations >= REMINDERS_PER_RUN {
            let carried =
                serde_json::to_vec(&input).map_err(WorkflowError::execution_failed_error)?;
            let cont_opts = ContinueAsNewOptions {
                // Reuse the current task list / timeouts in a real workflow; an
                // empty task_list here means "inherit from the original start".
                task_list: String::new(),
                execution_start_to_close_timeout: Duration::from_secs(3600),
                task_start_to_close_timeout: Duration::from_secs(10),
                ..Default::default()
            };
            // Never returns: the current run closes as ContinueAsNew and a new
            // run of "trial_expiry_reminder" starts with a fresh history.
            ctx.continue_as_new("trial_expiry_reminder", Some(carried), cont_opts)
                .await;
        }
    }
}

// ============================================================================
// main: wire a worker + client and exercise BOTH branches of the race
// ============================================================================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let domain = format!("long-running-timers-{}", uuid::Uuid::new_v4());
    let task_list = format!("long-running-timers-tl-{}", uuid::Uuid::new_v4());

    // --- Connect and register a throwaway domain -----------------------------
    let grpc = GrpcWorkflowServiceClient::connect(CADENCE_ENDPOINT, &domain, None).await?;
    register_domain(&grpc, &domain).await?;
    println!("registered domain {domain}");

    // One gRPC connection, shared by the worker (as a `WorkflowService`) and the
    // client (as a `WorkflowClient`).
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(grpc.clone());
    let client = WorkflowClient::new(
        Arc::new(grpc.clone()),
        domain.clone(),
        ClientOptions::default(),
    );

    // --- Build the registry and start the worker -----------------------------
    let registry = Arc::new(WorkflowRegistry::new());
    trial_expiry_reminder_cadence::register(registry.as_ref());
    send_reminder_cadence::register(registry.as_ref());

    // The shared observation log, injected into the activity and read back here.
    let sent = SentReminders::default();

    let worker = CadenceWorker::new(
        &domain,
        &task_list,
        WorkerOptions {
            identity: "long-running-timers-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    )
    .with_resources(sent.clone());
    worker.start()?;
    println!("worker started on task list {task_list}\n");

    // --- Scenario 1: signal arrives before the timer → reminder skipped ------
    println!("=== Scenario 1: user confirms before the deadline ===");
    let user1 = TrialInput {
        user_id: "user-1".to_string(),
        user_email: "confirms-early@example.com".to_string(),
    };
    let exec1 = start(&client, &task_list, &user1).await?;

    // Confirm well before the 3s timer fires.
    tokio::time::sleep(Duration::from_millis(500)).await;
    client
        .signal_workflow(
            &exec1.workflow_id,
            Some(&exec1.run_id),
            SIGNAL_USER_CONFIRMED,
            Some(b"{}"),
        )
        .await?;
    println!("sent user_confirmed signal");

    let outcome1 = await_outcome(&client, &exec1).await?;
    println!("scenario 1 outcome: {outcome1:?}");
    assert_eq!(
        outcome1,
        ReminderOutcome::Confirmed,
        "signal raced ahead of the timer, so the outcome must be Confirmed"
    );
    assert!(
        !sent.contains(&user1.user_email),
        "no reminder should be sent when the user confirms first"
    );
    println!("scenario 1 OK: no reminder sent\n");

    // --- Scenario 2: no signal → the timer fires → reminder sent -------------
    println!("=== Scenario 2: no confirmation, the deadline fires ===");
    let user2 = TrialInput {
        user_id: "user-2".to_string(),
        user_email: "lets-trial-expire@example.com".to_string(),
    };
    let exec2 = start(&client, &task_list, &user2).await?;
    // Send no signal; just wait for the durable timer to fire and the reminder
    // activity to run.
    let outcome2 = await_outcome(&client, &exec2).await?;
    println!("scenario 2 outcome: {outcome2:?}");
    assert_eq!(
        outcome2,
        ReminderOutcome::Reminded,
        "with no signal the timer must win and the reminder must be sent"
    );
    assert!(
        sent.contains(&user2.user_email),
        "the reminder should be sent when the deadline passes unconfirmed"
    );
    println!("scenario 2 OK: reminder sent\n");

    worker.stop();
    println!("all scenarios passed");
    Ok(())
}

// ============================================================================
// Small client helpers
// ============================================================================

/// Start one `trial_expiry_reminder` execution and return its handle.
async fn start(
    client: &WorkflowClient,
    task_list: &str,
    input: &TrialInput,
) -> Result<crabdance::core::WorkflowExecution, Box<dyn std::error::Error>> {
    let options = StartWorkflowOptions {
        id: format!("trial-{}", uuid::Uuid::new_v4()),
        task_list: task_list.to_string(),
        execution_start_to_close_timeout: Some(Duration::from_secs(120)),
        task_start_to_close_timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let args = serde_json::to_vec(input)?;
    let exec = client
        .start_workflow(options, trial_expiry_reminder_cadence::NAME, Some(&args))
        .await?;
    println!(
        "started workflow {} (run {})",
        exec.workflow_id, exec.run_id
    );
    Ok(exec)
}

/// Block until the workflow closes, then decode its [`ReminderOutcome`].
async fn await_outcome(
    client: &WorkflowClient,
    exec: &crabdance::core::WorkflowExecution,
) -> Result<ReminderOutcome, Box<dyn std::error::Error>> {
    let run = client.get_workflow(&exec.workflow_id, Some(&exec.run_id));
    let result = run.get().await?.ok_or("workflow returned no result")?;
    let outcome = serde_json::from_slice(&result)?;
    Ok(outcome)
}

/// Register a fresh domain and wait briefly for it to propagate through the
/// server's cache.
async fn register_domain(
    grpc: &GrpcWorkflowServiceClient,
    domain: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let request = RegisterDomainRequest {
        name: domain.to_string(),
        description: Some("long-running-timers example".to_string()),
        owner_email: "example@example.com".to_string(),
        workflow_execution_retention_period_in_days: 1,
        emit_metric: None,
        data: HashMap::new(),
        security_token: None,
        is_global_domain: None,
        active_cluster_name: String::new(),
        clusters: vec![],
        history_archival_status: None,
        history_archival_uri: None,
        visibility_archival_status: None,
        visibility_archival_uri: None,
    };
    // Ignore "already exists" so re-runs are harmless.
    let _ = grpc.register_domain(request).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    Ok(())
}
