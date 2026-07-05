//! # The saga pattern: multi-step transactions with compensation
//!
//! A **saga** is how you get transaction-like semantics across services that have
//! no shared, two-phase-commit database. You cannot `BEGIN`/`ROLLBACK` across a
//! payment gateway, a warehouse API, and a shipping carrier — so instead of
//! *rolling back*, a saga **compensates**: for every forward step that changed the
//! world, you define an action that semantically undoes it, and if a later step
//! fails you run those undo actions for the steps that already succeeded.
//!
//! The one rule that matters: **compensate in reverse order.** If you did A, then
//! B, then C, and C fails, you undo C's already-committed predecessors as
//! `undo(B)` then `undo(A)` — a last-in-first-out unwind, exactly like unwinding a
//! stack. Doing it in forward order can release a resource another step still
//! depends on.
//!
//! Why Cadence is a natural fit: the orchestration itself is durable. The workflow
//! below is ordinary `async` Rust, but Cadence persists its progress. If the worker
//! crashes *after* charging the card but *before* running the compensations, the
//! workflow resumes from history and still runs them. Compensation logic that lives
//! only in a `catch` block of a normal service is exactly the logic that gets
//! skipped when the process dies mid-failure — a saga on Cadence closes that gap.
//!
//! ## What this example does
//!
//! A 3-step order saga, each forward step paired with a compensating action:
//!
//! | # | Forward step        | Compensation        |
//! |---|---------------------|---------------------|
//! | 1 | `reserve_inventory` | `release_inventory` |
//! | 2 | `charge_payment`    | `refund_payment`    |
//! | 3 | `arrange_shipping`  | — (deliberately fails) |
//!
//! Step 3 is rigged to fail. Steps 1 and 2 have already committed, so the workflow
//! unwinds their compensations **in reverse**: `refund_payment` first (undoing
//! step 2), then `release_inventory` (undoing step 1). The workflow then *completes
//! successfully* returning a "compensated" result — a saga that cleaned up after
//! itself is a normal, expected outcome, not a crash.
//!
//! ## The compensation-stack idiom
//!
//! Each time a forward step succeeds we **push** its compensation onto a list. On
//! failure we **iterate that list in reverse** and run each one. Keeping the list
//! in code (rather than hard-coding the undo sequence) means the set of things to
//! undo always matches exactly the set of things that actually happened — if the
//! failure had been in step 2 instead, only step 1's compensation is on the stack.
//!
//! ## Self-verification
//!
//! This binary is also a live, self-checking test. An in-process `Arc<Mutex<Vec<String>>>`
//! "audit log" is injected into every activity as a resource; each forward action
//! and each compensation appends its name. After the workflow closes, `main` asserts
//! the log is exactly:
//!
//! ```text
//! reserve_inventory, charge_payment, arrange_shipping(FAILED), refund_payment, release_inventory
//! ```
//!
//! Note the last two are the compensations, in reverse of the order their forward
//! steps ran.
//!
//! ## Running it
//!
//! Start a Cadence server (the repo ships a compose file):
//!
//! ```bash
//! docker compose up -d      # then wait ~2-3 min for services to be ready
//! ```
//!
//! Then run this example (it registers its own domain on startup):
//!
//! ```bash
//! cargo run -p crabdance_examples --bin saga
//! ```
//!
//! It connects to `http://localhost:7833`, hosts the worker in-process, runs the
//! saga once, prints a narration, and asserts the compensation order.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::prelude::*;
use crabdance::proto::workflow_service::{RegisterDomainRequest, WorkflowService};

// ============================================================================
// Data models
// ============================================================================

/// The order flowing through the saga. It is the input to the workflow and to
/// every activity, so it derives `Serialize`/`Deserialize` (Cadence ships it over
/// the wire) and `Clone` (the workflow hands a copy to each step).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct OrderInput {
    order_id: String,
    item: String,
    amount_cents: u64,
}

/// The workflow's result. A saga does not signal failure by *failing* — a clean
/// compensation is a successful outcome — so we return a structured value that
/// records which path we took.
#[derive(Debug, Serialize, Deserialize)]
struct SagaResult {
    /// `"committed"` if every step succeeded, `"compensated"` if we rolled back.
    outcome: String,
    /// Forward steps that committed, in the order they ran.
    completed_steps: Vec<String>,
    /// Compensations that ran, in the order they ran (reverse of `completed_steps`).
    compensated_steps: Vec<String>,
    /// Why the saga had to compensate, if it did.
    failure_reason: Option<String>,
}

// ============================================================================
// The compensation stack
// ============================================================================

/// One entry on the compensation stack: the undo action for a forward step that
/// has committed. We push a variant as each forward step succeeds and, on failure,
/// pop them in reverse (`.rev()`) to unwind.
///
/// Modelling compensations as data (rather than hard-coding the undo sequence)
/// keeps the unwind honest: the stack contains exactly the steps that actually
/// ran, so a failure at step 2 would undo only step 1.
enum Compensation {
    ReleaseInventory,
    RefundPayment,
}

// ============================================================================
// Injected resource: the shared audit log
// ============================================================================

/// A process-wide audit trail shared between the worker's activities and `main`.
/// In a real app this stands in for whatever side effect proves a step ran (a row
/// written, a charge recorded); here it lets `main` assert the exact forward/undo
/// order after the workflow closes.
#[derive(Clone)]
struct AuditLog(Arc<Mutex<Vec<String>>>);

impl AuditLog {
    fn record(&self, entry: &str) {
        // A brief lock with no `.await` held across it — safe with a std `Mutex`.
        self.0.lock().unwrap().push(entry.to_string());
    }
}

/// The bag of resources the worker exposes to its activities. `with_resources`
/// stores one value of this type; activities pull typed pieces out of it via
/// [`FromResources`].
#[derive(Clone)]
struct SagaResources {
    audit: AuditLog,
}

/// Teach the SDK how to hand an [`AuditLog`] to any activity that asks for one as a
/// parameter. `#[activity]` calls `AuditLog::get` before decoding the activity's
/// input, injecting it as a guard argument. `FromResources` is an `#[async_trait]`.
#[async_trait]
impl FromResources for AuditLog {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<SagaResources>()
            .map(|r| r.audit.clone())
            .ok_or_else(|| ResourceError::new("SagaResources not configured on the worker"))
    }
}

// ============================================================================
// Forward activities (each mutates the world and must be undoable)
// ============================================================================

// In `#[activity]`, the first parameter is the context; the LAST parameter is the
// decoded input; anything in between is injected from resources. So `audit` here is
// injected, and `order` is the workflow-supplied input.

/// Step 1 forward: reserve stock for the order. Compensated by `release_inventory`.
#[activity(name = "reserve_inventory")]
async fn reserve_inventory(
    _ctx: &ActivityContext,
    audit: AuditLog,
    order: OrderInput,
) -> Result<String, ActivityError> {
    audit.record("reserve_inventory");
    println!("[activity] reserved inventory for '{}'", order.item);
    Ok(format!("reservation-{}", order.order_id))
}

/// Step 2 forward: charge the customer. Compensated by `refund_payment`.
#[activity(name = "charge_payment")]
async fn charge_payment(
    _ctx: &ActivityContext,
    audit: AuditLog,
    order: OrderInput,
) -> Result<String, ActivityError> {
    audit.record("charge_payment");
    println!(
        "[activity] charged {} cents for order {}",
        order.amount_cents, order.order_id
    );
    Ok(format!("charge-{}", order.order_id))
}

/// Step 3 forward: arrange shipping — rigged to FAIL, to trigger the unwind.
///
/// It records that it was attempted, then returns a non-retryable error. We use
/// `non_retryable` so the server does not retry the activity: it fails once and the
/// workflow proceeds straight to compensation (a retryable error would loop). There
/// is no compensation for this step because it never committed anything.
#[activity(name = "arrange_shipping")]
async fn arrange_shipping(
    _ctx: &ActivityContext,
    audit: AuditLog,
    order: OrderInput,
) -> Result<String, ActivityError> {
    audit.record("arrange_shipping(FAILED)");
    println!(
        "[activity] arrange_shipping failing on purpose for order {}",
        order.order_id
    );
    Err(ActivityError::non_retryable(
        "no couriers available in region",
    ))
}

// ============================================================================
// Compensating activities (semantic undo of a committed forward step)
// ============================================================================

/// Compensation for step 2: refund the charge. A compensation must itself be
/// robust — in production you would make it idempotent and retryable, since it runs
/// during failure handling.
#[activity(name = "refund_payment")]
async fn refund_payment(
    _ctx: &ActivityContext,
    audit: AuditLog,
    order: OrderInput,
) -> Result<(), ActivityError> {
    audit.record("refund_payment");
    println!("[compensate] refunded payment for order {}", order.order_id);
    Ok(())
}

/// Compensation for step 1: release the inventory reservation.
#[activity(name = "release_inventory")]
async fn release_inventory(
    _ctx: &ActivityContext,
    audit: AuditLog,
    order: OrderInput,
) -> Result<(), ActivityError> {
    audit.record("release_inventory");
    println!(
        "[compensate] released inventory for order {}",
        order.order_id
    );
    Ok(())
}

// ============================================================================
// The saga workflow
// ============================================================================

/// Orchestrate the order saga. This is deterministic durable code: it only calls
/// activities and manipulates in-memory values, never doing I/O itself.
#[workflow(name = "order_saga")]
async fn order_saga(ctx: WorkflowContext, order: OrderInput) -> Result<SagaResult, WorkflowError> {
    // Sensible per-activity timeouts. `retry_policy` defaults to `None` (no retry),
    // which is what lets the rigged step-3 failure surface immediately.
    let opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(10),
        schedule_to_start_timeout: Duration::from_secs(10),
        schedule_to_close_timeout: Duration::from_secs(30),
        ..Default::default()
    };

    // The compensation stack. We push an undo action after each forward step that
    // commits, and unwind it in reverse if a later step fails.
    let mut compensations: Vec<Compensation> = Vec::new();
    let mut completed_steps: Vec<String> = Vec::new();

    // --- Step 1: reserve inventory ------------------------------------------
    // `call_activity!` encodes `order`, schedules the activity by name, and decodes
    // the result. The `?` bails out on failure — but there is nothing to compensate
    // yet (the stack is empty), so an early failure here needs no unwind.
    let _reservation: String =
        call_activity!(ctx, reserve_inventory, order.clone(), opts.clone()).await?;
    compensations.push(Compensation::ReleaseInventory);
    completed_steps.push("reserve_inventory".to_string());

    // --- Step 2: charge payment ---------------------------------------------
    let _charge: String = call_activity!(ctx, charge_payment, order.clone(), opts.clone()).await?;
    compensations.push(Compensation::RefundPayment);
    completed_steps.push("charge_payment".to_string());

    // --- Step 3: arrange shipping (this one fails) --------------------------
    // Here we do NOT use `?`: a failure past this point means earlier steps have
    // already committed, so we must catch the error and run their compensations
    // rather than propagate it. We annotate the type because the `Ok` value is
    // otherwise unused and could not be inferred.
    let shipping: Result<String, WorkflowError> =
        call_activity!(ctx, arrange_shipping, order.clone(), opts.clone()).await;

    match shipping {
        // Happy path (not reached in this demo, but this is what a full success
        // looks like): every step committed, nothing to compensate.
        Ok(_tracking) => Ok(SagaResult {
            outcome: "committed".to_string(),
            completed_steps,
            compensated_steps: Vec::new(),
            failure_reason: None,
        }),

        // Failure path: UNWIND THE COMPENSATION STACK IN REVERSE.
        Err(err) => {
            println!("[workflow] step 3 failed: {err}. Compensating in reverse...");

            let mut compensated_steps: Vec<String> = Vec::new();
            for compensation in compensations.iter().rev() {
                match compensation {
                    // Undo step 2 first (it was the most recent to commit)...
                    Compensation::RefundPayment => {
                        let _: () =
                            call_activity!(ctx, refund_payment, order.clone(), opts.clone())
                                .await?;
                        compensated_steps.push("refund_payment".to_string());
                    }
                    // ...then undo step 1.
                    Compensation::ReleaseInventory => {
                        let _: () =
                            call_activity!(ctx, release_inventory, order.clone(), opts.clone())
                                .await?;
                        compensated_steps.push("release_inventory".to_string());
                    }
                }
            }

            // A compensated saga COMPLETES successfully — it did its job of leaving
            // the system consistent — so we return `Ok`, not `Err`.
            Ok(SagaResult {
                outcome: "compensated".to_string(),
                completed_steps,
                compensated_steps,
                failure_reason: Some(err.to_string()),
            })
        }
    }
}

// ============================================================================
// Worker + client wiring (main)
// ============================================================================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = "http://localhost:7833";
    let domain = "saga-example-domain";
    let task_list = "saga-example-tasklist";

    // Connect to Cadence. This single gRPC client is shared three ways: to register
    // the domain, as the worker's service, and (wrapped in a `WorkflowClient`) to
    // start the workflow.
    let grpc = Arc::new(GrpcWorkflowServiceClient::connect(endpoint, domain, None).await?);

    // Register the domain so the example is self-contained. Ignoring the result
    // makes this idempotent: a re-run where the domain already exists is fine.
    let _ = grpc
        .register_domain(RegisterDomainRequest {
            name: domain.to_string(),
            description: Some("Saga pattern example".to_string()),
            owner_email: "examples@crabdance".to_string(),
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
        })
        .await;
    // Give the domain a moment to propagate through the server's cache.
    tokio::time::sleep(Duration::from_secs(2)).await;

    // The shared audit log. We keep one clone here in `main` for the final
    // assertion, and hand another to the worker via its resources.
    let audit_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let resources = SagaResources {
        audit: AuditLog(audit_log.clone()),
    };

    // Register the workflow and every activity. The `#[workflow]`/`#[activity]`
    // macros each generate a `<fn>_cadence::register` helper and a `NAME` constant.
    let registry = Arc::new(WorkflowRegistry::new());
    order_saga_cadence::register(registry.as_ref());
    reserve_inventory_cadence::register(registry.as_ref());
    charge_payment_cadence::register(registry.as_ref());
    arrange_shipping_cadence::register(registry.as_ref());
    refund_payment_cadence::register(registry.as_ref());
    release_inventory_cadence::register(registry.as_ref());

    // Host the worker in-process. `with_resources` makes `SagaResources` available
    // to the activities' `FromResources` guards.
    let worker = CadenceWorker::new(
        domain,
        task_list,
        WorkerOptions {
            identity: "saga-example-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        grpc.clone(),
    )
    .with_resources(resources);
    worker.start()?;

    // Start the saga and block until it closes. `execute_workflow` starts the run;
    // `WorkflowRun::get` long-polls history for the terminal event.
    let client = WorkflowClient::new(grpc.clone(), domain.to_string(), ClientOptions::default());
    let order = OrderInput {
        order_id: "order-42".to_string(),
        item: "artisanal widget".to_string(),
        amount_cents: 4200,
    };
    let input_bytes = serde_json::to_vec(&order)?;

    let start_opts = StartWorkflowOptions {
        id: format!("saga-{}", uuid::Uuid::new_v4()),
        task_list: task_list.to_string(),
        execution_start_to_close_timeout: Some(Duration::from_secs(60)),
        task_start_to_close_timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };

    println!("\n=== Running the order saga (step 3 will fail) ===\n");
    let run = client
        .execute_workflow(start_opts, order_saga_cadence::NAME, Some(&input_bytes))
        .await?;
    let result_bytes = run.get().await?.expect("workflow returned no result");
    let result: SagaResult = serde_json::from_slice(&result_bytes)?;

    println!("\n=== Saga finished ===");
    println!("  outcome:          {}", result.outcome);
    println!("  completed steps:  {:?}", result.completed_steps);
    println!("  compensated:      {:?}", result.compensated_steps);
    println!("  failure reason:   {:?}", result.failure_reason);

    // Verify the audit trail: forward steps in order, then the two compensations in
    // REVERSE of the order their forward steps ran.
    let log = audit_log.lock().unwrap().clone();
    let expected = vec![
        "reserve_inventory".to_string(),
        "charge_payment".to_string(),
        "arrange_shipping(FAILED)".to_string(),
        "refund_payment".to_string(),
        "release_inventory".to_string(),
    ];

    println!("\n=== Audit log ===");
    for (i, entry) in log.iter().enumerate() {
        println!("  {}. {}", i + 1, entry);
    }

    assert_eq!(
        log, expected,
        "audit log did not match the expected forward + reverse-compensation order"
    );
    assert_eq!(result.outcome, "compensated");

    println!("\nOK: compensations ran in reverse order, saga completed cleanly.");

    worker.stop();
    Ok(())
}
