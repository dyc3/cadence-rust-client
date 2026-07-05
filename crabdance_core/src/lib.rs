//! Core types and utilities for the Cadence client.
//!
//! This crate provides the foundational types, error handling, and
//! serialization framework used throughout the Cadence client.

pub mod encoded;
pub mod error;
pub mod error_encoding;
pub(crate) mod go_json;
pub mod interceptor;
pub mod propagation;
pub mod resources;
pub mod types;

pub use encoded::*;
pub use error::*;
pub use error_encoding::{
    construct_error, decode_panic_details, encode_error_details, encode_json_values,
    CADENCE_INTERNAL_PREFIX, ERR_REASON_CANCELED, ERR_REASON_GENERIC, ERR_REASON_PANIC,
    ERR_REASON_TIMEOUT,
};
pub use interceptor::{Interceptor, InterceptorChain, InterceptorContext, Operation, Outcome};
pub use propagation::{
    current_propagation_context, with_propagation_context, ContextPropagator,
    NoopContextPropagator, PropagationCarrier, PropagationContext, W3CTraceContextPropagator,
    BAGGAGE_HEADER, TRACEPARENT_HEADER, TRACESTATE_HEADER,
};
pub use resources::*;
pub use types::*;
