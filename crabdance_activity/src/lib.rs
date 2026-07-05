//! Activity authoring SDK for Cadence.
//!
//! An **activity** is where a Cadence application does its actual work: the
//! side-effecting steps a workflow orchestrates — HTTP calls, database writes,
//! sending email, charging a card. Workflows themselves must stay deterministic
//! and free of I/O, so anything that touches the outside world lives in an
//! activity instead. See how they fit together in the
//! [Crabdance guide](https://docs.rs/crabdance/latest/crabdance/guide/).
//!
//! # Idempotency
//!
//! Cadence retries a failed activity (on a per-activity [retry
//! policy](crabdance_core::RetryPolicy)) until it succeeds or a timeout is hit.
//! A retry re-runs your function from the top, and an activity that reported a
//! heartbeat may even be retried after partially completing. Activity code should
//! therefore be **idempotent** — running it twice with the same input must not
//! double-charge a card or send an email twice. Use the deterministic
//! [`ActivityInfo::activity_id`] (or your own business key) to dedupe.
//!
//! # Authoring an activity
//!
//! The ergonomic path is the [`#[activity]`](macro@activity) attribute macro. It
//! takes a plain `async fn` whose first argument is an [`ActivityContext`] reference, turns
//! it into a registrable activity, and generates a `<fn>_cadence::register(...)`
//! helper for wiring it into a worker:
//!
//! ```ignore
//! // The `#[activity]` macro expands to paths rooted at the `crabdance` crates,
//! // so this can only be compiled from a crate that depends on them (not here).
//! use crabdance::prelude::*;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct Order { id: String }
//!
//! #[activity(name = "charge_card")]
//! async fn charge_card(ctx: &ActivityContext, order: Order) -> Result<(), ActivityError> {
//!     if ctx.is_cancelled() {
//!         return Err(ActivityError::retryable("cancelled"));
//!     }
//!     // ... call your payment provider here, keyed on order.id so a retry is a no-op ...
//!     Ok(())
//! }
//! ```
//!
//! Under the hood the macro produces a type implementing the worker's `Activity`
//! trait; you can implement that trait by hand for full control instead of using
//! the macro.
//!
//! # What this crate gives you
//!
//! Everything an activity function needs at runtime lives on [`ActivityContext`]:
//! the [activity's metadata](ActivityInfo), [heartbeating](ActivityContext::record_heartbeat),
//! [cancellation](ActivityContext::is_cancelled) and
//! [worker-shutdown](ActivityContext::worker_stopping) signals, deadlines,
//! injected [resources](ActivityContext::resources), a [`Logger`], and a
//! [`MetricsScope`]. Free-function wrappers such as [`record_heartbeat`] and
//! [`get_info`] mirror the Go client's package-level API for callers who prefer it.

pub mod context;

pub use context::*;
/// Resource-guard trait: implement it to have a typed dependency (a DB pool, an
/// HTTP client) resolved from the worker's resource set and injected as an
/// argument by the [`#[activity]`](macro@activity) macro. Re-exported from
/// `crabdance_core` for convenience.
pub use crabdance_core::FromResources;
/// The [`#[activity]`](macro@activity) attribute macro, re-exported from
/// `crabdance_macros` so activity authors only need this crate.
pub use crabdance_macros::activity;
