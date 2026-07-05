//! Context propagation seam: carry trace context and baggage across the
//! workflow → activity / child-workflow boundary via Cadence headers.
//!
//! This is the Rust analogue of the Go client's `ContextPropagator`. A propagator
//! [`inject`](ContextPropagator::inject)s values from a [`PropagationContext`] into a
//! header carrier when work crosses a boundary, and
//! [`extract`](ContextPropagator::extract)s them back on the receiving side.
//!
//! Two implementations ship here:
//! - [`NoopContextPropagator`] — the default; propagates nothing.
//! - [`W3CTraceContextPropagator`] — round-trips the W3C `traceparent` /
//!   `tracestate` / `baggage` header keys.
//!
//! Go carries the caller's trace context implicitly on `context.Context`; the
//! Rust analogue is the *ambient* task-local scope provided by
//! [`with_propagation_context`] / [`current_propagation_context`]. Client-side
//! start-workflow injection reads it as a fallback when no explicit
//! `StartWorkflowOptions::propagation_context` is given. The seam is
//! intentionally decoupled from any tracing backend: binding it to an
//! OpenTelemetry span lives with the OTel dependencies in
//! `crabdance_worker::otel` (feature `otel`), whose
//! `propagation_context_from_current_span` builds a [`PropagationContext`]
//! suitable for this scope from the caller's current span.

use std::collections::HashMap;
use std::future::Future;

/// The carrier of propagated key/value pairs — a Cadence header is a string→bytes map.
pub type PropagationCarrier = HashMap<String, Vec<u8>>;

/// The set of values (trace context + baggage) flowing across a boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PropagationContext {
    entries: HashMap<String, Vec<u8>>,
}

impl PropagationContext {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set a propagated value.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<Vec<u8>>) {
        self.entries.insert(key.into(), value.into());
    }

    /// Get a propagated value.
    pub fn get(&self, key: &str) -> Option<&[u8]> {
        self.entries.get(key).map(|v| v.as_slice())
    }

    /// Iterate over all propagated entries.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Vec<u8>)> {
        self.entries.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

tokio::task_local! {
    /// The ambient propagation context of the current task, installed by
    /// [`with_propagation_context`].
    static AMBIENT_PROPAGATION_CONTEXT: PropagationContext;
}

/// Run `future` with `context` installed as the ambient (task-local)
/// propagation context — the Rust analogue of Go's `ctx`-carried trace context.
///
/// Within the returned future, [`current_propagation_context`] observes
/// `context`; outside the scope (and on other tasks) it observes nothing.
/// Scopes nest: the innermost context wins, and the outer one is visible again
/// once the inner scope ends. The context does not cross `tokio::spawn`
/// boundaries by itself — spawn the scoped future
/// (`tokio::spawn(with_propagation_context(ctx, fut))`) to carry it into a new
/// task.
///
/// The primary consumer is client-side start-workflow header injection, which
/// falls back to this ambient context when `StartWorkflowOptions::propagation_context`
/// is unset:
///
/// ```
/// # async fn demo() {
/// use crabdance_core::{with_propagation_context, PropagationContext, TRACEPARENT_HEADER};
///
/// let mut ctx = PropagationContext::new();
/// ctx.set(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());
/// with_propagation_context(ctx, async {
///     // client.start_workflow(...).await picks the context up ambiently here
/// })
/// .await;
/// # }
/// ```
pub fn with_propagation_context<F>(
    context: PropagationContext,
    future: F,
) -> impl Future<Output = F::Output>
where
    F: Future,
{
    AMBIENT_PROPAGATION_CONTEXT.scope(context, future)
}

/// The ambient propagation context installed by the innermost enclosing
/// [`with_propagation_context`] scope, or `None` outside any scope.
pub fn current_propagation_context() -> Option<PropagationContext> {
    AMBIENT_PROPAGATION_CONTEXT
        .try_with(|context| context.clone())
        .ok()
}

/// Injects/extracts propagated values to/from a header carrier across a boundary.
pub trait ContextPropagator: Send + Sync {
    /// Inject values from `context` into `carrier` (called when crossing a boundary
    /// outward — e.g. scheduling an activity or child workflow).
    fn inject(&self, context: &PropagationContext, carrier: &mut PropagationCarrier);

    /// Extract values from `carrier` into a [`PropagationContext`] (called on the
    /// receiving side — e.g. when a worker starts a workflow or activity).
    fn extract(&self, carrier: &PropagationCarrier) -> PropagationContext;
}

/// The default propagator: propagates nothing.
#[derive(Debug, Clone, Default)]
pub struct NoopContextPropagator;

impl ContextPropagator for NoopContextPropagator {
    fn inject(&self, _context: &PropagationContext, _carrier: &mut PropagationCarrier) {}

    fn extract(&self, _carrier: &PropagationCarrier) -> PropagationContext {
        PropagationContext::default()
    }
}

/// W3C Trace Context header keys this propagator carries.
pub const TRACEPARENT_HEADER: &str = "traceparent";
pub const TRACESTATE_HEADER: &str = "tracestate";
pub const BAGGAGE_HEADER: &str = "baggage";

/// A propagator that round-trips the W3C `traceparent` / `tracestate` /
/// `baggage` header keys between the propagation context and the carrier.
///
/// It moves the raw header values verbatim, which is enough to carry an
/// upstream trace across the workflow/activity boundary unchanged. Binding the
/// values to an OpenTelemetry span context (parsing/validating `traceparent`,
/// OTLP export, span parenting) lives with the OTel dependencies in
/// `crabdance_worker::otel` (feature `otel`): `init_otlp`, `set_remote_parent`,
/// and `propagation_context_from_current_span`.
#[derive(Debug, Clone, Default)]
pub struct W3CTraceContextPropagator;

impl W3CTraceContextPropagator {
    const KEYS: [&'static str; 3] = [TRACEPARENT_HEADER, TRACESTATE_HEADER, BAGGAGE_HEADER];
}

impl ContextPropagator for W3CTraceContextPropagator {
    fn inject(&self, context: &PropagationContext, carrier: &mut PropagationCarrier) {
        for key in Self::KEYS {
            if let Some(value) = context.get(key) {
                carrier.insert(key.to_string(), value.to_vec());
            }
        }
    }

    fn extract(&self, carrier: &PropagationCarrier) -> PropagationContext {
        let mut context = PropagationContext::default();
        for key in Self::KEYS {
            if let Some(value) = carrier.get(key) {
                context.set(key, value.clone());
            }
        }
        context
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_propagates_nothing() {
        let mut ctx = PropagationContext::default();
        ctx.set(TRACEPARENT_HEADER, "00-trace-span-01".as_bytes().to_vec());

        let mut carrier = PropagationCarrier::new();
        NoopContextPropagator.inject(&ctx, &mut carrier);
        assert!(carrier.is_empty());

        carrier.insert(TRACEPARENT_HEADER.to_string(), b"x".to_vec());
        assert!(NoopContextPropagator.extract(&carrier).is_empty());
    }

    #[test]
    fn w3c_round_trips_trace_headers() {
        let mut ctx = PropagationContext::default();
        ctx.set(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());
        ctx.set(BAGGAGE_HEADER, b"k=v".to_vec());
        // A non-W3C key is not propagated by this propagator.
        ctx.set("x-custom", b"ignored".to_vec());

        let propagator = W3CTraceContextPropagator;
        let mut carrier = PropagationCarrier::new();
        propagator.inject(&ctx, &mut carrier);

        assert_eq!(
            carrier.get(TRACEPARENT_HEADER).map(|v| v.as_slice()),
            Some(&b"00-abc-def-01"[..])
        );
        assert_eq!(
            carrier.get(BAGGAGE_HEADER).map(|v| v.as_slice()),
            Some(&b"k=v"[..])
        );
        assert!(!carrier.contains_key("x-custom"));

        let extracted = propagator.extract(&carrier);
        assert_eq!(
            extracted.get(TRACEPARENT_HEADER),
            Some(&b"00-abc-def-01"[..])
        );
        assert_eq!(extracted.get(BAGGAGE_HEADER), Some(&b"k=v"[..]));
        assert_eq!(extracted.get("x-custom"), None);
    }

    fn traceparent_context(value: &[u8]) -> PropagationContext {
        let mut ctx = PropagationContext::new();
        ctx.set(TRACEPARENT_HEADER, value.to_vec());
        ctx
    }

    /// The ambient scope installs the context for its future only: it is
    /// observable inside, `None` before/after, and does not leak to code
    /// running outside the scoped future.
    #[tokio::test]
    async fn test_ambient_scope_installs_context_and_does_not_leak() {
        assert_eq!(current_propagation_context(), None);

        let ctx = traceparent_context(b"00-ambient-span-01");
        let observed =
            with_propagation_context(ctx.clone(), async { current_propagation_context() }).await;
        assert_eq!(observed, Some(ctx));

        assert_eq!(
            current_propagation_context(),
            None,
            "ambient context must not leak outside the scope"
        );
    }

    /// Nested scopes shadow: the innermost context wins, and the outer one is
    /// visible again once the inner scope ends.
    #[tokio::test]
    async fn test_ambient_scope_nesting_inner_wins_then_restores_outer() {
        let outer = traceparent_context(b"00-outer-span-01");
        let inner = traceparent_context(b"00-inner-span-01");

        with_propagation_context(outer.clone(), async {
            assert_eq!(current_propagation_context(), Some(outer.clone()));

            let observed =
                with_propagation_context(inner.clone(), async { current_propagation_context() })
                    .await;
            assert_eq!(observed, Some(inner));

            assert_eq!(
                current_propagation_context(),
                Some(outer),
                "outer scope is restored after the inner scope ends"
            );
        })
        .await;
    }

    /// A spawned task does not inherit the ambient context implicitly; carrying
    /// it requires spawning the scoped future itself.
    #[tokio::test]
    async fn test_ambient_scope_does_not_cross_spawn_unless_scoped() {
        let ctx = traceparent_context(b"00-spawn-span-01");
        with_propagation_context(ctx.clone(), async {
            let unscoped = tokio::spawn(async { current_propagation_context() })
                .await
                .expect("spawned task");
            assert_eq!(unscoped, None);
        })
        .await;

        let scoped = tokio::spawn(with_propagation_context(ctx.clone(), async {
            current_propagation_context()
        }))
        .await
        .expect("spawned task");
        assert_eq!(scoped, Some(ctx));
    }
}
