//! # Crabdance — a Rust client for Uber Cadence
//!
//! [Cadence](https://cadenceworkflow.io/) runs your business logic as **durable
//! workflows**: ordinary-looking async code whose progress is persisted by the
//! Cadence server, so it survives process crashes, deploys, and machine failures and
//! resumes exactly where it left off. Side effects (HTTP calls, DB writes, sending
//! email) run in **activities**, which Cadence retries until they succeed.
//!
//! Crabdance is the Rust SDK for writing both. It is a port of the official
//! [Cadence Go client](https://github.com/cadence-workflow/cadence-go-client) and
//! follows its behaviour, expressed through idiomatic Rust `async`/`await`.
//!
//! ```toml
//! [dependencies]
//! crabdance = "0.3"
//! ```
//!
//! ## The 30-second mental model
//!
//! - A **workflow** orchestrates. It is deterministic durable code — it may call
//!   activities, start child workflows, sleep for days, and wait for signals, but it
//!   must not perform I/O or read wall-clock time directly. See [`guide::determinism`].
//! - An **activity** does the actual work (the I/O). It can fail and be retried, so it
//!   should be idempotent. See [`guide::activities`].
//! - A **worker** hosts your workflow and activity code and polls the server for tasks.
//! - A **client** starts, signals, and queries workflows from the outside.
//!
//! ```ignore
//! // Macro-based; compiled and run for real in the `crabdance_examples` crate.
//! // (The `#[workflow]`/`#[activity]` macros can't expand inside a doctest on this
//! // crate — see the note in `prelude` — so this snippet is `ignore`.)
//! use crabdance::prelude::*;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct Order { id: String }
//!
//! #[activity(name = "charge_card")]
//! async fn charge_card(_ctx: &ActivityContext, order: Order) -> Result<(), ActivityError> {
//!     // ... call your payment provider here ...
//!     Ok(())
//! }
//!
//! #[workflow(name = "checkout")]
//! async fn checkout(ctx: WorkflowContext, order: Order) -> Result<(), WorkflowError> {
//!     let opts = ActivityOptions {
//!         start_to_close_timeout: Duration::from_secs(30),
//!         ..Default::default()
//!     };
//!     let _: () = call_activity!(ctx, charge_card, order, opts).await?;
//!     Ok(())
//! }
//! ```
//!
//! ## Where to go next
//!
//! - **New to Cadence?** Read [the guide](guide), starting with
//!   [`guide::getting_started`] and [`guide::determinism`].
//! - **Solving a specific problem?** Jump to the cookbooks in [`guide::patterns`]:
//!   [idempotent payments/emails](guide::patterns::idempotency),
//!   [long-running timers](guide::patterns::long_running_timers), and
//!   [sagas](guide::patterns::saga).
//! - **Just want the imports?** Glob-import the [`prelude`].
//!
//! Runnable, CI-verified versions of every cookbook live in the `crabdance_examples`
//! crate (`cargo run -p crabdance_examples --bin <name>`).
//!
//! ## Re-exported crates
//!
//! This is a facade crate; each member SDK is re-exported under a short alias:
//!
//! - [`proto`] — protocol definitions and generated types
//! - [`core`] — core types, errors, and the data-converter seam
//! - [`macros`] — the `#[workflow]`/`#[activity]` procedural macros
//! - [`client`] — client for starting/signalling/querying workflows
//! - [`worker`] — worker for hosting workflows and activities
//! - [`workflow`] — workflow authoring SDK
//! - [`activity`] — activity authoring SDK
//! - [`testsuite`] — in-process testing utilities

pub mod guide;
pub mod prelude;
pub mod shadow;

pub use crabdance_activity as activity;
pub use crabdance_client as client;
pub use crabdance_core as core;
pub use crabdance_macros as macros;
pub use crabdance_proto as proto;
pub use crabdance_testsuite as testsuite;
pub use crabdance_worker as worker;
pub use crabdance_workflow as workflow;
pub use serde_json;
