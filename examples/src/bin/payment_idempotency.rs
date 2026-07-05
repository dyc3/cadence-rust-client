//! # Idempotent external calls (payment + receipt email)
//!
//! A reference workflow that charges a card and emails a receipt **exactly
//! once**, even though the workflow may be started twice and every activity may
//! be retried. It teaches the two independent layers of idempotency you need in
//! any real payment flow, and then *proves* both by asserting against an
//! in-process fake payment provider after the workflow completes.
//!
//! ## Layer 1 — idempotent workflow *start* (business-derived Workflow ID)
//!
//! The workflow is started with `id = format!("order-{order_id}")`: a
//! **Workflow ID** derived from application data, not a random UUID. Combined
//! with [`WorkflowIdReusePolicy::RejectDuplicate`], starting "the same order"
//! twice collapses to a single execution — the second start is rejected by the
//! server rather than creating a second run.
//!
//! - **Workflow ID** is the *caller-chosen* key (`order-<id>`). It is your
//!   idempotency boundary: pick it from business data so a retried "place
//!   order" click cannot spawn two workflows.
//! - **Run ID** is the *server-assigned* UUID for one specific attempt of that
//!   Workflow ID. A new Run ID is minted on every start/retry/reset/
//!   continue-as-new; the Workflow ID stays constant. Never use the Run ID as
//!   an idempotency key for external side effects.
//!
//! `main()` demonstrates this by starting the same order twice and showing the
//! second start returns an error instead of a fresh run.
//!
//! ## Layer 2 — idempotent external *call* (a stable `side_effect` key)
//!
//! Inside the workflow we mint one stable idempotency key per external call
//! with [`WorkflowContext::side_effect`]:
//!
//! ```ignore
//! let key: String = ctx.side_effect(|| uuid::Uuid::new_v4().to_string()).await;
//! ```
//!
//! `side_effect` runs the closure exactly once and records its result in
//! history; on every replay (and therefore on every activity retry) the key is
//! reproduced byte-for-byte. We pass that key *as part of the activity input*.
//! Because activity input is recorded once and replayed identically, the
//! downstream provider always sees the same key and can dedup on it. We use a
//! **separate** key for the charge and for the receipt email.
//!
//! > Anti-pattern: minting the idempotency key *inside* the activity
//! > (`Uuid::new_v4()` in the activity body). A retry re-runs the activity body
//! > and mints a *new* key, defeating dedup and double-charging the customer.
//! > Always generate it in the workflow via `side_effect` and pass it in.
//!
//! ## How this proves itself
//!
//! The downstream payment provider + mailer are modelled as an injected
//! [`PaymentGateway`] resource wrapping an `Arc<Mutex<Ledger>>`. The worker and
//! `main()` share the same `Arc`, so after the workflow completes `main()`
//! asserts against the ledger:
//!
//! - `charge_card` forces exactly one retry: the first attempt records the
//!   charge under the key and then returns a **retryable** error (simulating
//!   "the provider charged the card but our response was lost"). Cadence retries
//!   with the *same* input (same key), the retry finds the key already present
//!   and returns the cached receipt. We assert the card was charged **once**
//!   despite two activity invocations.
//! - `send_receipt_email` dedups on its own key; we assert exactly one email.
//! - The workflow result is `CONFIRMED`, and the duplicate start created no
//!   second run.
//!
//! ## Running it
//!
//! This needs a live Cadence server (it starts real workflow executions):
//!
//! ```bash
//! docker compose up -d          # wait 2-3 minutes for services to be ready
//! cargo run -p crabdance_examples --bin payment_idempotency
//! ```
//!
//! The gRPC endpoint defaults to `http://localhost:7833`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crabdance::client::error::TransportError;
use crabdance::client::GrpcWorkflowServiceClient;
use crabdance::core::{DataConverterExt, JsonDataConverter};
use crabdance::prelude::*;
use crabdance::proto::workflow_service::{RegisterDomainRequest, WorkflowService};
use uuid::Uuid;

const CADENCE_ENDPOINT: &str = "http://localhost:7833";
const DOMAIN: &str = "payment-idempotency-example";
const TASK_LIST: &str = "payment-idempotency-task-list";

// ============================================================================
// Data models — everything crossing the workflow/activity boundary is JSON.
// ============================================================================

/// Input to the workflow: what to charge, and who to email.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PaymentRequest {
    /// Business order identifier. Also the source of the Workflow ID
    /// (`order-<order_id>`), which is the caller's idempotency boundary.
    order_id: String,
    amount_cents: u64,
    customer_email: String,
}

/// Final workflow output.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PaymentResult {
    order_id: String,
    charge_id: String,
    status: String,
}

/// Input to `charge_card`. The `idempotency_key` is minted once in the workflow
/// via `side_effect` and carried here, so a retry passes the *same* key.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChargeRequest {
    amount_cents: u64,
    idempotency_key: String,
}

/// The provider's receipt for a charge. Returned on the first successful charge
/// and replayed verbatim to any retry that dedups on the same key.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct ChargeReceipt {
    charge_id: String,
    amount_cents: u64,
}

/// Input to `send_receipt_email`, likewise carrying a workflow-minted key.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct EmailRequest {
    to: String,
    idempotency_key: String,
}

// ============================================================================
// Fake downstream payment provider + mailer, shared by the worker and main().
// ============================================================================

/// Records what the "provider" and "mailer" have done, keyed by idempotency
/// key. This is the shared state `main()` inspects to prove idempotency.
#[derive(Default)]
struct Ledger {
    /// Money movements, keyed by charge idempotency key. `len() == 1` means the
    /// card was charged exactly once.
    charges: HashMap<String, ChargeReceipt>,
    /// Receipts sent, keyed by email idempotency key.
    emails: HashMap<String, String>,
    /// How many times the `charge_card` activity body ran (includes retries).
    /// `>= 2` proves a retry happened; contrast with `charges.len() == 1`.
    charge_invocations: u32,
    /// How many times the `send_receipt_email` activity body ran.
    email_invocations: u32,
}

/// The injected resource handed to activities via [`FromResources`]. Cloning it
/// clones the `Arc`, so every activity — and `main()` — shares one `Ledger`.
#[derive(Clone)]
struct PaymentGateway {
    ledger: Arc<Mutex<Ledger>>,
}

#[async_trait]
impl FromResources for PaymentGateway {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<PaymentGateway>()
            .cloned()
            .ok_or_else(|| ResourceError::new("PaymentGateway resource not configured on worker"))
    }
}

// ============================================================================
// Activities — each dedups on the workflow-supplied idempotency key.
// ============================================================================

/// Charge the customer's card. Idempotent on `input.idempotency_key`.
///
/// To prove the key is stable across retries, this deliberately fails *once*:
/// the very first time it sees a key it records the charge and then returns a
/// **retryable** error, simulating "the provider committed the charge but the
/// network dropped our response". Cadence retries with the identical input, the
/// retry finds the key already charged, and returns the cached receipt — so the
/// card moves money exactly once no matter how many times we retry.
#[activity(name = "charge_card")]
async fn charge_card(
    _ctx: &ActivityContext,
    gateway: PaymentGateway,
    input: ChargeRequest,
) -> Result<ChargeReceipt, ActivityError> {
    // No `.await` is held across this guard, so the std Mutex is fine here.
    let mut ledger = gateway.ledger.lock().unwrap();
    ledger.charge_invocations += 1;
    let attempt = ledger.charge_invocations;

    // Idempotent lookup: has the provider already accepted this key?
    if let Some(existing) = ledger.charges.get(&input.idempotency_key) {
        println!(
            "[charge_card] attempt {attempt}: key {} already charged -> returning cached receipt (NO double charge)",
            input.idempotency_key
        );
        return Ok(existing.clone());
    }

    // First time we've seen this key: actually move the money and record it.
    let receipt = ChargeReceipt {
        charge_id: format!("ch_{}", input.idempotency_key),
        amount_cents: input.amount_cents,
    };
    ledger
        .charges
        .insert(input.idempotency_key.clone(), receipt.clone());
    println!(
        "[charge_card] attempt {attempt}: charged {} cents under key {} -> then LOST the response",
        input.amount_cents, input.idempotency_key
    );

    // Simulate the lost response. A retryable error makes Cadence retry with the
    // SAME input (same idempotency key), which will hit the dedup branch above.
    Err(ActivityError::retryable(
        "payment provider charged the card but the response was lost",
    ))
}

/// Email the receipt. Idempotent on `input.idempotency_key` so a retry never
/// sends a second email.
#[activity(name = "send_receipt_email")]
async fn send_receipt_email(
    _ctx: &ActivityContext,
    gateway: PaymentGateway,
    input: EmailRequest,
) -> Result<(), ActivityError> {
    let mut ledger = gateway.ledger.lock().unwrap();
    ledger.email_invocations += 1;

    if ledger.emails.contains_key(&input.idempotency_key) {
        println!(
            "[send_receipt_email]: key {} already sent -> skipping (NO duplicate email)",
            input.idempotency_key
        );
        return Ok(());
    }

    ledger
        .emails
        .insert(input.idempotency_key.clone(), input.to.clone());
    println!(
        "[send_receipt_email]: sent receipt to {} under key {}",
        input.to, input.idempotency_key
    );
    Ok(())
}

// ============================================================================
// Workflow — mints stable keys, then calls the idempotent activities.
// ============================================================================

#[workflow(name = "process_payment")]
async fn process_payment(
    ctx: WorkflowContext,
    input: PaymentRequest,
) -> Result<PaymentResult, WorkflowError> {
    // Layer 2: mint one stable idempotency key per external call. `side_effect`
    // runs the closure once and records the result in history, so every replay
    // (and thus every activity retry) reproduces the same key. A SEPARATE key
    // for the charge and the email keeps their dedup domains independent.
    let charge_key: String = ctx.side_effect(|| Uuid::new_v4().to_string()).await;
    let email_key: String = ctx.side_effect(|| Uuid::new_v4().to_string()).await;

    // Retry policy: allow up to 3 attempts so the deliberate one-time failure in
    // `charge_card` is retried (and dedups) rather than failing the workflow.
    let options = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(10),
        schedule_to_start_timeout: Duration::from_secs(60),
        schedule_to_close_timeout: Duration::from_secs(60),
        retry_policy: Some(RetryPolicy {
            maximum_attempts: 3,
            ..Default::default()
        }),
        ..Default::default()
    };

    // The key travels as part of the activity INPUT — recorded once, replayed
    // byte-identically on every retry. This is what makes downstream dedup work.
    let charge = ChargeRequest {
        amount_cents: input.amount_cents,
        idempotency_key: charge_key,
    };
    let receipt: ChargeReceipt = call_activity!(ctx, charge_card, charge, options.clone()).await?;

    let email = EmailRequest {
        to: input.customer_email.clone(),
        idempotency_key: email_key,
    };
    let _: () = call_activity!(ctx, send_receipt_email, email, options.clone()).await?;

    Ok(PaymentResult {
        order_id: input.order_id,
        charge_id: receipt.charge_id,
        status: "CONFIRMED".to_string(),
    })
}

// ============================================================================
// main — domain register -> worker start -> start(x2) -> assert -> stop.
// ============================================================================

/// Register the example domain, ignoring an "already exists" error, then wait
/// briefly for the registration to propagate in the server's domain cache.
async fn register_domain(client: &GrpcWorkflowServiceClient) {
    let request = RegisterDomainRequest {
        name: DOMAIN.to_string(),
        description: Some("Payment idempotency example".to_string()),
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
    // A re-run will hit "domain already exists" — that is fine, ignore it.
    let _ = client.register_domain(request).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== Idempotent payment example ===\n");

    // 1. Connect to Cadence and register the domain.
    let grpc = GrpcWorkflowServiceClient::connect(CADENCE_ENDPOINT, DOMAIN, None).await?;
    register_domain(&grpc).await;
    println!("Domain registered: {DOMAIN}");

    // 2. The shared fake provider/mailer. `main()` and the worker hold the same
    //    Arc, so we can assert against it after the workflow completes.
    let ledger = Arc::new(Mutex::new(Ledger::default()));
    let gateway = PaymentGateway {
        ledger: ledger.clone(),
    };

    // 3. Register the workflow and activities on a registry.
    let registry = Arc::new(WorkflowRegistry::new());
    process_payment_cadence::register(registry.as_ref());
    charge_card_cadence::register(registry.as_ref());
    send_receipt_email_cadence::register(registry.as_ref());

    // 4. Start a worker, injecting the gateway as a shared resource.
    let service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync> =
        Arc::new(grpc.clone());
    let worker = CadenceWorker::new(
        DOMAIN,
        TASK_LIST,
        WorkerOptions {
            identity: "payment-idempotency-worker".to_string(),
            disable_sticky_execution: true,
            ..Default::default()
        },
        registry,
        service,
    )
    .with_resources(gateway);
    worker.start()?;
    println!("Worker started on task list: {TASK_LIST}\n");

    // 5. A client for starting workflows and awaiting their results.
    let client =
        WorkflowClient::connect(CADENCE_ENDPOINT, DOMAIN, ClientOptions::default()).await?;

    // Simulate a business order id, then derive the Workflow ID from it.
    let order_id = Uuid::new_v4().to_string();
    let request = PaymentRequest {
        order_id: order_id.clone(),
        amount_cents: 4999,
        customer_email: "buyer@example.com".to_string(),
    };
    let converter = JsonDataConverter;
    let args = converter.encode(&request)?;

    // Layer 1: business-derived Workflow ID + reject-duplicate reuse policy.
    let start_options = StartWorkflowOptions {
        id: format!("order-{order_id}"),
        task_list: TASK_LIST.to_string(),
        execution_start_to_close_timeout: Some(Duration::from_secs(120)),
        task_start_to_close_timeout: Some(Duration::from_secs(10)),
        workflow_id_reuse_policy: WorkflowIdReusePolicy::RejectDuplicate,
        ..Default::default()
    };

    // First start.
    println!("Starting workflow for order {order_id}...");
    let run = client
        .execute_workflow(
            start_options.clone(),
            process_payment_cadence::NAME,
            Some(&args),
        )
        .await?;
    println!(
        "  Workflow ID (caller-chosen, business-derived): {}",
        run.get_id()
    );
    println!(
        "  Run ID (server-assigned, one per attempt):     {}",
        run.run_id()
    );

    let result_bytes = run
        .get()
        .await?
        .ok_or("workflow completed without a result payload")?;
    let result: PaymentResult = converter.decode(&result_bytes)?;
    println!("Workflow completed: {result:?}\n");

    // Layer 1 in action: starting the SAME order again is rejected — no second
    // run is created (the first has already closed under RejectDuplicate).
    println!("Attempting a duplicate start with the same Workflow ID...");
    let second = client
        .execute_workflow(
            start_options.clone(),
            process_payment_cadence::NAME,
            Some(&args),
        )
        .await;
    match &second {
        Ok(dup) => panic!(
            "duplicate start should have been rejected, but created run {}",
            dup.run_id()
        ),
        Err(e) => println!("  Duplicate start rejected as expected: {e}\n"),
    }

    // ---- Assertions: prove both layers of idempotency held. ----
    {
        let l = ledger.lock().unwrap();
        println!(
            "Ledger: charge_invocations={}, charges={}, email_invocations={}, emails={}",
            l.charge_invocations,
            l.charges.len(),
            l.email_invocations,
            l.emails.len(),
        );
        // Layer 2: charged exactly once despite a retry.
        assert!(
            l.charge_invocations >= 2,
            "expected charge_card to be retried at least once, saw {} invocation(s)",
            l.charge_invocations
        );
        assert_eq!(l.charges.len(), 1, "card must be charged exactly once");
        // Layer 2: emailed exactly once.
        assert_eq!(l.email_invocations, 1, "receipt email body ran once");
        assert_eq!(l.emails.len(), 1, "receipt must be emailed exactly once");
    }
    assert_eq!(
        result.status, "CONFIRMED",
        "workflow must confirm the order"
    );
    // Layer 1: the duplicate start created no second execution.
    assert!(second.is_err(), "duplicate order start must be rejected");

    worker.stop();
    println!("\nAll idempotency assertions passed.");
    Ok(())
}
