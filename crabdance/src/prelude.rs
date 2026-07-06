//! The Crabdance prelude: a one-line import of the types you touch most.
//!
//! Instead of importing from six different crates, glob-import this module:
//!
//! ```
//! use crabdance::prelude::*;
//! ```
//!
//! It pulls in the authoring macros ([`workflow`], [`activity`], [`call_activity`]),
//! the two execution contexts ([`WorkflowContext`], [`ActivityContext`]), the option
//! and retry types, the authoring error types, and the worker/client entry points.
//! Anything outside the common path (proto types, sessions, interceptors, the data
//! converter seam) is still imported from its own crate.
//!
//! # Note on the macros
//!
//! The [`workflow`]/[`activity`] macros expand to paths rooted at the umbrella
//! `crabdance` crate, so they only compile from a crate that depends on `crabdance`
//! as an external dependency — not from within the `crabdance` package's own
//! `examples/`/`tests/`. This is why the runnable cookbooks live in the separate
//! `crabdance_examples` crate. See [`crate::guide`].

// --- Authoring: macros + contexts ---------------------------------------------
pub use crabdance_activity::{activity, ActivityContext};
pub use crabdance_workflow::{
    call_activity, workflow, workflow_select, CancelScope, ScopeDropGuard, WorkflowContext,
};

// --- Options & core value types -----------------------------------------------
pub use crabdance_core::{
    ActivityOptions, CadenceError, CadenceResult, ChildWorkflowOptions, RetryPolicy,
    WorkflowIdReusePolicy,
};

// --- Resource injection (typed guard arguments on #[workflow]/#[activity]) -----
pub use crabdance_core::{FromResources, ResourceContext, ResourceError};

// --- Authoring error types ----------------------------------------------------
pub use crabdance_worker::registry::{ActivityError, WorkflowError};

// --- Worker: registry + runtime -----------------------------------------------
pub use crabdance_worker::registry::{Activity, Registry, Workflow, WorkflowRegistry};
pub use crabdance_worker::{CadenceWorker, Worker, WorkerOptions};

// --- Client -------------------------------------------------------------------
pub use crabdance_client::{Client, ClientOptions, StartWorkflowOptions, WorkflowClient};

// --- Ubiquitous std re-export -------------------------------------------------
pub use std::time::Duration;
