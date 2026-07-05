# Documentation examples run against a real Cadence server in CI

The runnable examples that back the user guide and cookbooks (`crabdance/examples/*.rs`)
are **end-to-end programs that connect to a real Cadence server** — a live worker, a real
client, and real activity retries — and they **self-verify**: `main()` asserts the observable
outcome and exits non-zero on failure. CI stands up the server via `docker compose` and runs
them, so a broken example fails the build. Examples do **not** use `WorkflowTestEnv` or any
other in-process test harness.

## Why

The examples are the reference implementations users copy. If a reference runs on a mock or
a simulated environment, it teaches the harness rather than the library, and it can pass while
the real client/worker/server path is broken. Two properties matter and only a real server
delivers both:

- **Truthful signal.** `WorkflowTestEnv` drives the real `WorkflowContext` but is itself code
  under test; asserting an example against it assumes the harness is sound. A real server
  removes that assumption — the example exercises the actual wire path, timer firing, and
  at-least-once activity retry semantics.
- **No confusing test scaffolding in reference code.** A user reading `examples/` should see the
  genuine `CadenceWorker` + `WorkflowClient` wiring they will write in production, not test-only
  types.

The cost is a heavier, slower CI job (server warmup, real-time timers) and the constraint that
demonstrable timers use short real durations — the prose notes the production value
(e.g. `Duration::from_days(30)`). That cost is accepted in exchange for examples that cannot
rot into passing-but-wrong.

Consequences:

- Inline rustdoc fragments in the guide stay `no_run` (they compile but do not dial a server);
  the runnable proof is the example.
- The existing `#![cfg(feature = "integration")]` tests run in the same server-backed CI job,
  so they stop being compile-only dead weight.
- `WorkflowTestEnv` remains the tool for fast, server-free *unit* tests of workflow logic; this
  decision scopes only how the **documentation examples** are verified.

## Status

Accepted — 2026-07-05. Applies to all documentation examples going forward.
