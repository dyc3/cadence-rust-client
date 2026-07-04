# Sessions

A **session** pins a sequence of activities to a single worker host, so they can
share host-local resources (a GPU, a scratch directory, an open connection). This
is the Rust analogue of the Go client's session API.

## Using sessions in a workflow

```rust
use crabdance::workflow::{SessionOptions, WorkflowContext};

async fn my_workflow(ctx: WorkflowContext, input: Job) -> Result<Out, WorkflowError> {
    // Acquire a session on a worker (base task list defaults to the workflow's).
    let session = ctx.create_session("", SessionOptions::default()).await?;

    // These activities all run on that same worker.
    let a = ctx.execute_activity_in_session(&session, "load", args, opts.clone()).await?;
    let b = ctx.execute_activity_in_session(&session, "transform", a, opts.clone()).await?;
    ctx.execute_activity_in_session(&session, "save", b, opts).await?;

    ctx.complete_session(&session).await;
    Ok(out)
}
```

- `create_session` / `recreate_session` / `complete_session` / `get_session_info`
  mirror the Go API. `recreate_session(token, opts)` re-establishes a session on
  the same worker from `session.recreate_token()`, for long sessions split across
  runs.
- `create_session` fails with **"too many outstanding sessions"** when the target
  worker is at its `max_concurrent_session_execution_size`, and with **"found
  existing open session in the context"** if the context already holds an open one.
  A full worker is retried, not fatal: the creation activity carries Go's retry
  policy (1s initial, ×1.1, 10s cap) bounded by `SessionOptions.creation_timeout`,
  so creation waits for a token to free up and only fails once the creation
  timeout expires. Genuine failures — panics, generic errors, start-to-close and
  heartbeat timeouts — are non-retryable and surface immediately.
- The built-in **`__open_sessions`** query (`QUERY_TYPE_OPEN_SESSIONS`) answers
  with the workflow's currently-open sessions (`SessionID` / `HostName`, Go's
  field names). Sessions are registered on creation and removed on completion;
  failed sessions are pruned when the query observes the state transition —
  Go's `AddSession` / `RemoveSession` registry.
- If the session's worker **dies mid-session**, the session transitions to
  `SessionState::Failed` and `execute_activity_in_session` returns the
  session-failed error (Go's `ErrSessionFailed`) without scheduling anything —
  match it with `is_session_failed_error(&err)`. Check `session.state()` to
  observe the lifecycle; clones of a `SessionInfo` share it.

## Enabling the session worker

A worker must opt in to host sessions:

```rust
let worker = CadenceWorker::new(domain, task_list, WorkerOptions {
    enable_session_worker: true,
    max_concurrent_session_execution_size: 4, // concurrency bound
    ..Default::default()
}, registry, service);
```

With it on, the worker:

- serves the internal **creation** and **completion** activities (token
  acquire / release),
- polls the **creation task list** (`{task_list}__internal_session_creation`) and
  the host-specific **resource task list** (`{resourceID}@{host}`), so a session's
  activities are only picked up by that worker, and
- enforces concurrency with a token bucket: each `create_session` takes a token
  held until `complete_session`.

## How it works

1. `create_session` schedules the internal creation activity on the creation task
   list. The session worker acquires a token, **signals** the workflow (on a
   channel named by the session id) with its resource task list, and then keeps
   the creation activity **running, heartbeating** for the session's lifetime —
   Go's long-running `sessionCreationActivity`. The heartbeat interval is a third
   of the creation activity's heartbeat timeout (`SessionOptions.heartbeat_timeout`,
   default 20s), capped at 10s. Within each tick, a transient heartbeat failure is
   retried with short backoff (1s initial, 2s cap) bounded by the interval — Go's
   `backoff.Retry` — so one flaky RPC is not heartbeat loss; non-retryable errors
   (the task is gone server-side) end the activity immediately.
2. `execute_activity_in_session` schedules on that resource task list — only the
   session's worker polls it, so every activity runs on the same host.
3. `complete_session` runs the completion activity on the resource task list; the
   worker notifies the running creation activity through an in-worker completion
   channel (Go's `doneChanMap`), the creation activity completes, and its RAII
   guard releases the concurrency token.

## Worker-death detection

Because the creation activity heartbeats for the session's lifetime, a session
worker dying mid-session makes the server fail that activity with a **heartbeat
timeout**:

- After establishment the workflow watches the still-running creation activity
  whenever the session's state is observed (the Rust analogue of Go's coroutine
  watching the creation future). The watch is *clock-gated*: the recorded
  failure only becomes visible once the workflow's deterministic clock reaches
  the history boundary where it landed, so a re-execution observes the
  Open → Failed transition at the same virtual time as the original run. A
  non-cancellation failure — heartbeat timeout, execution timeout — marks the
  session `Failed`; a cancellation (normal teardown) does not.
- `execute_activity_in_session` on a failed session returns the session-failed
  error immediately (Go's `ErrSessionFailed`), and `complete_session` becomes a
  no-op.
- Worker-side, the token is held by an RAII guard for the lifetime of the
  creation activity, so it is released whichever way the activity ends —
  completion, server cancellation, heartbeat loss, worker stop, or drop. A dead
  worker's in-memory bucket dies with it; server-side, the failed activity frees
  the session's activity slot.

The in-memory test environment (`crabdance_testsuite`) resolves the creation
activity immediately with the `SessionCreationResponse` as its *result* — like
Go's short-running `sessionCreationActivityForTest`, so it cannot block
auto-fired timers. Session establishment accepts either the signal or the
result form.
