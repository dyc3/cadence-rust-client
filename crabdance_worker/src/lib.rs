//! Cadence worker implementation.
//!
//! This crate provides the worker for hosting workflow and activity
//! implementations, polling tasks from the Cadence server, and executing
//! them.

pub mod autoscaler;
pub mod config;
pub mod error_encoding_bridge;
pub mod executor;
pub mod handlers;
pub mod heartbeat;
pub mod interceptor;
pub mod json_history;
pub mod local_activity_queue;
pub mod metrics;
#[cfg(feature = "otel")]
pub mod otel;
pub mod panic_capture;
pub mod pollers;
pub mod registry;
pub mod replay_verifier;
pub mod replayer;
#[cfg(test)]
mod resource_tests;
pub mod session;
pub mod shutdown;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod worker;

pub use interceptor::TimingInterceptor;
pub use local_activity_queue::*;
pub use registry::*;
pub use replay_verifier::*;
pub use worker::*;
