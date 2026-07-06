# Cadence Rust Client

Domain vocabulary for the Cadence Rust client. The architecture follows the
Uber Cadence Go client (the source of truth per `AGENTS.md`); terms here favour
the names that client uses.

## Language

**DataConverter**:
The single seam for serializing workflow/activity inputs, outputs, and signals to
bytes and back. Configured once on both the client and the worker — Cadence carries
no per-payload encoding tag, so both sides must agree out of band. JSON is the
default adapter.
_Avoid_: serializer, codec, encoder, marshaller.

**Payload**:
The opaque byte form of a value once a `DataConverter` has encoded it. On the wire
it is `{ data: bytes }` with no format metadata — the decoder relies on its
configured `DataConverter`, not on the payload describing itself.
_Avoid_: blob, message, encoded value.

**Adapter** (of `DataConverter`):
A concrete converter satisfying the seam. `JsonDataConverter` is the production
adapter; a framing/fake converter proves the seam is real and swappable in tests.
Generic `encode`/`decode` live on the `DataConverterExt` extension trait so the
seam itself stays object-safe (`Arc<dyn DataConverter>`). The Rust client is
JSON-only over gRPC; Go's Thrift codec path is a deliberate non-goal.

## Workflow Authoring

**Replay**:
Re-executing workflow code against recorded history to reconstruct in-memory state.
Correctness requires every async path to be driven by the deterministic dispatcher
(creation-order polling with custom wakers), never the tokio scheduler. Because the
Rust client expresses concurrency with idiomatic async/await rather than Go's
`Selector`/coroutines, the dispatcher *is* the determinism contract.
_Avoid_: re-run, rehydrate.

**Determinism**:
The property that replaying a workflow produces the identical sequence of commands.
A leak is any workflow-side operation whose result or ordering is decided outside
the dispatcher (e.g. a detached `tokio::spawn`, wall-clock time, `rand`).

**Workflow Select**:
Racing several workflow operations (signal receives, timers, activity/child
futures) and taking whichever completes first, with *fixed top-to-bottom branch
priority* so replay picks the same winner regardless of real-time arrival order.
Expressed by the `workflow_select!` macro; a trailing `default` arm makes the
select non-blocking (taken only when no other branch is ready). Losing branches
are not cancelled by losing — pair with a Cancellation Scope to cancel leftovers.
_Avoid_: Selector (Go's object API — a non-goal per ADR 0001), bare
`tokio::select!` in workflow code (randomized branch polling diverges on replay).

**Condition Await**:
Parking a workflow until a pure, deterministic predicate over workflow-local
state becomes true — the primitive behind human-in-the-loop waits ("block until
N approvals"). The predicate may be re-evaluated at any dispatcher-chosen point,
so it must be side-effect-free. A pending condition await resolves with a
cancelled error when its scope is cancelled, and has a timeout variant backed by
a real (cancellable) timer.
_Avoid_: busy-wait, poll loop (it is waker-driven, not spinning).

**Cancellation Scope**:
A grouping of workflow operations (activities, timers, child workflows, nested
scopes) with a shared cancel switch, arranged in a tree rooted at the workflow
itself. Cancelling a scope cancels exactly the in-flight operations rooted in its
subtree — server-side, via the proper cancel decisions, not by merely dropping
futures. A scope is expressed as a child workflow context (the Go `WithCancel`
model): operations belong to whichever scope's context created them.
_Avoid_: cancellation token (a flag with no tree), abort (implies non-cooperative).

**Disconnected Scope**:
A child scope that does not inherit its parent's cancellation — work rooted in it
survives workflow-level cancel. Exists for cleanup and compensation logic that must
run *because* everything else is being cancelled (Go's `NewDisconnectedContext`).
_Avoid_: detached context, orphan scope.

## Execution Identity

**Workflow ID**:
The caller-supplied identifier of a workflow execution, unique within a domain among
open executions. Chosen by the client from application data (e.g. `order-<id>`) so that
starting "the same" logical workflow twice collapses to a single execution under the
configured reuse policy — this is the caller's idempotency boundary. Distinct from the
Run ID.
_Avoid_: execution id, instance id (when you mean the caller-chosen key).

**Run ID**:
The server-assigned UUID identifying one specific execution attempt of a Workflow ID.
A new Run ID is minted on each start, retry, reset, and continue-as-new; the Workflow ID
stays constant across them. Use it to disambiguate *which* run — never as an idempotency
key for external side effects (mint one via `side_effect` instead).
_Avoid_: workflow id, execution id (when you mean the server-assigned run).

## Visibility & Management

**Visibility**:
The server-side, queryable index of workflow executions backing list, scan, count,
and search-attribute queries. Distinct from history (the per-execution event log).
_Avoid_: search index, listing API.

**Search Attribute**:
An indexed key/value attached to a workflow execution and queried via Visibility.
Mutated from inside a workflow by `upsert_search_attributes`, which must flow through
the deterministic command pipeline (not a side-effecting no-op).
_Avoid_: tag, label, metadata.

## Worker & Activity

**Async (External) Activity Completion**:
Completing an activity out-of-band — the activity function signals that its result is
pending and an external process later completes it by task token via the client.
The worker must recognize the pending signal and *not* auto-respond to the server.
_Avoid_: deferred completion, manual completion.

**Session**:
A Cadence affinity construct binding a sequence of activities to a single worker
(e.g. for shared local resources). Requires sticky task-list routing.
_Avoid_: activity pinning, worker stickiness (which is a separate replay-cache concept).

**Replayer / Shadow Worker**:
Tooling that replays real production histories against current workflow code to detect
non-determinism before deploy. The replayer runs histories offline; the shadow worker
streams them from a live domain.
_Avoid_: verifier (reserved for the in-process replay check).

**Context Propagator**:
The seam that injects/extracts ambient data — W3C trace context, user baggage — into
Cadence task `Header`s so it crosses the workflow→activity/child boundary. The only
extensibility seam shipped in Milestone 1; general around-execution interceptor hooks
are a documented deferral.
_Avoid_: interceptor (reserved for the deferred around-execution hooks), middleware.
