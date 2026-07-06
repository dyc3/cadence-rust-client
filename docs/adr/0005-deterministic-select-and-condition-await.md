# Deterministic selection: bless biased select, add condition-await

Status: accepted — 2026-07-06 (design session for #65).

Go's `Selector` and `Await`/`AwaitWithTimeout` have no Rust equivalent, and issue #65
asked which shape should fill the gap. The design session found the premise half
obsolete: ADR 0001 already maps `Selector → tokio::select!`, the dispatcher's
creation-order polling makes racing futures safe (ids are drawn at call time,
decisions submitted at first poll, losers may stay pending or be dropped without
corrupting the decision stream), and the guide teaches `tokio::select!` today. What
is actually missing is **safety and one primitive**: bare `tokio::select!` picks its
poll-start branch at random, so when two branches are ready in the same pump pass —
routine during replay — original and replay can pick different winners, silently.
And Go's `Await(condition)` cannot be hand-rolled: a `poll_fn` that returns
`Pending` without a waker to register anywhere stalls forever under a dispatcher
that only re-polls woken tasks.

## Decision

**`workflow_select!`.** A macro in `crabdance_workflow` (re-exported via the
prelude) that expands to `tokio::select!` with `biased;` forced — branch priority
is fixed top-to-bottom, which restores replay determinism when several branches are
ready at once. Syntax is otherwise tokio's (patterns, `if` guards, `else`); a
user-written `biased;` fails to compile, which is correct — there is nothing to
configure. A trailing `default => expr` arm (must be last; incompatible with
`else`) expands to a final always-ready branch: under biased ordering it is taken
exactly when no earlier branch is ready at first poll, reproducing Go's
`AddDefault` non-blocking semantics. Implementation is a tt-muncher that scans for
the trailing `default` arm. Losing branches are **not** cancelled by losing (drop
never talks to the server, per ADR 0004); races that must reclaim losers wrap in
`ctx.scoped(...)`. One documented quirk: a fresh activity future's first poll
submits its schedule decision before returning `Pending`, so a default-armed select
over it both schedules the activity and takes the default branch — same as Go,
where scheduling happens at the `ExecuteActivity` call.

**`ctx.await_condition(pred)`.** Parks the workflow until a predicate over
workflow-local state returns true: `pred: FnMut() -> bool + Send`, returning
`impl Future<Output = Result<(), WorkflowError>>`. Predicates must be pure and
deterministic (no side effects, wall clock, or RNG); they may be re-evaluated at
any dispatcher-chosen point. Mechanism: the dispatcher re-arms parked condition
waiters at quiescence — when a pump pass would otherwise conclude all-blocked, it
wakes all condition waiters (evaluated in creation order) and pumps again,
converging when a wake-pass resolves no condition. This is Go's re-eval-per-yield
semantics at pass granularity, and it terminates because pure predicates cannot
oscillate without some other task running. A pending condition await resolves
`Err(cancelled)` when the calling context's scope is cancelled — pure local wiring
(a waiter on the #64 scope cancel gate; no server decision exists to cancel) —
so a cancelled workflow is never stuck behind a predicate that can no longer
become true.

**`ctx.await_condition_with_timeout(dur, pred)`.** Go's `(ok, err)` rendered in
Rust: `Result<bool, WorkflowError>` — `Ok(true)` condition met, `Ok(false)` timed
out, `Err` cancelled. Backed by a real cancellable timer that is cancelled when
the condition wins, so histories do not accumulate stray timer-fired events.

**Enforcement.** Three layers: (1) rustdoc + a guide section stating the rule, with
every guide/cookbook example migrated from `tokio::select! { biased; ... }` to
`workflow_select!`; (2) this repo's `clippy.toml` gains
`disallowed-macros = [tokio::select]` so our own workflow code cannot regress —
legitimate uses in worker/client crates carry `#[allow(clippy::disallowed_macros)]`;
(3) the guide shows users the same `clippy.toml` stanza for their workflow crates,
the only enforcement that reaches user code.

## Considered options

- **Selector object (Go's shape)**: rejected — adds no capability over biased
  select (Go itself resolves first-*registered*-ready, i.e. written order), and
  ADR 0001's idiomatic-parity rule already named it a non-goal.
- **Re-export `futures::select_biased!`**: rejected — demands `FusedFuture`
  (`.fuse()` on every branch), clunkier syntax, and diverges from the tokio syntax
  the guide already teaches.
- **Docs-only (no macro)**: rejected — one forgotten `biased;` is a silent replay
  bug caught only if the determinism gate happens to replay a reordered arrival.
- **`default` as documented idiom only** (`_ = ready(()) => ...` as last arm):
  rejected in favor of macro sugar — the idiom is correct but mysterious.
- **`await_condition` returning plain `()`**: rejected — forgetting to race it
  against `ctx.cancelled()` permanently wedges a cancelled workflow; Go returns
  `CanceledError` for the same reason.
- **Watch-style observable-state primitive instead of dispatcher re-arm**: rejected
  — precise wakes are not worth a new state-routing type; quiescence re-arm costs
  O(active conditions) per cycle.
- **Deferring `await_condition`**: rejected — HITL waits are the primitive's whole
  point (this is the HITL issue pair with #64), and the DIY alternative is a stall
  trap, not a workaround.

## Consequences

- The dispatcher grows a condition-waiter set and a quiescence re-arm loop; its
  termination argument (pure predicates, re-wake only after a productive pass) is
  a documented invariant, and predicate purity becomes an author obligation the
  rustdoc must state loudly.
- Required tests, per the issue's acceptance criteria: same select winner under
  reordered event arrival across replay; default-arm determinism; a parked
  `await_condition` resolving cancelled on scope cancel; the timeout variant's
  history showing the timer cancelled when the condition wins.
- Guide and cookbook examples change wholesale to `workflow_select!`; worker/client
  crates gain a handful of `#[allow(clippy::disallowed_macros)]` annotations.
- ADR 0001's mapping is refined, not reversed: `Selector → workflow_select!`
  (still `select!` underneath, not an object), `Await(condition) →
  ctx.await_condition` (the one place awaiting-a-future proved insufficient).
- The double-await call site (`ctx.await_condition(...).await?`) is accepted as
  the price of a name discoverable from Go/Temporal vocabulary.

## Amendments (implementation, 2026-07-06)

Two deliverables changed shape when they met reality; intent is unchanged.

**Lint vehicle: `disallowed-methods` on the unbiased-select RNG hook, not
`disallowed-macros` on `tokio::select`.** Clippy (as of 1.96) reports
disallowed macros *through* macro expansions and honors only crate-level
`#[allow]`s around them — so disallowing the `tokio::select` macro would flag
every `workflow_select!` call site too, and the escape hatch would be a
crate-level allow that disables the lint wholesale. Instead, `clippy.toml`
disallows the method `tokio::macros::support::thread_rng_n` — the RNG hook
that only an *unbiased* `tokio::select!` expands (`biased;` selects, and hence
`workflow_select!`, never call it). The lint thereby flags exactly the hazard
(a randomized select), and the guide teaches users the same stanza. Caveats:
the path is a tokio implementation detail (re-check on major tokio bumps, the
lint fails open if renamed), and non-workflow crates opt out crate-level
(`crabdance_worker` does).

**Replay engine: recorded results resolve one poll after the claim.** The
from-scratch re-execution model served a recorded result on the same first
poll that claimed the operation's schedule decision, so the first-listed ready
branch of a select won before its rival branches were ever polled — leaving
their recorded schedule decisions unclaimed (flagged as `MissingReplayDecision`
once their completions were also in history). The original live execution can
never produce that interleaving: no outcome precedes its own schedule decision,
so every racing branch polled and submitted before any result resolved. The
sink (and the local-activity marker path) now claims on the first poll, yields
once (self-wake), and consumes on the next, reproducing the original
interleaving; only the winning branch is re-polled, so only its consumption
advances the replay clock — also as the original.
