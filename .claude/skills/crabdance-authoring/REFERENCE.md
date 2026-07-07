# crabdance authoring reference

Detailed API companion to [SKILL.md](SKILL.md). The authoritative prose docs are the
`crabdance::guide` rustdoc module (`cargo doc -p crabdance --open`); runnable reference
programs are the `crabdance_examples` crate binaries.

## WorkflowContext surface

| Method | Purpose |
|---|---|
| `execute_activity(name, Option<Vec<u8>>, ActivityOptions)` | schedule an activity; await = durable block until terminal result. Prefer `call_activity!(ctx, fn, input, opts)` which derives the name and does serde; use the raw method only for dynamic names. |
| `execute_child_workflow(name, input, ChildWorkflowOptions)` | run a child workflow; use for long-lived sub-orchestrations with their own retry/timeout/visibility |
| `sleep(Duration)` | durable timer, fire-and-forget |
| `new_timer(Duration)` → `CancellableTimer` | take `timer.cancel_handle()` **before** awaiting; awaiting consumes the timer |
| `now()` | deterministic clock (`chrono::DateTime<Utc>` from history) |
| `side_effect(closure)` | record a non-deterministic value (UUID, external snapshot) into history once; every replay observes the same value |
| `mutable_side_effect(id, closure, equals)` | like `side_effect` for a value that may legitimately change across the workflow's life |
| `get_version("change-id", DEFAULT_VERSION, max)` | branch old/new code paths for in-flight histories (`DEFAULT_VERSION` from `crabdance::workflow`) |
| `is_replaying()` | suppress non-replay-safe side effects (external logging etc.) |
| `spawn(future)` | dispatcher-driven task spawn (the only legal spawn in workflow code) |
| `get_signal_channel(name)` | returns a channel; `chan.recv().await` durably blocks for the signal payload (`Option<Vec<u8>>`) |
| `set_query_handler(name, closure)` | register early; handler must be pure/deterministic (runs during replay), gets encoded args, returns `Result<Vec<u8>, _>` |
| `await_condition(pred)` | park until a pure predicate over workflow state holds; resolves `Err` if the scope is cancelled. Double await: the method builds the future, `.await` drives it |
| `await_condition_with_timeout(dur, pred)` | `Ok(true)` condition met, `Ok(false)` timeout, `Err` cancelled; the backing durable timer is auto-cancelled on win |
| `continue_as_new(name, input, ContinueAsNewOptions)` | atomically complete this run, start fresh (same Workflow ID, new Run ID, empty history); never returns |
| `is_cancelled()` / `cancelled()` | poll / await workflow-level cancellation |
| `new_scope()` → `CancelScope` | child cancellation scope; `scope.cancel()` cancels exactly that subtree (siblings untouched) |
| `new_disconnected_scope()` | no inbound cancel edge — for compensation/cleanup. Work in it **must be awaited** before returning |
| `scoped(\|scope\| async { ... })` | cancels whatever is left in-flight in the scope on every exit path — the right wrapper for select races and parallel batches |

RAII cancel-on-drop is opt-in via `scope.drop_guard()`; a plain drop of a scope/future
never cancels anything. Cancellation affects *operations*, never *code* — nothing aborts
your async blocks at an `.await`.

## workflow_select!

`tokio::select!` with `biased;` forced (writing `biased;` yourself is a compile error);
otherwise tokio's exact syntax (patterns, `if` guards, `else`). Branch priority is fixed
top-to-bottom, so the winner is a pure function of workflow state — bare `tokio::select!`
picks its polling start at random and silently corrupts replay.

- Trailing `default => expr` arm = non-blocking select (Go's `AddDefault`); must be last,
  cannot combine with `else`.
- Quirk (same as Go): a *fresh* activity future submits its schedule decision on first
  poll, so a default-armed select over it both schedules the activity and takes `default`.
- Enforce mechanically — add to the `clippy.toml` next to your workflow crate's `Cargo.toml`:

  ```toml
  disallowed-methods = [
      { path = "tokio::macros::support::thread_rng_n", reason = "unbiased tokio::select! breaks workflow replay determinism; use workflow_select!" },
  ]
  ```

  `thread_rng_n` is the RNG hook only an *unbiased* `tokio::select!` expands, so the lint
  flags exactly the dangerous selects while `workflow_select!` stays clean. Bare
  `tokio::select!` remains fine in activity code — opt a mixed crate out with a
  crate-level `#![allow(clippy::disallowed_methods)]` if needed.

Timeout idiom (signal vs durable timer):

```rust
let mut approved = ctx.get_signal_channel("approved");
let deadline = ctx.sleep(Duration::from_secs(24 * 60 * 60));
workflow_select! {
    sig = approved.recv() => { /* approval first */ }
    _ = deadline => { /* timed out */ }
}
```

## ActivityContext surface

| Method | Purpose |
|---|---|
| `record_heartbeat(Some(&bytes))` | prove liveness within `heartbeat_timeout`; details double as a checkpoint |
| `get_heartbeat_details()` | last heartbeat details from the *previous attempt* — resume where a retry left off |
| `is_cancelled()` | activity/workflow cancellation reached this attempt |
| `worker_stopping()` | future resolving on worker shutdown — `tokio::select!` on it (bare tokio select is fine in activities), checkpoint, return `ActivityError::cancelled()` |
| `resources::<T>()` | `Option<&T>` for a type registered via `worker.with_resources(t)` |

### Resource injection (the idiomatic way)

Add a guard argument implementing `FromResources` between the context and the input;
the SDK resolves it before the body runs:

```rust
#[derive(Clone)]
struct Mailer { pool: Arc<SmtpPool> }

#[async_trait]
impl FromResources for Mailer {
    async fn get(ctx: ResourceContext<'_>) -> Result<Self, ResourceError> {
        ctx.resources::<Mailer>()
            .cloned()
            .ok_or_else(|| ResourceError::new("Mailer resource not configured on worker"))
    }
}

#[activity(name = "send_email")]
async fn send_email(
    _ctx: &ActivityContext,
    mailer: Mailer,        // injected from the worker's resources
    input: EmailRequest,   // decoded from the payload
) -> Result<(), ActivityError> { ... }
```

Register the value with `CadenceWorker::new(...).with_resources(mailer)`. A worked
end-to-end version is the `payment_idempotency` example binary.

## Options

`ActivityOptions` (set by the **calling workflow**, not the activity):

- `start_to_close_timeout` — max time for one attempt once picked up. **Almost always set.**
- `schedule_to_start_timeout` — max queue wait for a free worker.
- `schedule_to_close_timeout` — end-to-end budget across all attempts.
- `heartbeat_timeout` — max gap between heartbeats.
- `retry_policy: Option<RetryPolicy>`.

`RetryPolicy`: `initial_interval`, `backoff_coefficient` (e.g. `2.0`), `maximum_interval`,
`maximum_attempts` (`0` = unlimited), `non_retryable_error_types: Vec<String>` (failure
reasons never retried, even if raised retryable), `expiration_interval`.

`StartWorkflowOptions` (client side): `id` (**derive from business data** — it's the
idempotency boundary), `task_list`, `execution_start_to_close_timeout`,
`task_start_to_close_timeout`, `workflow_id_reuse_policy`
(e.g. `WorkflowIdReusePolicy::RejectDuplicate`).

`ChildWorkflowOptions`: leave `workflow_id` empty to let the SDK derive a deterministic one.

## Errors — three types, one per layer

- **`ActivityError`** (activity body): the retryable/fatal split is the point —
  `ActivityError::retryable("gateway timeout")` vs `ActivityError::non_retryable("card declined")`;
  `execution_failed(msg)` / `execution_failed_error(err)` (wraps a typed `std::error::Error`,
  e.g. serde failures); `cancelled()`.
- **`WorkflowError`** (workflow body): failed awaited activities surface as this; construct
  with `execution_failed(msg)` / `message(...)`. Cancellation and continue-as-new travel as
  variants but are **control flow** — check `is_cancelled()` / `is_continue_as_new()` before
  treating a non-`Ok` as a failure.
- **`CadenceError`** (client calls): matcher helpers in `crabdance::core` —
  `is_workflow_execution_already_started_error(&e)` (the happy path for idempotent starts),
  `is_timeout_error`, `is_canceled_error`, etc.

## Client surface

```rust
let client = WorkflowClient::connect("http://localhost:7833", "my-domain", ClientOptions::default()).await?;
let exec = client.start_workflow(opts, "checkout", Some(&input)).await?;   // returns on server accept
let run  = client.execute_workflow(opts, checkout_cadence::NAME, Some(&args)).await?;
let out  = run.get().await?;                                               // Option<Vec<u8>>: await completion
client.signal_workflow(workflow_id, run_id, "approved", payload).await?;
client.query_workflow(workflow_id, run_id, "get_status", None).await?;
client.cancel_workflow(...)                                                // propagates to the root CancelScope
```

Encode/decode payloads with `JsonDataConverter` (`crabdance::core::{DataConverterExt, JsonDataConverter}`)
or plain `serde_json`.

## Authoring without macros

For dynamic registration (names known only at runtime) or a generic impl serving many
workflow names, implement the `Workflow`/`Activity` traits directly. Shape: `execute`
returns `Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError/ActivityError>> + Send>>`,
body wrapped in `Box::pin(async move { ... })`, implementing type is `Clone`.
Register by name: `registry.register_workflow("Name", Box::new(Impl))`.
Otherwise prefer the macros — they eliminate the boxing and the serde boilerplate.

## Testing with WorkflowTestEnv

Drives the **real** `WorkflowContext` + dispatcher in-process: mocked activities,
virtual clock (auto-fired timers), signal delivery. Days-long workflows test in microseconds.

```rust
let mut env = WorkflowTestEnv::new();
env.on_activity_call("charge_card")
    .returns(serde_json::to_vec(&"ch_abc123").unwrap())
    .once();
let run = env.execute(|ctx: WorkflowContext| async move { /* workflow body */ });
run.assert_expectations();
let out: String = serde_json::from_slice(&run.unwrap_output()).unwrap();
```

Mock builder: `.with_args(json)`, `.returns(bytes)`, `.errors(reason)`, `.runs(closure)`,
`.after(duration)` (virtual-clock delay), `.once()` / `.times(n)`.
Env: `env.signal(...)` before a run, `env.set_version(...)`; result:
`run.query_workflow(...)`, `run.unwrap_output()`, `run.assert_expectations()`.

For replay-safety of *deployed* workflow changes, replay real production histories with
the Replayer/shadow worker (`crabdance::shadow`) before rolling out — the recommended
safety net for any change to a workflow with in-flight executions.

## Patterns

Each has a fully-commented runnable program: `cargo run -p crabdance_examples --bin <name>`.

- **Idempotency** (`payment_idempotency`) — two independent layers:
  1. *Idempotent start*: Workflow ID derived from business data + `RejectDuplicate`,
     treat "already started" as success.
  2. *Idempotent external call*: mint a key once in the workflow with `side_effect`,
     pass it **as activity input** so every retry carries the identical key and the
     provider dedups. One key per external call, never reused across calls.
- **Long-running timers** (`long_running_timers`) — `ctx.sleep` raced against a signal
  via `workflow_select!` for "act after N days unless the user acted first"; recurring
  versions do one period per run then `continue_as_new` so history stays bounded.
- **Saga** (`saga`) — no distributed rollback exists: compensate instead. Push an undo
  activity name per completed step; on a later failure, walk the list in **reverse**,
  then return the original error. Make every compensation idempotent; a worker that dies
  mid-rollback resumes the rollback on replay. After *cancellation*, run compensations in
  a disconnected scope and finish with `WorkflowError::cancelled()`.
