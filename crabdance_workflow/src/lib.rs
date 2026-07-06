//! Workflow authoring SDK for Cadence.
//!
//! This crate provides the API for implementing workflows, including
//! scheduling activities, child workflows, timers, and handling signals.

pub mod cancel_scope;
pub mod channel;
pub mod commands;
pub mod condition;
pub mod context;
pub mod dispatcher;
pub mod driver;
pub mod future;
pub mod local_activity;
pub mod replay_clock;
pub mod select;
pub mod session;
pub mod side_effect_serialization;
pub mod state_machine;

pub use cancel_scope::{CancelGate, CancelScope, CancelledFuture, ScopeDropGuard};
pub use channel::*;
pub use commands::*;
pub use condition::{ConditionFuture, ConditionWaiters};
pub use context::*;
pub use crabdance_core::FromResources;
pub use crabdance_macros::{call_activity, workflow};
pub use dispatcher::*;
pub use driver::{
    CommandRecord, CommandResolver, ContinuedAsNew, DeferredResolution, DelayedCallback,
    DriverOutcome, InMemoryCommandSink, Resolution, WorkflowDriver,
};
pub use future::*;
pub use local_activity::*;
pub use replay_clock::ReplayClock;
pub use session::{
    is_session_failed_error, resource_specific_tasklist, session_creation_retry_policy,
    session_creation_tasklist, session_failed_error, OpenSessionInfo, SessionFailedError,
    SessionInfo, SessionOptions, SessionState, SESSION_COMPLETION_ACTIVITY,
    SESSION_CREATION_ACTIVITY,
};
pub use side_effect_serialization::*;
pub use state_machine::*;
