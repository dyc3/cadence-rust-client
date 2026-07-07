---
name: crabdance-authoring
description: Author production Cadence workflows and activities with the crabdance Rust SDK — best practices, determinism rules, common patterns (idempotency, sagas, timers, approval flows), error handling, and testing. Use when writing, reviewing, or debugging application workflow/activity code for a project that depends on the crabdance crate.
---

# Authoring crabdance workflows & activities

Everything you touch comes from one import: `use crabdance::prelude::*;`.
The rendered prose docs live in the `crabdance::guide` rustdoc module; runnable
reference programs are the `crabdance_examples` crate binaries.
Full API details: [REFERENCE.md](REFERENCE.md).

## Quick start

```rust
use crabdance::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
struct Order { id: String, total_cents: u64 }

// Activities do the real work (I/O allowed, no determinism constraint, must be idempotent).
#[activity(name = "charge_card")]
async fn charge_card(_ctx: &ActivityContext, order: Order) -> Result<String, ActivityError> {
    Ok("ch_abc123".to_string())
}

// Workflows orchestrate (durable, deterministic, no I/O).
#[workflow(name = "checkout")]
async fn checkout(ctx: WorkflowContext, order: Order) -> Result<String, WorkflowError> {
    let opts = ActivityOptions {
        start_to_close_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    let charge_id: String = call_activity!(ctx, charge_card, order, opts).await?;
    Ok(charge_id)
}
```

Each `#[workflow]`/`#[activity]` fn generates a `<fn_name>_cadence` module with
`register(&registry)` and `NAME`. Wire up a worker:

```rust
let registry = Arc::new(WorkflowRegistry::new());
checkout_cadence::register(registry.as_ref());
charge_card_cadence::register(registry.as_ref());
let worker = CadenceWorker::new(domain, task_list, WorkerOptions::default(), registry, service);
worker.start()?;   // service: Arc<dyn WorkflowService<...>> from GrpcWorkflowServiceClient
```

Everything crossing the wire (args, returns, signal/query payloads) must be
`serde::Serialize + Deserialize` — encoded by the DataConverter (JSON by default).

## Determinism: the rules that break everything if violated

Workflow code is replayed from history; it must make identical decisions every run.
**Forbidden in workflow code** (all fine in activities):

| Never | Instead |
|---|---|
| `SystemTime::now()`, `Instant::now()` | `ctx.now()` |
| `rand`, random UUIDs | `ctx.side_effect(\|\| ...)` / `mutable_side_effect` |
| `tokio::time::sleep`, `thread::sleep` | `ctx.sleep(dur)` / `ctx.new_timer(dur)` |
| `tokio::spawn` | `ctx.spawn(async { ... })` |
| bare `tokio::select!` (random polling order) | `workflow_select!` (biased top-to-bottom) |
| iterating a `HashMap` | sort keys first, or use `BTreeMap` |
| direct I/O (network, disk, DB) | an activity |

Enforce the select rule mechanically with a clippy `disallowed-methods` entry — see
[REFERENCE.md](REFERENCE.md#workflow_select).

## Best practices

**Workflow design**
- Derive the **Workflow ID from business data** (`order-1234`, never a random UUID) and
  pick a `workflow_id_reuse_policy` — the ID is the caller's idempotency boundary. Treat
  an "already started" error as success on retried starts.
- Never use the **Run ID** for anything idempotency-related: a new one is minted on
  every start, retry, reset, and continue-as-new.
- **Version code changes** with `ctx.get_version("change-id", DEFAULT_VERSION, 1)` before
  deploying logic changes while old executions are in flight — otherwise their replays break.
- Unbounded loops (subscriptions, queue processors, recurring reminders) grow history
  forever: do one period of work, then `ctx.continue_as_new(...)`.
- Child workflow vs activity: reach for `execute_child_workflow` when the sub-task is
  itself long-lived, orchestrates its own activities, or needs its own retry/timeout policy.

**Activity design**
- Make every activity **idempotent** — Cadence guarantees at-least-once execution. Mint
  idempotency keys in the *workflow* via `side_effect` and pass them in as input; a key
  minted inside the activity body changes on every retry and defeats dedup.
- Distinguish failures: `ActivityError::retryable("gateway timeout")` for transient,
  `ActivityError::non_retryable("card declined")` for permanent. Always set
  `start_to_close_timeout`; add a `RetryPolicy` deliberately.
- Long-running activities should `record_heartbeat(Some(&checkpoint))` — the details are
  handed to the next attempt via `get_heartbeat_details()`, so retries resume, not restart.
- Inject shared infra (DB pools, HTTP clients) as typed `FromResources` guard arguments
  registered with `worker.with_resources(...)` — not globals.

## Common patterns

- **Approval with deadline**: race `ctx.get_signal_channel(..).recv()` against
  `ctx.sleep(..)` in a `workflow_select!`. For "wait until state says so" (N approvals),
  use `ctx.await_condition(pred)` instead of channel bookkeeping.
- **Idempotent payment**: business Workflow ID + `RejectDuplicate` (layer 1), plus a
  `side_effect`-minted key per external call (layer 2).
- **Saga / compensation**: push an undo activity per completed step; on failure walk them
  in reverse. Compensation after *cancellation* runs in a disconnected scope.
- **Reminders / periodic work**: sleep one period, act, `continue_as_new`.

Worked versions with full commentary: [REFERENCE.md](REFERENCE.md#patterns) and the
`crabdance_examples` binaries (`payment_idempotency`, `long_running_timers`, `saga`).

## Footguns

- **Losing select branches keep running server-side.** Dropping a future never cancels
  the operation. Wrap races in `ctx.scoped(|scope| ...)` to cancel losers on every exit path.
- **Disconnected-scope cleanup must be awaited** before the workflow returns —
  fire-and-forget compensation silently never runs.
- **Cancelled errors are control flow.** After a cancel, check `e.is_cancelled()`;
  don't retry them — run compensation, then return `WorkflowError::cancelled()`.
- **Query handlers must be pure and deterministic** — they run during replay too.
- **Never hand-roll `poll_fn`-style waiting** — the deterministic dispatcher will never
  re-poll it and the workflow stalls. Use `ctx.await_condition(pred)` (note the double
  await: the method builds the future, `.await` drives it).

## Testing

Unit-test workflow logic without a server via `WorkflowTestEnv`: it drives the real
context and dispatcher with mocked activities, a virtual clock (days pass in
microseconds), and signal delivery — see [REFERENCE.md](REFERENCE.md#testing-with-workflowtestenv).
Before deploying changes to already-running workflows, replay production histories with
the Replayer/shadow worker to catch non-determinism regressions.
