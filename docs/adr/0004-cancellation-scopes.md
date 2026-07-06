# Cancellation scopes: a context tree with single-object, explicit-cancel scopes

Status: accepted — 2026-07-06 (design session for #64).

Today cancellation is a single flat flag on the root `WorkflowContext`, per-operation
cancel is a manual opt-in handle, nothing propagates, and a cancelled workflow closes as
**Failed**. We are adding Go-parity cancellation (issue #64): a tree of cancellation
scopes rooted at the workflow, with disconnected scopes for cleanup work. ADR 0001's
idiomatic-parity rule applies — we match Go's *capabilities*, not its API.

## Decision

**Shape.** A scope is a child workflow context: `ctx.new_scope() -> CancelScope`, where
`CancelScope` is a thin `Clone` newtype (`Deref<Target = WorkflowContext>`) holding a
child context plus its node in the cancellation tree. Operations belong to whichever
scope's context created them. `ctx.new_disconnected_scope()` returns the same type with
no inbound cancel edge from the parent (Go's `NewDisconnectedContext`); it is still
cancellable by its own clones and still dies with the execution — cleanup must be
awaited before the root returns.

**One object, explicit cancel.** `scope.cancel()` lives on the scope itself (tokio
`CancellationToken` semantics: any clone can cancel; hand out `&*scope` or an inner
context clone to grant membership without cancel authority). The newtype exists
precisely so `.cancel()` does not land on every `WorkflowContext` — a root
`ctx.cancel()` self-cancel trap. Dropping a scope, a future, or a clone never cancels
anything; the opt-in `scope.drop_guard()` provides RAII cancel-on-drop for
defer-style coverage. A `scoped(|scope| async { ... })` combinator (sugar over
`new_scope`) cancels leftovers on every exit path and is the documented default for
lexical uses (races, parallel batches).

**Semantics.** Cancelling a scope synchronously emits cancel decisions for every
in-flight operation in its subtree, in creation order (via the existing `submit_now`
path): `RequestCancelActivityTask`, `CancelTimer`, request-cancel for children,
recursing into nested scopes. Cancelled operations resolve with the errors manual
handle-cancel already produces; activities and child workflows honor
`wait_for_cancellation` (the field is added to `ChildWorkflowOptions` for parity).
New operations on a cancelled scope fail fast with a cancelled error and emit **no**
schedule decision; scopes created under a cancelled parent are born cancelled.
Cancellation affects operations, never code: spawned tasks are not aborted — they
observe via failing operations or `scope.is_cancelled()` / `scope.cancelled()` (the
per-scope generalization of the root cancellation channel, which it replaces).

**Workflow lifecycle.** `WorkflowExecutionCancelRequested` cancels the root scope
automatically, at its history-ordered position (a deliberate behavior change from the
advisory flag; semver-noteworthy). The terminal decision follows the error type, as in
Go: a root result whose error `is_cancelled()` emits `CancelWorkflowExecution`
(previously it surfaced as `FailWorkflowExecution`); `Ok` completes normally even
after a cancel request. Sessions own an internal scope: session failure *and*
`complete_session` cancel still-in-flight session activities (closes the #150
deferral); the completion activity is rooted outside the session scope, and
`SessionFailedError` still precedes the scope's fail-fast. A manual per-child cancel
handle (`execute_child_workflow_cancellable`) ships with this work, completing the
#62/#63 handle symmetry. The child pre-start races get Go's v0.18.4-fixed behavior
(no start decision if already cancelled; hold-and-forward if cancelled between start
decision and started event).

## Considered options

- **Closure/structured scopes as the foundation** (`cancel_scope(|s| ...)` only):
  rejected — cannot express non-lexical lifetimes (sessions, a branch cancelled by a
  signal handler); the combinator is trivially layered over the tree, not vice versa.
- **Cancel-on-drop scopes** (RAII as the default): rejected — Rust auto-drop would
  cancel work at every function exit by default, and it contradicts the invariant that
  dropping a future never talks to the server. tokio's no-op-drop token + opt-in
  `drop_guard()` is the precedent followed.
- **Two-object API** (`with_cancel() -> (scope, cancel_handle)`, Go's shape): rejected
  for the single self-cancelling object; Go's capability split becomes opt-in instead
  of structural.
- **Scope-membership only for `*_cancellable` operations**: rejected — silent-leak
  footgun; all operations created via a scope's context participate.
- **Task abort on scope cancel**: rejected — killing code at await points skips author
  logic; cancellation stays cooperative all the way down.

## Consequences

- Cancelled errors become control flow: after a cancel, operations on that scope
  return cancelled errors from innocent code paths. Authors must not blind-retry them;
  docs must teach `is_cancelled()`.
- A forgotten `cancel()` leaks in-flight work exactly as Go-without-vet does; the
  early-`?`-return variant is the documented hazard, mitigated by `scoped()` /
  `drop_guard()`.
- Fire-and-forget cleanup in a disconnected scope silently does nothing (the execution
  closes first) — the number-one predicted misuse; rustdoc must be loud.
- Existing surface removed/changed: `get_cancellation_channel`/`CancellationChannel`
  subsumed by `ctx.cancelled()`; `set_cancelled` goes private (engine wiring for
  history-ordered delivery); upgraders see in-flight activities actually receive
  cancel requests when a workflow is cancelled.
- Replay determinism obligations: creation-order cancel emission, byte-identical
  decision streams on replay, `CancelWorkflowExecution` round-trip through the replay
  verifier, and the child pre-start race are required test cases; the testsuite gains
  a cancel-workflow trigger so users can test their own handling.
