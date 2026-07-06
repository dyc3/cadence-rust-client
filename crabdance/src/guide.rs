//! # The Crabdance guide
//!
//! A task-oriented tour of the library, from your first workflow to the durability
//! patterns that make Cadence worth using. Each page below is prose plus code; the
//! runnable, CI-verified reference programs live in the `crabdance_examples` crate
//! (`cargo run -p crabdance_examples --bin <name>`).
//!
//! Start with [`getting_started`], then read [`determinism`] — it is the one concept
//! that, misunderstood, breaks everything else.
//!
//! ## A note on the code blocks
//!
//! The idiomatic way to author workflows and activities is the `#[workflow]` /
//! `#[activity]` / `call_activity!` macros. Those macros expand to paths rooted at the
//! umbrella `crabdance` crate, so they cannot be compiled *inside this crate's own
//! doctests*. Wherever you see a macro snippet it is fenced ` ```ignore ` and paired
//! with a runnable counterpart in `crabdance_examples`. The mechanical fragments
//! (plain methods on [`WorkflowContext`](crate::workflow::WorkflowContext) and the
//! client) are compiled for real, so they are trustworthy but a little more verbose
//! than the macro form you will actually write.
//!
//! ## Contents
//!
//! - [`getting_started`] — install, run a server, write and run your first workflow
//! - [`workflows`] — authoring with `#[workflow]`, calling activities and children
//! - [`activities`] — authoring with `#[activity]`, retries, heartbeats, cancellation
//! - [`determinism`] — the replay contract, `side_effect`, `get_version`
//! - [`signals_and_queries`] — reacting to external events and exposing state
//! - [`timers`] — durable delays and the timer/signal race
//! - [`selecting_and_waiting`] — `workflow_select!` and condition-await, done deterministically
//! - [`testing`] — unit-testing workflow logic without a server
//! - [`error_handling`] — workflow vs activity errors, retryable vs fatal
//! - [`no_macros`] — the trait API the macros desugar to
//! - [`patterns`] — end-to-end cookbooks for common problems

pub mod getting_started {
    //! # Getting started
    //!
    //! ## What Cadence is
    //!
    //! [Cadence](https://cadenceworkflow.io/) is a *durable execution* engine. You
    //! write ordinary-looking `async` code, and the Cadence server persists its
    //! progress event by event. If the process running your code crashes, is
    //! redeployed, or the machine dies, the code resumes exactly where it left off —
    //! its local variables, its position in a loop, the timer it was waiting on, all
    //! reconstructed. A workflow can run for milliseconds or for months.
    //!
    //! It achieves this by splitting your program into two kinds of code:
    //!
    //! - A **workflow** *orchestrates*. It is durable, deterministic control flow: it
    //!   decides what to do and in what order, waits for things, and handles failures.
    //!   It must never do I/O or read the wall clock directly (see [`determinism`](crate::guide::determinism)).
    //! - An **activity** does the actual *work* — the I/O, the API calls, the database
    //!   writes. Activities can fail, so Cadence retries them until they succeed (or a
    //!   retry policy gives up). They should therefore be idempotent.
    //!
    //! And two runtime roles host and drive that code:
    //!
    //! - A **worker** is a process that hosts your workflow and activity functions and
    //!   long-polls the server for tasks to run. You run one or more workers.
    //! - A **client** starts, signals, queries, and cancels workflows from the outside
    //!   — from an HTTP handler, a CLI, a cron job, another service.
    //!
    //! Each running workflow has two identifiers. The **Workflow ID** is chosen by you,
    //! the caller (e.g. `order-1234`), and is your idempotency boundary: starting "the
    //! same" logical workflow twice collapses to one execution under the configured
    //! reuse policy. The **Run ID** is a UUID the server assigns to each *attempt*
    //! (a new one on every start, retry, reset, and continue-as-new). Keep these
    //! straight — [`determinism`](crate::guide::determinism) and [`patterns::idempotency`](crate::guide::patterns::idempotency) both hinge on it.
    //!
    //! > *Porting from the Go client?* The four roles map one-to-one. `worker.Worker`
    //! > becomes [`CadenceWorker`](crate::worker::CadenceWorker), `client.Client`
    //! > becomes [`WorkflowClient`](crate::client::WorkflowClient), and Go's
    //! > `workflow.Context` becomes [`WorkflowContext`](crate::workflow::WorkflowContext).
    //!
    //! ## Add the dependency
    //!
    //! ```toml
    //! [dependencies]
    //! crabdance = "0.3"
    //! serde = { version = "1", features = ["derive"] }
    //! serde_json = "1"
    //! tokio = { version = "1", features = ["full"] }
    //! ```
    //!
    //! Nearly everything you touch is re-exported from one module:
    //!
    //! ```
    //! use crabdance::prelude::*;
    //! ```
    //!
    //! ## Start a server
    //!
    //! You need a Cadence server to run against. The repository ships a Docker Compose
    //! stack:
    //!
    //! ```text
    //! docker compose up -d
    //! # wait 2-3 minutes for the services to come up, then:
    //! docker compose ps
    //! ```
    //!
    //! This exposes the Cadence gRPC endpoint at `localhost:7833` and a web UI at
    //! `http://localhost:8088` where you can watch executions and their history.
    //! You will also need a **domain** (Cadence's namespace); register one named
    //! `my-domain` with the Cadence CLI or the web UI before starting workflows.
    //!
    //! ## Run the examples
    //!
    //! The fastest way to see all of this working end-to-end is the examples crate.
    //! Each cookbook in [`patterns`](crate::guide::patterns) has a runnable counterpart:
    //!
    //! ```text
    //! cargo run -p crabdance_examples --bin payment_idempotency
    //! cargo run -p crabdance_examples --bin long_running_timers
    //! cargo run -p crabdance_examples --bin saga
    //! ```
    //!
    //! For a minimal, self-contained worker written against the *trait* API (no
    //! macros), see `crabdance/examples/quick_start.rs`:
    //!
    //! ```text
    //! cargo run -p crabdance --example quick_start
    //! ```
    //!
    //! ## Start a workflow from a client
    //!
    //! A worker hosts the code; a client kicks it off. Connecting and starting looks
    //! like this (see [`workflows`](crate::guide::workflows) and [`no_macros`](crate::guide::no_macros) for the worker side):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
    //! let client =
    //!     WorkflowClient::connect("http://localhost:7833", "my-domain", ClientOptions::default())
    //!         .await?;
    //!
    //! let options = StartWorkflowOptions {
    //!     // The Workflow ID is your idempotency key — derive it from business data.
    //!     id: "order-1234".to_string(),
    //!     task_list: "orders".to_string(),
    //!     execution_start_to_close_timeout: Some(Duration::from_secs(3600)),
    //!     ..Default::default()
    //! };
    //!
    //! let input = serde_json::to_vec(&"order-1234")?;
    //! let execution = client
    //!     .start_workflow(options, "checkout", Some(&input))
    //!     .await?;
    //! println!("started run {}", execution.run_id);
    //! # Ok(()) }
    //! ```
    //!
    //! `start_workflow` returns as soon as the server has accepted the workflow — it
    //! does not wait for it to finish. From here, continue to [`workflows`](crate::guide::workflows) to write
    //! the `checkout` workflow itself.
}

pub mod workflows {
    //! # Writing workflows
    //!
    //! A workflow is an `async fn` annotated with `#[workflow]`. Its first argument is
    //! a [`WorkflowContext`](crate::workflow::WorkflowContext) — your handle to every
    //! durable operation — and its remaining arguments are the (deserialized) input.
    //! Input and output are carried as [`Payload`s](crate::core) encoded by the
    //! configured **DataConverter** (JSON by default), so every argument and the return
    //! type must be `serde::Serialize` + `Deserialize`.
    //!
    //! ```ignore
    //! use crabdance::prelude::*;
    //! use serde::{Deserialize, Serialize};
    //!
    //! #[derive(Serialize, Deserialize)]
    //! struct Order { id: String, total_cents: u64 }
    //!
    //! #[workflow(name = "checkout")]
    //! async fn checkout(ctx: WorkflowContext, order: Order) -> Result<(), WorkflowError> {
    //!     let opts = ActivityOptions {
    //!         start_to_close_timeout: Duration::from_secs(30),
    //!         ..Default::default()
    //!     };
    //!     // `call_activity!` handles serialization and gives you a typed result.
    //!     let _: () = call_activity!(ctx, charge_card, order, opts).await?;
    //!     Ok(())
    //! }
    //! ```
    //!
    //! This snippet is `ignore`-fenced because the macros cannot expand inside this
    //! crate's doctests; the runnable equivalent is
    //! `cargo run -p crabdance_examples --bin payment_idempotency`, and a compiled
    //! macro worker lives in `crabdance/tests/readme_macro_worker.rs`.
    //!
    //! ## Calling activities
    //!
    //! `call_activity!(ctx, name, input, options)` is sugar over the underlying method,
    //! [`WorkflowContext::execute_activity`](crate::workflow::WorkflowContext::execute_activity),
    //! which takes the activity name, the already-encoded input bytes, and
    //! [`ActivityOptions`](crate::core::ActivityOptions). Awaiting it durably blocks the
    //! workflow until the activity completes (across as many retries as the retry policy
    //! allows) and yields the encoded result:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let opts = ActivityOptions {
    //!     start_to_close_timeout: Duration::from_secs(30),
    //!     ..Default::default()
    //! };
    //! let bytes = ctx.execute_activity("charge_card", None, opts).await?;
    //! let _charge_id: String = serde_json::from_slice(&bytes).unwrap();
    //! # Ok(()) }
    //! ```
    //!
    //! Prefer the `call_activity!` macro in real code: it derives the name from the
    //! `#[activity]` definition and does the `serde` encode/decode for you. Reach for
    //! `execute_activity` directly only when the activity name is dynamic.
    //!
    //! ## Child workflows
    //!
    //! A workflow can start another workflow as a *child* with
    //! [`execute_child_workflow`](crate::workflow::WorkflowContext::execute_child_workflow).
    //! Awaiting it blocks until the child completes and yields its result. Reach for a
    //! child (rather than an activity) when the sub-task is itself long-lived,
    //! orchestrates its own activities, or needs its own retry/timeout policy and its
    //! own entry in Visibility:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let opts = ChildWorkflowOptions {
    //!     // Leave `workflow_id` empty to let the SDK derive a deterministic one.
    //!     execution_start_to_close_timeout: Duration::from_secs(600),
    //!     ..Default::default()
    //! };
    //! let result = ctx
    //!     .execute_child_workflow("fulfil_order", None, opts)
    //!     .await?;
    //! let _ = result;
    //! # Ok(()) }
    //! ```
    //!
    //! ## Cancellation scopes
    //!
    //! When a client cancels a running workflow (`client.cancel_workflow(...)`), that
    //! cancellation now **propagates automatically**: the server's
    //! `WorkflowExecutionCancelRequested` cancels the workflow's *root scope* at its
    //! history-ordered position, and every in-flight operation created from `ctx` —
    //! activities, timers, child workflows — receives a real cancel request. A
    //! cancelled operation's future resolves with a *cancelled error*, and a workflow
    //! that returns a cancelled error closes as **Canceled** (`CancelWorkflowExecution`).
    //!
    //! <div class="warning">
    //!
    //! **Behavior change — semver-noteworthy for upgraders.** Previously workflow-level
    //! cancellation was an advisory flag that propagated to nothing, and a workflow that
    //! returned early closed as **Failed**. Now in-flight activities and children
    //! genuinely receive cancel requests, and a cancelled root closes as **Canceled**,
    //! not Failed. The old `get_cancellation_channel` / `CancellationChannel` surface is
    //! replaced by [`ctx.cancelled()`](crate::workflow::WorkflowContext::cancelled).
    //!
    //! </div>
    //!
    //! Observe cancellation with
    //! [`ctx.is_cancelled()`](crate::workflow::WorkflowContext::is_cancelled) (a poll) or
    //! by awaiting [`ctx.cancelled()`](crate::workflow::WorkflowContext::cancelled) (a
    //! future that resolves once the workflow is cancelled) — the per-scope replacement
    //! for the removed cancellation channel. Cancellation affects *operations*, never
    //! *code*: nothing aborts your async tasks at an `.await`, so long-running logic
    //! either awaits `cancelled()` or lets a cancelled operation error surface.
    //!
    //! ### Cancelled errors are control flow — don't blind-retry
    //!
    //! After a cancel, innocent-looking operations start returning cancelled errors.
    //! Match them with
    //! [`is_cancelled()`](crate::workflow::WorkflowError::is_cancelled) and treat them as
    //! control flow, not as a transient failure to retry:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! # let opts = ActivityOptions::default();
    //! if let Err(e) = ctx.execute_activity("do_work", None, opts.clone()).await {
    //!     if !e.is_cancelled() {
    //!         return Err(e); // a genuine failure — propagate (or retry) as usual
    //!     }
    //!     // Cancelled: run compensation in a *disconnected* scope so the cleanup
    //!     // survives the cancellation, then close the workflow as Canceled.
    //!     let cleanup = ctx.new_disconnected_scope();
    //!     cleanup
    //!         .execute_activity("release_resources", None, opts)
    //!         .await?; // MUST be awaited — see the warning below
    //!     return Err(WorkflowError::cancelled());
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ### Scopes for races and batches
    //!
    //! [`ctx.new_scope()`](crate::workflow::WorkflowContext::new_scope) creates a child
    //! [`CancelScope`](crate::workflow::CancelScope); operations created from a scope
    //! belong to it, and `scope.cancel()` cancels exactly that subtree (siblings are
    //! untouched). Because dropping a future never talks to the server, a
    //! [`workflow_select!`](crate::workflow::workflow_select) loser would otherwise
    //! leak its live operation — so the
    //! [`scoped`](crate::workflow::WorkflowContext::scoped) combinator cancels whatever
    //! is left in-flight on every exit path. Use it for cancel-the-losers races and
    //! parallel batches:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! # let opts = ActivityOptions::default();
    //! let winner = ctx
    //!     .scoped(|scope| async move {
    //!         workflow_select! {
    //!             r = scope.execute_activity("fast", None, opts.clone()) => r,
    //!             r = scope.execute_activity("slow", None, opts) => r,
    //!         }
    //!     })
    //!     .await?; // the losing activity receives a real cancel request here
    //! let _ = winner;
    //! # Ok(()) }
    //! ```
    //!
    //! ### Disconnected scopes for cleanup
    //!
    //! [`ctx.new_disconnected_scope()`](crate::workflow::WorkflowContext::new_disconnected_scope)
    //! (Go's `NewDisconnectedContext`) has no inbound cancel edge, so workflow-level
    //! cancellation does not reach the work inside it — exactly what compensation and
    //! cleanup need.
    //!
    //! <div class="warning">
    //!
    //! **A disconnected scope still dies with the execution.** Cleanup work in a
    //! disconnected scope must be **awaited before the workflow returns**. Fire-and-forget
    //! cleanup (spawning it and returning immediately) silently never runs, because the
    //! execution closes first — this is the number-one predicted misuse.
    //!
    //! </div>
    //!
    //! For opt-in RAII cancel-on-drop (defer-style coverage), take a
    //! [`scope.drop_guard()`](crate::workflow::CancelScope::drop_guard); a plain drop of a
    //! scope, future, or clone never cancels anything.
    //!
    //! ## `continue_as_new`
    //!
    //! A workflow's history grows with every event. A workflow that loops "forever"
    //! (a subscription that renews monthly, a queue processor) would grow an unbounded
    //! history and eventually hit the server's size limit. The fix is
    //! [`continue_as_new`](crate::workflow::WorkflowContext::continue_as_new): it
    //! atomically completes the current run and starts a fresh one — same Workflow ID,
    //! new Run ID, empty history — with input you choose (typically the carried-over
    //! state):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use crabdance::workflow::ContinueAsNewOptions;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! // Diverges: `continue_as_new` never returns to the current run.
    //! ctx.continue_as_new("checkout", None, ContinueAsNewOptions::default())
    //!     .await
    //! # }
    //! ```
    //!
    //! Because the workflow re-executes from history on every replay, keep the *whole*
    //! body deterministic — that constraint governs everything above and is the subject
    //! of the next page, [`determinism`](crate::guide::determinism).
}

pub mod activities {
    //! # Writing activities
    //!
    //! An activity is where the real world happens: HTTP calls, database writes, file
    //! I/O, sending email. Unlike workflows, activity code has *no* determinism
    //! constraint — use threads, random numbers, the clock, whatever you like. The
    //! trade-off is that an activity can fail and be retried, possibly on a different
    //! worker, so it should be **idempotent** (see [`patterns::idempotency`](crate::guide::patterns::idempotency)).
    //!
    //! An activity is an `async fn` annotated with `#[activity]`. Its first argument is
    //! an [`ActivityContext`](crate::activity::ActivityContext); the rest is the input.
    //! As with workflows, arguments and the return value cross the wire through the
    //! **DataConverter**, so they must be `serde::Serialize` + `Deserialize`:
    //!
    //! ```ignore
    //! use crabdance::prelude::*;
    //! use serde::{Deserialize, Serialize};
    //!
    //! #[derive(Serialize, Deserialize)]
    //! struct Charge { order_id: String, amount_cents: u64, idempotency_key: String }
    //!
    //! #[activity(name = "charge_card")]
    //! async fn charge_card(_ctx: &ActivityContext, charge: Charge) -> Result<String, ActivityError> {
    //!     // ... call your payment provider, keyed by charge.idempotency_key ...
    //!     Ok("ch_abc123".to_string())
    //! }
    //! ```
    //!
    //! `ignore`-fenced because macros can't expand here; the compiled equivalent lives
    //! in `crabdance/tests/readme_macro_worker.rs`.
    //!
    //! ## Options and retries
    //!
    //! The *caller* (the workflow) decides an activity's timeouts and retry policy via
    //! [`ActivityOptions`](crate::core::ActivityOptions). The timeouts are worth
    //! learning:
    //!
    //! - `start_to_close_timeout` — the maximum time a single attempt may run once a
    //!   worker picks it up. Almost always set this.
    //! - `schedule_to_start_timeout` — the maximum time the task may sit in the queue
    //!   waiting for a free worker.
    //! - `schedule_to_close_timeout` — the end-to-end budget across *all* attempts.
    //! - `heartbeat_timeout` — the maximum gap allowed between heartbeats (see below).
    //!
    //! [`RetryPolicy`](crate::core::RetryPolicy) controls retries. Its fields:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # fn demo() {
    //! let opts = ActivityOptions {
    //!     start_to_close_timeout: Duration::from_secs(30),
    //!     schedule_to_start_timeout: Duration::from_secs(60),
    //!     heartbeat_timeout: Duration::from_secs(10),
    //!     retry_policy: Some(RetryPolicy {
    //!         initial_interval: Duration::from_secs(1),
    //!         backoff_coefficient: 2.0,             // each retry waits 2x longer
    //!         maximum_interval: Duration::from_secs(60),
    //!         maximum_attempts: 5,                  // 0 = unlimited
    //!         // A failure whose reason matches one of these is never retried.
    //!         non_retryable_error_types: vec!["CardDeclined".to_string()],
    //!         expiration_interval: Duration::from_secs(0),
    //!     }),
    //!     ..Default::default()
    //! };
    //! # let _ = opts;
    //! # }
    //! ```
    //!
    //! See [`error_handling`](crate::guide::error_handling) for how an activity marks a failure retryable or fatal.
    //!
    //! ## Heartbeats
    //!
    //! A long-running activity should periodically call
    //! [`record_heartbeat`](crate::activity::ActivityContext::record_heartbeat) to prove
    //! it is still alive. If it goes silent for longer than `heartbeat_timeout`, Cadence
    //! considers the attempt dead and retries it. Heartbeat *details* double as a
    //! checkpoint: the details from the last heartbeat of the previous attempt are
    //! available to the next attempt via
    //! [`get_heartbeat_details`](crate::activity::ActivityContext::get_heartbeat_details),
    //! so a retried activity can resume where it left off instead of restarting:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: ActivityContext) -> Result<(), ActivityError> {
    //! // Resume from the last checkpoint if this is a retry.
    //! let mut start: u32 = match ctx.get_heartbeat_details() {
    //!     Some(bytes) => serde_json::from_slice(bytes).unwrap_or(0),
    //!     None => 0,
    //! };
    //!
    //! while start < 100 {
    //!     // ... process chunk `start` ...
    //!     let checkpoint = serde_json::to_vec(&start).unwrap();
    //!     ctx.record_heartbeat(Some(&checkpoint));
    //!     start += 1;
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ## Cancellation and worker shutdown
    //!
    //! A heartbeating activity also learns when it should stop early. Cancellation of
    //! the workflow (or of the activity specifically) surfaces through
    //! [`is_cancelled`](crate::activity::ActivityContext::is_cancelled). Separately,
    //! when the *worker process itself* is shutting down,
    //! [`worker_stopping`](crate::activity::ActivityContext::worker_stopping) resolves —
    //! `select!` on it to wind down before the worker forcibly aborts you:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: ActivityContext) -> Result<(), ActivityError> {
    //! for chunk in 0..100u32 {
    //!     if ctx.is_cancelled() {
    //!         return Err(ActivityError::cancelled());
    //!     }
    //!     // Bare tokio::select! is fine here: activities run on the real tokio
    //!     // runtime, not the deterministic dispatcher — the workflow_select!
    //!     // rule applies to workflow code only.
    //!     tokio::select! {
    //!         _ = ctx.worker_stopping() => {
    //!             // Worker is shutting down: checkpoint and bail so a retry resumes.
    //!             let checkpoint = serde_json::to_vec(&chunk).unwrap();
    //!             ctx.record_heartbeat(Some(&checkpoint));
    //!             return Err(ActivityError::cancelled());
    //!         }
    //!         _ = async { /* one unit of real work */ } => {}
    //!     }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ## Injecting resources (DB / HTTP pools)
    //!
    //! Activities usually need shared infrastructure — a database connection pool, an
    //! HTTP client, configuration. Rather than reaching for globals, register those on
    //! the worker and let each activity receive a typed handle. With the macros, add a
    //! guard argument implementing [`FromResources`](crate::core::FromResources) between
    //! the context and the input; the SDK resolves it before your body runs:
    //!
    //! ```ignore
    //! # // Runnable, compiled version: crabdance/tests/readme_macro_worker.rs
    //! #[activity(name = "send_email")]
    //! async fn send_email(
    //!     _ctx: &ActivityContext,
    //!     pool: DbPool,          // injected from the worker's resources
    //!     input: EmailRequest,   // decoded from the payload
    //! ) -> Result<(), ActivityError> {
    //!     // ... use `pool` ...
    //!     Ok(())
    //! }
    //! ```
    //!
    //! Without the macros, reach into the context yourself with
    //! [`ActivityContext::resources::<T>()`](crate::activity::ActivityContext::resources),
    //! which returns `Option<&T>` for the type you registered on the worker.
}

pub mod determinism {
    //! # Determinism: the one rule that matters
    //!
    //! This is the most important page in the guide. Read it before you write anything
    //! non-trivial.
    //!
    //! ## Why replay exists
    //!
    //! Cadence does not snapshot your workflow's memory. Instead, it records a
    //! **history** of events — "activity X scheduled", "activity X returned these
    //! bytes", "timer fired", "signal Y received". To reconstruct a workflow's state
    //! (after a crash, a redeploy, or simply because the last worker's cache expired),
    //! Cadence **replays** your workflow function from the beginning, feeding it those
    //! recorded results instead of running the real operations again. When replay
    //! reaches the point where live history ends, execution continues for real.
    //!
    //! For this to work, replaying your code must produce the **identical sequence of
    //! commands** every time. Your workflow must be a *pure function of its inputs plus
    //! the recorded results*. That is **Determinism**, and a violation is a
    //! non-determinism error that fails the decision task.
    //!
    //! > In this client the deterministic dispatcher — not the tokio scheduler — drives
    //! > every `await` in creation order. That is what makes idiomatic `async`/`await`
    //! > safe here; it is also why the escape hatches below exist instead of you
    //! > reaching for the standard library.
    //!
    //! ## What is forbidden in workflow code
    //!
    //! Anything whose result or ordering is decided *outside* the recorded history:
    //!
    //! - **Wall-clock time**: `std::time::SystemTime::now()`, `Instant::now()`. Two
    //!   replays would see different times. Use [`ctx.now()`](crate::workflow::WorkflowContext::now).
    //! - **Randomness**: `rand`, a random UUID. Use
    //!   [`ctx.side_effect(...)`](crate::workflow::WorkflowContext::side_effect).
    //! - **Background tasks and real sleeps**: `tokio::spawn`, `tokio::time::sleep`,
    //!   `std::thread`. Use the dispatcher-driven equivalents — spawn via the workflow
    //!   API, and sleep with [`ctx.sleep`](crate::workflow::WorkflowContext::sleep) (see
    //!   [`timers`](crate::guide::timers)).
    //! - **Direct I/O**: network, disk, DB. That is exactly what activities are for.
    //! - **Unordered iteration**: iterating a `HashMap` visits keys in a random order
    //!   that can differ between replays. Sort first, or use an ordered collection.
    //! - **Bare `tokio::select!`**: it picks the branch it starts polling from *at
    //!   random*, so when two branches are ready at once the original run and a
    //!   replay can pick different winners — silently. Use
    //!   [`workflow_select!`](crate::workflow::workflow_select), which fixes branch
    //!   priority top-to-bottom (see
    //!   [`selecting_and_waiting`](crate::guide::selecting_and_waiting)).
    //!
    //! A useful test: if you deleted your process's memory and re-ran the function with
    //! only the history to go on, would it make the same decisions? If any line would
    //! not, it needs an escape hatch.
    //!
    //! ## Escape hatch 1: `side_effect`
    //!
    //! When you genuinely need a non-deterministic value — a UUID, a snapshot of an
    //! external counter — compute it *once* inside
    //! [`side_effect`](crate::workflow::WorkflowContext::side_effect). The closure runs
    //! only on the first execution; its result is recorded in history and *replayed*
    //! thereafter, so every replay observes the same value:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! // Correct: the UUID is generated once and pinned into history.
    //! let request_id: String = ctx.side_effect(|| uuid::Uuid::new_v4().to_string()).await;
    //! let _ = request_id;
    //! # Ok(()) }
    //! ```
    //!
    //! (For a value that may legitimately change across a workflow's life, see
    //! [`mutable_side_effect`](crate::workflow::WorkflowContext::mutable_side_effect).)
    //!
    //! ## Escape hatch 2: `ctx.now()`
    //!
    //! [`ctx.now()`](crate::workflow::WorkflowContext::now) is the workflow's
    //! deterministic clock. It returns a `chrono::DateTime<Utc>` derived from history,
    //! so it reads the same value on every replay:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let started_at = ctx.now();   // deterministic; NOT SystemTime::now()
    //! let _ = started_at;
    //! # Ok(()) }
    //! ```
    //!
    //! ## Escape hatch 3: `get_version` for evolving code
    //!
    //! There is a subtler way to break determinism: **changing the workflow code**
    //! while executions started by the old code are still running. When the new code
    //! replays that old history, its commands no longer match. Guard incompatible
    //! changes with [`get_version`](crate::workflow::WorkflowContext::get_version). It
    //! returns a recorded version number so a single deployment can run both the old
    //! path (for in-flight histories) and the new path (for fresh ones):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use crabdance::workflow::DEFAULT_VERSION;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let opts = ActivityOptions::default();
    //! let version = ctx.get_version("use-fraud-check", DEFAULT_VERSION, 1);
    //! if version == DEFAULT_VERSION {
    //!     // Old histories: the fraud check did not exist yet.
    //!     ctx.execute_activity("charge_card", None, opts).await?;
    //! } else {
    //!     // New histories: run the added step.
    //!     ctx.execute_activity("fraud_check", None, opts.clone()).await?;
    //!     ctx.execute_activity("charge_card", None, opts).await?;
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ## Detecting leaks before production
    //!
    //! [`ctx.is_replaying()`](crate::workflow::WorkflowContext::is_replaying) lets you
    //! suppress non-replay-safe side effects like external logging. And the
    //! [`Replayer`/shadow worker](crate::worker) replays real production histories
    //! against your current code to catch a non-determinism regression *before* you
    //! deploy it — the recommended safety net for any workflow change.
}

pub mod signals_and_queries {
    //! # Signals and queries
    //!
    //! A workflow is not a closed box. **Signals** push external events *into* a running
    //! workflow; **queries** read live state *out* of one without disturbing it.
    //!
    //! ## Receiving signals
    //!
    //! A signal is a named, one-way message delivered by a client (or another
    //! workflow). Inside the workflow, open the named channel with
    //! [`get_signal_channel`](crate::workflow::WorkflowContext::get_signal_channel) and
    //! `await` its `recv`. Awaiting durably blocks — the workflow can sit here for days,
    //! surviving worker restarts, until the signal arrives:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let mut approvals = ctx.get_signal_channel("approved");
    //! if let Some(payload) = approvals.recv().await {
    //!     let approver: String = serde_json::from_slice(&payload).unwrap();
    //!     let _ = approver;
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! A client delivers that signal with `Client::signal_workflow(workflow_id, run_id,
    //! "approved", payload)`.
    //!
    //! ## Exposing state with queries
    //!
    //! A query is a synchronous, read-only call answered from the workflow's current
    //! in-memory state. Register a handler with
    //! [`set_query_handler`](crate::workflow::WorkflowContext::set_query_handler); it
    //! receives the (encoded) query args and returns either an encoded result or a
    //! failure reason. Register it early so it is live for the whole run:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use std::sync::{Arc, Mutex};
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let status = Arc::new(Mutex::new("pending".to_string()));
    //!
    //! // The handler closes over shared state the workflow updates as it runs.
    //! let status_for_query = status.clone();
    //! ctx.set_query_handler("get_status", move |_args| {
    //!     let current = status_for_query.lock().unwrap().clone();
    //!     Ok(serde_json::to_vec(&current).unwrap())
    //! });
    //!
    //! *status.lock().unwrap() = "charging".to_string();
    //! # Ok(()) }
    //! ```
    //!
    //! A client reads it back with `Client::query_workflow(workflow_id, run_id,
    //! "get_status", None)`. A query handler must be side-effect-free and deterministic
    //! — it runs during replay too.
    //!
    //! ## Racing a signal against a timer
    //!
    //! The most common signal pattern is "wait for approval, but give up after a
    //! deadline". Because both a signal `recv` and a durable
    //! [`ctx.sleep`](crate::workflow::WorkflowContext::sleep) are just futures, you race
    //! them with [`workflow_select!`](crate::workflow::workflow_select) (never bare
    //! `tokio::select!` — see [`selecting_and_waiting`](crate::guide::selecting_and_waiting)):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let mut approved = ctx.get_signal_channel("approved");
    //! let deadline = ctx.sleep(Duration::from_secs(24 * 60 * 60)); // 24h
    //!
    //! workflow_select! {
    //!     sig = approved.recv() => {
    //!         // Approval arrived first.
    //!         let _ = sig;
    //!     }
    //!     _ = deadline => {
    //!         // 24 hours elapsed with no approval; take the timeout path.
    //!     }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! This exact shape drives the payment-confirmation and onboarding-reminder
    //! integration tests. See [`timers`](crate::guide::timers) for more on the durable timer half of the
    //! race, and [`patterns::long_running_timers`](crate::guide::patterns::long_running_timers) for the long-horizon version.
    //!
    //! When what you are waiting for is *state* rather than an event — "signals have
    //! pushed the approval count to two" — skip the channel bookkeeping and park on the
    //! condition itself with
    //! [`ctx.await_condition`](crate::workflow::WorkflowContext::await_condition); see
    //! [`selecting_and_waiting`](crate::guide::selecting_and_waiting).
}

pub mod timers {
    //! # Durable timers
    //!
    //! Workflows routinely need to wait — 30 seconds for a confirmation, 24 hours for a
    //! reminder, 30 days for a trial to expire. A workflow timer is **durable**: it is a
    //! server-side event, not an in-process sleep, so the workflow can be evicted from
    //! memory or the worker can restart and the timer still fires on schedule.
    //!
    //! ## Never use `tokio::time::sleep`
    //!
    //! [`ctx.sleep`](crate::workflow::WorkflowContext::sleep) is the *only* correct way
    //! to delay in workflow code. `tokio::time::sleep` and `std::thread::sleep` are
    //! wall-clock waits that break determinism (see [`determinism`](crate::guide::determinism)) and do not survive
    //! a restart. `ctx.sleep` returns a future that resolves when the durable timer
    //! fires:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! ctx.sleep(Duration::from_secs(60 * 60 * 24)).await; // sleep one day, durably
    //! # Ok(()) }
    //! ```
    //!
    //! ## Cancellable timers
    //!
    //! `sleep` is fire-and-forget. When you need to cancel a pending wait — because
    //! something else happened first — use
    //! [`new_timer`](crate::workflow::WorkflowContext::new_timer), which returns a
    //! [`CancellableTimer`](crate::workflow::CancellableTimer). Take a cancel handle
    //! *before* awaiting (awaiting consumes the timer), and call it from another branch
    //! or task:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let timer = ctx.new_timer(Duration::from_secs(300));
    //! let handle = timer.cancel_handle();
    //!
    //! // ... elsewhere, when the work finishes early:
    //! handle.cancel();
    //!
    //! match timer.await {
    //!     Ok(()) => { /* timer fired */ }
    //!     Err(_cancelled) => { /* cancelled before it fired */ }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ## Racing a timer against a signal
    //!
    //! Most timers exist to bound a wait for something else. Race a durable
    //! `ctx.sleep` against a signal `recv` with
    //! [`workflow_select!`](crate::workflow::workflow_select) — the timeout idiom
    //! from [`signals_and_queries`](crate::guide::signals_and_queries):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let mut reminder_ack = ctx.get_signal_channel("acknowledged");
    //! let wait = ctx.sleep(Duration::from_secs(3 * 24 * 60 * 60)); // 3 days
    //!
    //! workflow_select! {
    //!     _ = reminder_ack.recv() => { /* user acknowledged in time */ }
    //!     _ = wait => {
    //!         // 3 days passed: send a follow-up reminder.
    //!     }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! To bound a wait on workflow *state* instead of a single signal, use
    //! [`ctx.await_condition_with_timeout`](crate::workflow::WorkflowContext::await_condition_with_timeout),
    //! which manages the deadline timer for you (and cancels it when the condition
    //! wins) — see [`selecting_and_waiting`](crate::guide::selecting_and_waiting).
    //!
    //! ## Very long or periodic waits
    //!
    //! For unbounded loops (a monthly renewal, a daily job) do not loop `ctx.sleep`
    //! forever — that grows history without bound. Sleep once per period and then
    //! [`continue_as_new`](crate::workflow::WorkflowContext::continue_as_new) to start a
    //! fresh run with an empty history (see [`workflows`](crate::guide::workflows) and
    //! [`patterns::long_running_timers`](crate::guide::patterns::long_running_timers)). The runnable example is
    //! `cargo run -p crabdance_examples --bin long_running_timers`.
}

pub mod selecting_and_waiting {
    //! # Selecting and waiting on conditions
    //!
    //! Two primitives cover "wait for whichever happens first" and "wait until my
    //! state says so": [`workflow_select!`](crate::workflow::workflow_select) (Go's
    //! `Selector`) and
    //! [`ctx.await_condition`](crate::workflow::WorkflowContext::await_condition)
    //! (Go's `Await`). Both are deterministic-dispatcher-aware; their standard-library
    //! lookalikes are not.
    //!
    //! ## `workflow_select!`: the only select for workflow code
    //!
    //! Bare `tokio::select!` picks the branch it starts polling from **at random**.
    //! When two branches are ready in the same scheduler pass — routine during
    //! replay, where recorded results resolve many futures at once — the original
    //! execution and a replay can pick different winners, silently corrupting the
    //! run. `workflow_select!` is `tokio::select!` with `biased;` forced: branch
    //! priority is fixed top-to-bottom, so the winner is a pure function of workflow
    //! state. The syntax is otherwise exactly tokio's (patterns, `if` guards,
    //! `else`); writing `biased;` yourself is a compile error.
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! # let opts = ActivityOptions::default();
    //! let mut approved = ctx.get_signal_channel("approved");
    //! let charge = ctx.execute_activity("charge_card", None, opts);
    //! let deadline = ctx.sleep(Duration::from_secs(3600));
    //!
    //! workflow_select! {
    //!     _ = approved.recv() => { /* signal first */ }
    //!     r = charge => { let _ = r?; /* activity first */ }
    //!     _ = deadline => { /* timed out */ }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! A trailing `default => expr` arm makes the select non-blocking (Go's
    //! `Selector.AddDefault`): it is taken exactly when no earlier branch is ready at
    //! the first poll. It must be the last arm and cannot be combined with `else`.
    //! One quirk to know, same as Go: a *fresh* activity future submits its schedule
    //! decision on its first poll, so a default-armed select over it both schedules
    //! the activity and takes the default branch.
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let mut orders = ctx.get_signal_channel("orders");
    //! workflow_select! {
    //!     Some(order) = orders.recv() => { let _ = order; /* drain one */ }
    //!     default => { /* nothing queued right now */ }
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! **Losers are not cancelled by losing.** Dropping a future never talks to the
    //! server, so a losing branch's operation keeps running server-side. Races that
    //! must reclaim their losers wrap the select in
    //! [`ctx.scoped(...)`](crate::workflow::WorkflowContext::scoped) — see
    //! [`workflows`](crate::guide::workflows) — which cancels leftovers on every exit
    //! path.
    //!
    //! ## `await_condition`: park until your state says go
    //!
    //! When the thing you are waiting for is a *predicate over workflow state* —
    //! "two approvals arrived", "the batch is full" — racing channels by hand adds
    //! bookkeeping for nothing. Park on the condition itself:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use std::sync::{Arc, Mutex};
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! let approvals = Arc::new(Mutex::new(0u32));
    //!
    //! // A signal-handler task mutates the shared state...
    //! let mut approve = ctx.get_signal_channel("approve");
    //! let count = approvals.clone();
    //! ctx.spawn(async move {
    //!     while approve.recv().await.is_some() {
    //!         *count.lock().unwrap() += 1;
    //!     }
    //! });
    //!
    //! // ...and the main path parks until the predicate holds. Note the double
    //! // await: the method builds the future, `.await` drives it.
    //! let needed = approvals.clone();
    //! ctx.await_condition(move || *needed.lock().unwrap() >= 2).await?;
    //! # Ok(()) }
    //! ```
    //!
    //! There is nothing to wake or notify: the dispatcher re-evaluates parked
    //! predicates whenever the workflow would otherwise be fully blocked. Do **not**
    //! hand-roll this with a `poll_fn` returning `Pending` — under the deterministic
    //! dispatcher nothing would ever re-poll it, and the workflow stalls forever.
    //!
    //! The future resolves `Err(cancelled)` if the calling context's cancellation
    //! scope is cancelled, so a cancelled workflow is never wedged behind a predicate
    //! that can no longer become true — handle it like any other cancelled error (see
    //! [`workflows`](crate::guide::workflows)).
    //!
    //! **Predicates must be pure and deterministic.** They may be re-evaluated at any
    //! dispatcher-chosen point, any number of times, live and during replay: no
    //! side effects, no wall clock, no RNG, no I/O — read workflow-local state only.
    //!
    //! To bound the wait, use
    //! [`ctx.await_condition_with_timeout`](crate::workflow::WorkflowContext::await_condition_with_timeout):
    //! `Ok(true)` means the condition was met, `Ok(false)` means the timeout elapsed,
    //! `Err` means the scope was cancelled. It is backed by a real durable timer that
    //! is cancelled automatically when the condition wins.
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use std::sync::{Arc, Mutex};
    //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
    //! # let approvals = Arc::new(Mutex::new(0u32));
    //! # let needed = approvals.clone();
    //! let approved = ctx
    //!     .await_condition_with_timeout(Duration::from_secs(24 * 3600), move || {
    //!         *needed.lock().unwrap() >= 2
    //!     })
    //!     .await?;
    //! if !approved {
    //!     // 24h elapsed with fewer than two approvals: take the timeout path.
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! ## Enforcing the select rule mechanically
    //!
    //! Add this to a `clippy.toml` next to your workflow crate's `Cargo.toml`:
    //!
    //! ```toml
    //! disallowed-methods = [
    //!     { path = "tokio::macros::support::thread_rng_n", reason = "this is an unbiased (randomized) tokio::select!, which silently breaks workflow replay determinism; use crabdance_workflow::workflow_select! in workflow code" },
    //! ]
    //! ```
    //!
    //! `thread_rng_n` is the RNG hook that only an *unbiased* `tokio::select!`
    //! expands, so the lint flags exactly the dangerous selects while
    //! `workflow_select!` (always biased) stays clean. Two caveats: the path is a
    //! tokio implementation detail, so re-check the lint still fires after major
    //! tokio upgrades; and clippy honors only crate-level
    //! `#![allow(clippy::disallowed_methods)]` around macro expansions, which is how
    //! a mixed crate with legitimate randomized selects (activities, plain servers)
    //! opts out. (Disallowing the `tokio::select` *macro* instead would also flag
    //! every `workflow_select!` call site — clippy pierces macro expansions.)
}

pub mod testing {
    //! # Testing workflows
    //!
    //! You can unit-test workflow *logic* without a Cadence server.
    //! [`WorkflowTestEnv`](crate::testsuite::WorkflowTestEnv) drives the **real**
    //! [`WorkflowContext`](crate::workflow::WorkflowContext) and dispatcher in-process:
    //! it mocks activities, auto-fires timers on a virtual clock, and delivers signals,
    //! so a test that would take real days runs in microseconds — and it exercises the
    //! very code you deploy, not a stand-in.
    //!
    //! The flow is: construct the env, declare how activities should behave, `execute`
    //! the workflow body, then assert on the [`TestRunResult`](crate::testsuite::TestRunResult).
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use crabdance::testsuite::WorkflowTestEnv;
    //! # fn demo() {
    //! let mut env = WorkflowTestEnv::new();
    //!
    //! // Mock the `charge_card` activity: return a charge id, expect exactly one call.
    //! env.on_activity_call("charge_card")
    //!     .returns(crabdance::serde_json::to_vec(&"ch_abc123").unwrap())
    //!     .once();
    //!
    //! // Drive the workflow body against the real context.
    //! let run = env.execute(|ctx: WorkflowContext| async move {
    //!     let opts = ActivityOptions {
    //!         start_to_close_timeout: Duration::from_secs(30),
    //!         ..Default::default()
    //!     };
    //!     let charge = ctx.execute_activity("charge_card", None, opts).await?;
    //!     Ok(charge)
    //! });
    //!
    //! // Assert: the mock's `.once()` cardinality held, and the output is what we expect.
    //! run.assert_expectations();
    //! let charge: String = crabdance::serde_json::from_slice(&run.unwrap_output()).unwrap();
    //! assert_eq!(charge, "ch_abc123");
    //! # }
    //! ```
    //!
    //! The builder returned by
    //! [`on_activity_call`](crate::testsuite::WorkflowTestEnv::on_activity_call) is
    //! fluent: `.with_args(json)` to match specific inputs, `.returns(bytes)` /
    //! `.errors(reason)` / `.runs(closure)` for the behavior, `.after(duration)` to
    //! delay a result on the virtual clock, and `.once()` / `.times(n)` for
    //! cardinality checked by
    //! [`assert_expectations`](crate::testsuite::TestRunResult::assert_expectations).
    //! You can also
    //! [`signal`](crate::testsuite::WorkflowTestEnv::signal) the workflow before a run,
    //! seed a [`set_version`](crate::testsuite::WorkflowTestEnv::set_version), and
    //! [`query_workflow`](crate::testsuite::TestRunResult::query_workflow) the final
    //! state.
    //!
    //! `WorkflowTestEnv` is for fast, deterministic *unit* tests. The runnable examples
    //! in `crabdance_examples` deliberately use a real server instead, to demonstrate
    //! the true end-to-end path; the integration tests under `crabdance/tests/` show
    //! that style.
}

pub mod error_handling {
    //! # Error handling
    //!
    //! There are three error types, one per layer, and they mean different things.
    //!
    //! ## Activity failures: [`ActivityError`](crate::prelude::ActivityError)
    //!
    //! An activity body returns
    //! [`ActivityError`](crate::prelude::ActivityError)(crate::worker::registry::ActivityError) (re-exported in the
    //! prelude). The crucial distinction is **retryable vs non-retryable**: a transient
    //! problem (a gateway timeout) should be retried; a permanent one (a declined card)
    //! should not, no matter how many attempts remain:
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # fn charge(card_ok: bool, gateway_up: bool) -> Result<(), ActivityError> {
    //! if !card_ok {
    //!     // Permanent: fail fast, do not burn retries.
    //!     return Err(ActivityError::non_retryable("card declined"));
    //! }
    //! if !gateway_up {
    //!     // Transient: let the RetryPolicy try again.
    //!     return Err(ActivityError::retryable("payment gateway timeout"));
    //! }
    //! # let _ = ActivityError::execution_failed("unused");
    //! Ok(())
    //! # }
    //! ```
    //!
    //! Use [`execution_failed`](crate::worker::registry::ActivityError::execution_failed)
    //! for a plain message and
    //! [`execution_failed_error`](crate::worker::registry::ActivityError::execution_failed_error)
    //! to wrap a typed `std::error::Error` (e.g. `serde_json::from_slice(..)?`
    //! failures). There is a second, declarative lever: a failure whose reason matches
    //! [`RetryPolicy::non_retryable_error_types`](crate::core::RetryPolicy) (set by the
    //! calling workflow) is never retried even if it was raised as retryable.
    //!
    //! ## Workflow failures: [`WorkflowError`](crate::prelude::WorkflowError)
    //!
    //! A workflow body returns
    //! [`WorkflowError`](crate::prelude::WorkflowError)(crate::worker::registry::WorkflowError). When an awaited
    //! activity fails terminally, that surfaces to the workflow as a `WorkflowError`
    //! you can inspect or bubble up with `?`. Construct your own with
    //! [`execution_failed`](crate::worker::registry::WorkflowError::execution_failed) or
    //! [`message`](crate::worker::registry::WorkflowError::message):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # fn validate(total_cents: i64) -> Result<(), WorkflowError> {
    //! if total_cents < 0 {
    //!     return Err(WorkflowError::execution_failed("order total was negative"));
    //! }
    //! Ok(())
    //! # }
    //! ```
    //!
    //! Not every non-`Ok` result is a *failure*: cancellation and `continue_as_new`
    //! travel as `WorkflowError` variants but are control-flow outcomes, not bugs — see
    //! [`is_cancelled`](crate::worker::registry::WorkflowError::is_cancelled) and
    //! [`is_continue_as_new`](crate::worker::registry::WorkflowError::is_continue_as_new).
    //!
    //! ## Client failures: [`CadenceError`](crate::core::CadenceError)
    //!
    //! Client-side calls return [`CadenceError`](crate::core::CadenceError)(crate::core::CadenceError). Its
    //! variants let you react to specific conditions — most usefully, that a workflow
    //! is *already running* under a Workflow ID (the happy path for idempotent starts,
    //! see [`patterns::idempotency`](crate::guide::patterns::idempotency)):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use crabdance::core::is_workflow_execution_already_started_error;
    //! # async fn demo(client: &WorkflowClient, opts: StartWorkflowOptions) -> Result<(), CadenceError> {
    //! match client.start_workflow(opts, "checkout", None).await {
    //!     Ok(execution) => { let _ = execution; }
    //!     Err(e) if is_workflow_execution_already_started_error(&e) => {
    //!         // Already running under this Workflow ID — treat the start as a no-op.
    //!     }
    //!     Err(e) => return Err(e),
    //! }
    //! # Ok(()) }
    //! ```
    //!
    //! Other variants worth knowing: `CadenceError::Custom` (an application error a
    //! peer raised), `CadenceError::Timeout`, `CadenceError::Canceled`,
    //! `CadenceError::Terminated`, and the typed `CadenceError::Server(..)` conditions
    //! (entity-not-exists, service-busy, ...). Matcher helpers such as
    //! [`is_timeout_error`](crate::core::is_timeout_error) and
    //! [`is_canceled_error`](crate::core::is_canceled_error) live alongside the one used
    //! above.
}

pub mod no_macros {
    //! # Authoring without the macros
    //!
    //! `#[workflow]` and `#[activity]` are conveniences. They desugar to
    //! implementations of the [`Workflow`](crate::worker::registry::Workflow) and
    //! [`Activity`](crate::worker::registry::Activity) traits, which you can write by
    //! hand. Because the manual form does *not* depend on the crate-path resolution the
    //! macros need, it also compiles inside this crate's own doctests — which is why
    //! this page's examples run.
    //!
    //! The shape to know is the boxed future: a trait method cannot be `async fn`, so
    //! each `execute` returns `Pin<Box<dyn Future<...> + Send>>` and wraps its body in
    //! `Box::pin(async move { ... })`. The implementing type must be `Clone` (the
    //! registry clones it per task).
    //!
    //! ## A workflow
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! use std::future::Future;
    //! use std::pin::Pin;
    //!
    //! #[derive(Clone)]
    //! struct GreetingWorkflow;
    //!
    //! impl Workflow for GreetingWorkflow {
    //!     fn execute(
    //!         &self,
    //!         ctx: WorkflowContext,
    //!         input: Option<Vec<u8>>,
    //!     ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
    //!         Box::pin(async move {
    //!             let opts = ActivityOptions {
    //!                 start_to_close_timeout: Duration::from_secs(30),
    //!                 ..Default::default()
    //!             };
    //!             let out = ctx.execute_activity("greet", input, opts).await?;
    //!             Ok(out)
    //!         })
    //!     }
    //! }
    //! ```
    //!
    //! ## An activity
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! use std::future::Future;
    //! use std::pin::Pin;
    //!
    //! #[derive(Clone)]
    //! struct GreetActivity;
    //!
    //! impl Activity for GreetActivity {
    //!     fn execute(
    //!         &self,
    //!         _ctx: &ActivityContext,
    //!         input: Option<Vec<u8>>,
    //!     ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ActivityError>> + Send>> {
    //!         Box::pin(async move {
    //!             let name: String = serde_json::from_slice(&input.unwrap_or_default())
    //!                 .map_err(ActivityError::execution_failed_error)?;
    //!             serde_json::to_vec(&format!("Hello, {name}!"))
    //!                 .map_err(ActivityError::execution_failed_error)
    //!         })
    //!     }
    //! }
    //! ```
    //!
    //! ## Registering them
    //!
    //! Either style registers the same way — by name, into a
    //! [`WorkflowRegistry`](crate::worker::registry::WorkflowRegistry):
    //!
    //! ```no_run
    //! # use crabdance::prelude::*;
    //! # use std::future::Future;
    //! # use std::pin::Pin;
    //! # #[derive(Clone)] struct GreetingWorkflow;
    //! # impl Workflow for GreetingWorkflow {
    //! #     fn execute(&self, _ctx: WorkflowContext, _input: Option<Vec<u8>>)
    //! #       -> Pin<Box<dyn Future<Output = Result<Vec<u8>, WorkflowError>> + Send>> {
    //! #         Box::pin(async move { Ok(Vec::new()) })
    //! #     }
    //! # }
    //! let registry = WorkflowRegistry::new();
    //! registry.register_workflow("GreetingWorkflow", Box::new(GreetingWorkflow));
    //! ```
    //!
    //! When would you hand-write this? When you need dynamic registration (names known
    //! only at runtime), or a generic implementation the attribute macro cannot express
    //! (one type serving many workflow names). For everything else, prefer the macros —
    //! they eliminate the boxing and the `serde` boilerplate. The full trait-based
    //! worker is `crabdance/examples/quick_start.rs`.
}

pub mod patterns {
    //! End-to-end recipes. Each maps to a runnable program in the `crabdance_examples`
    //! crate.

    pub mod idempotency {
        //! # Idempotency: exactly-once effects on at-least-once retries
        //!
        //! Cadence guarantees your activities run *at least once* — a worker can crash
        //! after charging a card but before recording the result, and the activity will
        //! be retried. For effects that must not happen twice (charging a card, sending
        //! an email), you need idempotency. Think of it in **two layers**.
        //!
        //! ## Layer 1: an idempotent workflow *start*
        //!
        //! Derive the **Workflow ID** from business data — `order-1234`, not a random
        //! UUID — and pick a reuse policy. Two attempts to start "the checkout for order
        //! 1234" then collapse to a single execution instead of running twice:
        //!
        //! ```no_run
        //! # use crabdance::prelude::*;
        //! # async fn demo(client: &WorkflowClient) -> Result<(), Box<dyn std::error::Error>> {
        //! let options = StartWorkflowOptions {
        //!     id: format!("order-{}", 1234),                       // business-derived
        //!     task_list: "orders".to_string(),
        //!     workflow_id_reuse_policy: WorkflowIdReusePolicy::RejectDuplicate,
        //!     ..Default::default()
        //! };
        //! let _ = client.start_workflow(options, "checkout", None).await;
        //! # Ok(()) }
        //! ```
        //!
        //! A retried start then fails with an "already started" error you can treat as
        //! success — see [`error_handling`](crate::guide::error_handling).
        //!
        //! ## Layer 2: an idempotent external *call*
        //!
        //! Within the workflow, mint an opaque idempotency key **once** with
        //! [`side_effect`](crate::workflow::WorkflowContext::side_effect) — so it is
        //! recorded in history and identical on every replay — and pass it as input to
        //! the activity. The payment provider dedupes on that key, so any number of
        //! activity retries results in one charge:
        //!
        //! ```no_run
        //! # use crabdance::prelude::*;
        //! # async fn demo(ctx: WorkflowContext) -> Result<(), WorkflowError> {
        //! // Minted once, pinned into history, stable across retries AND replays.
        //! let idempotency_key: String =
        //!     ctx.side_effect(|| uuid::Uuid::new_v4().to_string()).await;
        //!
        //! let opts = ActivityOptions {
        //!     start_to_close_timeout: Duration::from_secs(30),
        //!     ..Default::default()
        //! };
        //! let args = serde_json::to_vec(&idempotency_key).unwrap();
        //! let _ = ctx.execute_activity("charge_card", Some(args), opts).await?;
        //! # Ok(()) }
        //! ```
        //!
        //! ## The anti-pattern to avoid
        //!
        //! Do **not** mint the key *inside* the activity (`let key = Uuid::new_v4()` in
        //! the activity body). The activity re-runs on every retry, so each attempt
        //! would generate a *different* key and the provider's dedup would never
        //! trigger — you would charge the card once per retry. The key must be created
        //! in the workflow, where `side_effect` freezes it into history, and handed
        //! *down* to the activity. Likewise, never use the Run ID as the key: it
        //! changes on every retry/reset.
        //!
        //! Runnable: `cargo run -p crabdance_examples --bin payment_idempotency`.
    }

    pub mod long_running_timers {
        //! # Long-running timers: reminders and deadlines
        //!
        //! Durable timers make "wait three days, then act unless the user acted first"
        //! trivial and reliable — the workflow can be evicted from memory the whole
        //! time and still wake on schedule. The core is a
        //! [`ctx.sleep`](crate::workflow::WorkflowContext::sleep) raced against a signal
        //! (see [`timers`](crate::guide::timers) and [`signals_and_queries`](crate::guide::signals_and_queries)):
        //!
        //! ```no_run
        //! # use crabdance::prelude::*;
        //! # async fn reminder(ctx: WorkflowContext) -> Result<(), WorkflowError> {
        //! let mut done = ctx.get_signal_channel("completed_onboarding");
        //! let opts = ActivityOptions {
        //!     start_to_close_timeout: Duration::from_secs(30),
        //!     ..Default::default()
        //! };
        //!
        //! workflow_select! {
        //!     _ = done.recv() => { /* user finished; no reminder needed */ }
        //!     _ = ctx.sleep(Duration::from_secs(3 * 24 * 60 * 60)) => {
        //!         // 3 days elapsed with no completion: nudge them.
        //!         ctx.execute_activity("send_reminder_email", None, opts).await?;
        //!     }
        //! }
        //! # Ok(()) }
        //! ```
        //!
        //! ## Unbounded or periodic waits
        //!
        //! For a recurring reminder ("nudge every 3 days until they finish") do not loop
        //! `ctx.sleep` inside one run — history would grow without bound. Do one period
        //! of work, then
        //! [`continue_as_new`](crate::workflow::WorkflowContext::continue_as_new) to
        //! start a fresh run (new Run ID, empty history) carrying the state you need:
        //!
        //! ```no_run
        //! # use crabdance::prelude::*;
        //! # use crabdance::workflow::ContinueAsNewOptions;
        //! # async fn reminder_loop(ctx: WorkflowContext, attempt: u32) -> Result<(), WorkflowError> {
        //! ctx.sleep(Duration::from_secs(3 * 24 * 60 * 60)).await;
        //! // ... send this period's reminder ...
        //! let next = serde_json::to_vec(&(attempt + 1)).unwrap();
        //! ctx.continue_as_new("reminder_loop", Some(next), ContinueAsNewOptions::default())
        //!     .await
        //! # }
        //! ```
        //!
        //! Runnable: `cargo run -p crabdance_examples --bin long_running_timers`.
    }

    pub mod saga {
        //! # The saga pattern: multi-step transactions with compensation
        //!
        //! A workflow that touches several external systems (reserve inventory, charge
        //! the card, book shipping) has no distributed database transaction to fall back
        //! on. You cannot *roll back* a completed external effect. Instead you
        //! **compensate**: for each step that succeeded, run an undo action, in
        //! **reverse order**, when a later step fails. Refunding a charge is a new
        //! forward action, not a rollback — that is the mental shift the saga pattern
        //! encodes.
        //!
        //! Track the compensations as you go, and on failure walk them backwards:
        //!
        //! ```no_run
        //! # use crabdance::prelude::*;
        //! # async fn checkout(ctx: WorkflowContext) -> Result<(), WorkflowError> {
        //! let opts = ActivityOptions {
        //!     start_to_close_timeout: Duration::from_secs(30),
        //!     ..Default::default()
        //! };
        //!
        //! // Each entry is the activity that undoes a step we completed.
        //! let mut compensations: Vec<&str> = Vec::new();
        //!
        //! ctx.execute_activity("reserve_inventory", None, opts.clone()).await?;
        //! compensations.push("release_inventory");
        //!
        //! if let Err(e) = ctx.execute_activity("charge_card", None, opts.clone()).await {
        //!     // A later step failed: compensate everything so far, in reverse.
        //!     for &undo in compensations.iter().rev() {
        //!         let _ = ctx.execute_activity(undo, None, opts.clone()).await;
        //!     }
        //!     return Err(e);
        //! }
        //! compensations.push("refund_card");
        //!
        //! // ... further steps, each pushing its own compensation ...
        //! # Ok(()) }
        //! ```
        //!
        //! Because the whole thing is a durable workflow, the compensation logic itself
        //! is crash-proof: a worker that dies mid-rollback resumes the rollback on
        //! replay. Make each compensating activity idempotent (see
        //! [`idempotency`](super::idempotency)) so a retried undo is safe.
        //!
        //! Runnable: `cargo run -p crabdance_examples --bin saga`.
    }
}
