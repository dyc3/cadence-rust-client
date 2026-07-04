# Agent Guidelines for Cadence Rust Client

This document provides guidelines for AI coding agents working on the Cadence Rust Client codebase.

## Conformance and Compatibility

- This implementation is based on the golang Cadence client. It has been cloned into `./cadence-go-client` for reference. It should be used as the source of truth for behavior and API surface.
- The reference clone is pinned to upstream `cadence-workflow/cadence-go-client` commit `66a0501` (v1.4.0, refreshed 2026-07-04). The clone is gitignored; to refresh it, fast-forward `master` from `https://github.com/cadence-workflow/cadence-go-client.git` and update this pin.
- Note: the worker deadlock detector in this codebase has no upstream equivalent in cadence-go-client (none exists there as of v1.4.0); it follows the Temporal Go SDK's detector design instead.

## Build, Test, and Lint Commands

### Building
```bash
# Build all workspace crates
cargo build

# Build in release mode
cargo build --release

# Build a specific crate
cargo build -p crabdance_core
```

### Testing
```bash
# Run all tests
cargo test

# Run tests for a specific crate
cargo test -p crabdance_core

# Run a specific test by name
cargo test test_name_here

# Run a specific test in a specific crate
cargo test -p crabdance_client test_name_here

# Run tests in a specific test file
cargo test --test grpc_integration

# Run a specific test within an integration test file
cargo test --test grpc_integration test_grpc_connection -- --nocapture

# Run integration tests (requires running Cadence server) — gated behind the
# `integration` feature, not #[ignore]
cargo test -p crabdance --features integration --test grpc_integration -- --test-threads=1

# Run integration tests with output
cargo test -p crabdance --features integration --test grpc_integration -- --nocapture --test-threads=1

# Run all integration tests in a crate
cargo test -p crabdance_client --features integration

# Run tests using just (alternative runner) — runs everything under the feature
just integration
just test-grpc-integration
just test-ecommerce-saga
```

### Linting and Formatting
```bash
# Check code without building
cargo check

# Run Clippy lints
cargo clippy

# Run Clippy with all features
cargo clippy --all-features

# Format code
cargo fmt

# Check formatting without modifying
cargo fmt -- --check
```

### Documentation
```bash
# Build documentation
cargo doc

# Build and open documentation
cargo doc --open

# Build docs for all features
cargo doc --all-features
```

## Code Style Guidelines

### Managing Dependencies

- All dependencies MUST be added to the root `Cargo.toml` with only the default features enabled. Do not add dependencies with version numbers to individual crate `Cargo.toml` files.
- If you need to enable a feature for a dependency in a specific crate, do so in that crate's `Cargo.toml` by specifying the feature under the dependency (e.g., `serde = { workspace = true, features = ["derive"] }`).
- To reiterate, all dependencies must be workspace dependencies. Crates must use `workspace = true` in their `Cargo.toml` to reference dependencies from the root.

### Imports Ordering
1. Standard library imports (`std::`)
2. Third-party crate imports (e.g., `tokio::`, `serde::`)
3. Workspace crate imports (`crabdance_core::`, `crabdance_proto::`)
4. Local module imports (`crate::`)

Separate each group with a blank line. Use `cargo fmt` to automatically format imports.

Example:
```rust
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;

use crabdance_core::{CadenceError, CadenceResult, WorkflowExecution};
use crabdance_proto::shared::WorkflowType;

use crate::registry::WorkflowRegistry;
```

### Naming Conventions
- **Types (structs, enums, traits)**: PascalCase (e.g., `WorkflowOptions`, `CadenceError`)
- **Functions, methods, variables**: snake_case (e.g., `start_workflow`, `workflow_id`)
- **Constants**: UPPER_SNAKE_CASE (e.g., `QUERY_TYPE_STACK_TRACE`)
- **Type parameters**: PascalCase, single letters preferred (e.g., `T`, `E`)
- **Error types**: Suffix with `Error` (e.g., `CustomError`, `TimeoutError`)
- **Result types**: Use `CadenceResult<T>` alias from `crabdance_core`

### Types and Type Safety
- Use strong typing: avoid `Box<dyn std::error::Error>`, use `CadenceError` instead
- Use `Option<T>` and `Result<T, E>` for nullable/ fallible operations
- Prefer generic error parameters over `String` error payloads when propagating errors across APIs
- Avoid erasing error types with `to_string()`/`format!` except at explicit I/O boundaries
- Use `#[derive(Debug, Clone)]` for most types
- Use `#[derive(Default)]` for configuration types with sensible defaults
- Document public types with doc comments (`///`)

### Error Handling
- Use `thiserror::Error` for defining error types
- Use `CadenceError` as the primary error type throughout the codebase
- Prefer `?` operator for error propagation
- Provide context with `map_err()` when converting errors
- Convert errors to strings only at wire or logging boundaries (Cadence RPC failure reasons, marker payloads, logs)
- Use error factory functions in `crabdance_core::error::factory` module
- Match on specific error types using helper functions (e.g., `is_custom_error()`)

### Async/Await
- Use `async_trait::async_trait` for trait methods
- Prefer `tokio` runtime (already configured in workspace)
- Use `Arc<>` for shared state in async contexts
- Use `tokio::sync` primitives (Mutex, RwLock, channels) instead of std equivalents

### Module Structure
- Each crate should have a clear `lib.rs` that re-exports public modules
- Use `pub mod` to expose submodules
- Use `pub use` to re-export commonly used items at crate root
- Module documentation should start with `//!` (inner doc comments)

### Testing Conventions
- Unit tests go in `tests/` subdirectory of each crate
- Integration tests go in `tests/` at crate root
- Use `tokio::test` for async tests
- Mock external dependencies using `mockall` crate
- Tests that require live external services (a running Cadence server, Postgres, …)
  are gated behind the crate's `integration` Cargo feature — **not** `#[ignore]`.
  Gate a whole integration test file with a top-of-file inner attribute
  `#![cfg(feature = "integration")]`; gate individual server-backed tests (and any
  helpers/constants only they use) in a mixed module with `#[cfg(feature = "integration")]`.
  Run them with `just integration` (the default `cargo test` skips them; CI's
  `cargo clippy --all-features --all-targets` still compile-checks them — note
  `--all-targets`/`--tests` is required, since plain `--all-features` does not build
  test targets).
- Use descriptive test names: `test_<scenario>_<expected_behavior>()`

## Workspace Structure

The project is organized as a Cargo workspace with these crates:

| Crate | Purpose |
|-------|---------|
| `crabdance_proto` | Protocol definitions and generated types |
| `crabdance_core` | Core types, errors, serialization |
| `crabdance_client` | Client for workflow operations |
| `crabdance_worker` | Worker for hosting workflows/activities |
| `crabdance_workflow` | Workflow authoring SDK |
| `crabdance_activity` | Activity authoring SDK |
| `crabdance_testsuite` | Testing utilities |

## Development Environment

### Running Cadence Server (for integration tests)
```bash
docker compose up -d
# Wait 2-3 minutes for services to be ready
docker compose ps
```

### Access Points
- Cadence gRPC: `http://localhost:7833`
- Cadence Web UI: `http://localhost:8088`

## Key Dependencies

- **Async**: `tokio` (v1.43), `futures`, `async-trait`
- **Serialization**: `serde`, `serde_json`
- **Protocol**: `tonic` (gRPC), `prost` (protobuf)
- **Error Handling**: `thiserror`, `anyhow`
- **Testing**: `mockall`, `tokio-test`

## Pre-commit Checklist

Before committing changes:
1. Run `cargo fmt` to ensure consistent formatting
2. Run `cargo clippy` to catch common issues
3. Run `cargo test` to ensure tests pass
4. Run `cargo doc` to ensure documentation builds
5. Check that integration tests compile (they require running server)

## Pull Request Titles

PR titles are linted in CI (`.github/workflows/pull_request_pr_title.yml`, via
`amannn/action-semantic-pull-request`). A title must follow Conventional Commits and
satisfy these rules, or the check fails:

- **Format**: `type(optional-scope): subject` — e.g. `docs: go-client parity plan`.
- **Allowed types**: `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`,
  `refactor`, `release`, `revert`, `test`.
- **Subject must start lowercase** (regex `^[^A-Z].*$`). `docs: Add foo` fails;
  `docs: add foo` passes. Only the first character is checked, so mid-subject
  capitals like `ADRs` are fine.
- **Scope** is optional, but `release` and any all-UPPERCASE scope are disallowed.

When opening a PR with `gh`, set a compliant `--title` up front; if CI rejects an
existing PR, fix it with `gh pr edit <n> --title "..."`.

## Agent skills

### Issue tracker

Issues and PRDs are tracked as GitHub issues in `dyc3/cadence-rust-client` via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Five canonical triage labels, using the default strings (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `CONTEXT.md` + `docs/adr/` at the repo root. See `docs/agents/domain.md`.
