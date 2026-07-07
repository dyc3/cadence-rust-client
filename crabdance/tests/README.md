# `crabdance` Crate Tests

This directory holds the `crabdance` facade crate's `tests/` (integration-test)
target: compile-checks for the macro-based public API, and end-to-end tests that
exercise the gRPC client, worker, and workflow SDK against a live Cadence server
(and, for one test, a live Postgres). The client is gRPC-only — there is no
Thrift transport in this codebase.

## Gating: `integration` feature, not `#[ignore]`

Tests that require a live external service are **not** marked `#[ignore]`.
Instead, each such file starts with:

```rust
#![cfg(feature = "integration")]
```

so the whole file is compiled only when the crate's `integration` Cargo
feature is enabled (see `crabdance/Cargo.toml`). A plain `cargo test` skips
these files entirely; `cargo clippy --all-features --all-targets` still
compile-checks them.

Files without that gate compile and run under a plain `cargo test` — they
either need no external service, or (like `resources_deadpool_sqlite_integration.rs`)
only an in-process resource (an in-memory SQLite pool).

## Test files

| File | Gating | Purpose |
|------|--------|---------|
| `grpc_integration.rs` | `integration` (live Cadence, gRPC port 7833) | Core gRPC client surface: connect, register/describe domain, start workflow, signal, query, list open workflows, fetch history. |
| `cancellation_scope_integration.rs` | `integration` (live Cadence) | End-to-end cancellation (ADR 0004, #64): client-initiated cancel propagates to an in-flight activity via heartbeat, a disconnected cleanup scope still runs, and the execution closes `Canceled`. |
| `channels_spawn_integration.rs` | `integration` (live Cadence) | Workflow channels and `spawn`: a split/merge workflow using channels, and a parallel workflow using spawned child futures. |
| `ecommerce_saga_integration.rs` | `integration` (live Cadence) | A saga-style order workflow (local activity for totals, reserve inventory, process payment, compensating release-inventory on failure, notification) — success and compensation-on-failure paths. |
| `onboarding_reminder_integration.rs` | `integration` (live Cadence) | Verifies `ctx.sleep()` via a welcome-email → wait → reminder-email workflow. |
| `payment_confirmation_integration.rs` | `integration` (live Cadence) | Signal handling: a workflow waits on a webhook-style signal confirming payment status, success and failure paths. |
| `session_integration.rs` | `integration` (live Cadence) | Worker sessions: a workflow creates a session and runs an activity pinned to the session worker's task list. |
| `session_worker_death_integration.rs` | `integration` (live Cadence) | Session worker-death detection (#150 item 5): killing the session worker mid-activity fails the session, and a replacement session worker can take over. |
| `resources_sqlx_pgpool_integration.rs` | `integration` (live Cadence + Postgres) | `FromResources` seam backed by a real `sqlx::PgPool`, exercised from both an activity and a workflow. |
| `resources_deadpool_sqlite_integration.rs` | none (plain `cargo test`) | Same `FromResources` seam, backed by an in-memory `deadpool_sqlite` pool — no live services required. |
| `data_converter_seam.rs` | none (plain `cargo test`) | Proves the `DataConverter` seam is honoured by the `#[workflow]` macro/runtime path (not just defined in `crabdance_core`), using a custom framing converter. |
| `readme_macro_worker.rs` | none (plain `cargo test`) | Compile-check for the macro-based worker example shown in the top-level README's "Macro-based Workflows and Activities" section; keep in sync with that doc. |

## Prerequisites for live-server tests

Start Cadence via Docker Compose:

```bash
docker compose up -d
```

Wait for the services to be fully ready (this can take 2-3 minutes):

```bash
docker compose ps
docker compose logs -f cadence
```

The gRPC endpoint is `http://localhost:7833`.

`resources_sqlx_pgpool_integration.rs` additionally needs a reachable Postgres
instance; see that file for the expected connection configuration.

## Running the tests

Run everything that requires live services (all `integration`-gated tests,
across every crate) via the `just` recipe from the repo root:

```bash
just integration
```

Run just this crate's live-server tests:

```bash
cargo test -p crabdance --features integration --tests -- --test-threads=1 --nocapture
```

Run a single integration test file, e.g. the gRPC suite:

```bash
just test-grpc-integration
# equivalent to:
cargo test -p crabdance --features integration --test grpc_integration -- --test-threads=1 --nocapture
```

Other single-file `just` recipes exist for the same reason (see `justfile`):
`just test-ecommerce-saga`, `just test-channels-spawn`,
`just test-onboarding-reminder`, `just test-payment-confirmation`.

Run a single test function within a file:

```bash
cargo test -p crabdance --features integration --test grpc_integration test_grpc_connection -- --nocapture
```

**Important:** live-server tests must run with `--test-threads=1` — each test
registers its own Cadence domain (or shares session/worker state) and can hit
domain-cache or resource contention issues if run concurrently.

The non-gated files (`data_converter_seam.rs`, `readme_macro_worker.rs`,
`resources_deadpool_sqlite_integration.rs`) run as part of the normal, default
suite:

```bash
cargo test -p crabdance
```

Stop Cadence when done:

```bash
docker compose down
```

## Environment variables

Some tests allow overriding the Cadence endpoint:

- `CADENCE_HOST`: Cadence server hostname (default: `localhost`)
- `CADENCE_PORT`: Cadence server port (default: `7833`)

## Troubleshooting

### Connection errors

If you see "Transport error: not open" or "missing TTL" errors:
1. Ensure Cadence server is fully started (check logs).
2. Wait longer for initialization (Cassandra + Cadence can take 3-5 minutes).
3. Verify the gRPC port is accessible: `telnet localhost 7833`.

### Domain cache errors

If you see "DefaultDomainCache encounter case where domain exists but cannot
be loaded":
1. Run tests sequentially with `--test-threads=1` (the default for the
   commands above).
2. Tests already include a short delay after domain registration for cache
   propagation; if issues persist, the delay may need to be increased in the
   relevant test's domain-registration helper.

### Timeout issues

If tests time out:
- Increase the timeout in the test's `ClientConfig` (default is 30 seconds).
- Check network connectivity.
- Verify Cadence is not under heavy load.
