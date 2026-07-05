//! OpenTelemetry / OTLP span export (feature `otel`).
//!
//! This module is compiled only when the `otel` feature is enabled. It wires the
//! native `tracing` spans this SDK already emits to an OTLP collector via
//! `tracing-opentelemetry`, and installs the W3C trace-context propagator as the
//! global OpenTelemetry propagator so `traceparent` headers interoperate across
//! the workflow → activity / child-workflow boundary (the headers carried on the
//! wire by [`W3CTraceContextPropagator`](crabdance_core::W3CTraceContextPropagator)).
//!
//! It also hosts the client-side bridge for ambient start-workflow injection:
//! [`propagation_context_from_current_span`] captures the caller's current span
//! for `crabdance_core::with_propagation_context`, so `traceparent` reaches the
//! StartWorkflow request header without an explicit
//! `StartWorkflowOptions::propagation_context`.
//!
//! ```no_run
//! // Behind `--features otel`:
//! # #[cfg(feature = "otel")]
//! # fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! crabdance_worker::otel::init_otlp("http://localhost:4317", "my-worker")?;
//! # Ok(())
//! # }
//! ```

use std::collections::HashMap;

use opentelemetry::propagation::Extractor;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::Resource;
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crabdance_core::{CadenceError, CadenceResult, PropagationContext};
use crabdance_proto::shared::Header;

/// Install a global `tracing` subscriber that exports spans over OTLP (gRPC) to
/// `endpoint` (e.g. `http://localhost:4317`), tagging them with `service_name`,
/// and set the W3C trace-context propagator as the global OpenTelemetry
/// propagator.
///
/// Call once at process start, before constructing the worker. With a
/// `W3CTraceContextPropagator` registered in `WorkerOptions::context_propagators`,
/// the `traceparent` of the active workflow span is injected into outbound
/// activity / child-workflow headers and extracted on the receiving side, so
/// activity spans join the workflow's trace.
pub fn init_otlp(endpoint: &str, service_name: &str) -> CadenceResult<()> {
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .with_endpoint(endpoint)
        .build()
        .map_err(|e| CadenceError::Other(format!("OTLP exporter build failed: {e}")))?;

    let resource = Resource::new(vec![KeyValue::new(
        "service.name",
        service_name.to_string(),
    )]);

    let provider = opentelemetry_sdk::trace::TracerProvider::builder()
        .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
        .with_resource(resource)
        .build();
    let tracer = provider.tracer(service_name.to_string());

    // Install the subscriber first; only publish global OTel state once it succeeds,
    // so a failed init does not leave a dangling global propagator/tracer provider.
    let otel_layer = tracing_opentelemetry::layer().with_tracer(tracer);
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with(otel_layer)
        .try_init()
        .map_err(|e| CadenceError::Other(format!("tracing subscriber init failed: {e}")))?;

    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    opentelemetry::global::set_tracer_provider(provider);

    Ok(())
}

/// View over a Cadence header that decodes byte values as UTF-8 strings for the
/// W3C text-map propagator.
struct HeaderExtractor<'a>(HashMap<&'a str, String>);

impl<'a> HeaderExtractor<'a> {
    fn new(header: &'a Header) -> Self {
        let map = header
            .fields
            .iter()
            .filter_map(|(k, v)| {
                std::str::from_utf8(v)
                    .ok()
                    .map(|s| (k.as_str(), s.to_string()))
            })
            .collect();
        Self(map)
    }
}

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|s| s.as_str())
    }
    fn keys(&self) -> Vec<&str> {
        self.0.keys().copied().collect()
    }
}

/// Capture the OpenTelemetry context of the caller's current `tracing` span as
/// a [`PropagationContext`], via the global text-map propagator (installed by
/// [`init_otlp`] as the W3C trace-context propagator).
///
/// This is the client-side OTel bridge for ambient start-workflow injection: it
/// lives here — with the OTel dependencies, behind the `otel` feature — so
/// `crabdance_client` and `crabdance_core` stay OTel-free. Compose it with the
/// task-local ambient scope from `crabdance_core`:
///
/// ```no_run
/// # #[cfg(feature = "otel")]
/// # async fn demo() {
/// use crabdance_core::with_propagation_context;
/// use crabdance_worker::otel;
///
/// let ctx = otel::propagation_context_from_current_span();
/// with_propagation_context(ctx, async {
///     // client.start_workflow(...).await — with a W3CTraceContextPropagator in
///     // ClientOptions::context_propagators, the current span's `traceparent`
///     // lands in the request header automatically.
/// })
/// .await;
/// # }
/// ```
///
/// Returns an empty context (nothing to inject) when there is no active span
/// or no global propagator is installed.
pub fn propagation_context_from_current_span() -> PropagationContext {
    propagation_context_from_otel_context(&tracing::Span::current().context())
}

/// Capture an explicit OpenTelemetry [`Context`](opentelemetry::Context) as a
/// [`PropagationContext`] via the global text-map propagator. Lower-level
/// sibling of [`propagation_context_from_current_span`] for callers holding an
/// `opentelemetry::Context` directly rather than a `tracing` span.
pub fn propagation_context_from_otel_context(cx: &opentelemetry::Context) -> PropagationContext {
    let mut injector: HashMap<String, String> = HashMap::new();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(cx, &mut injector);
    });
    let mut context = PropagationContext::new();
    for (key, value) in injector {
        context.set(key, value.into_bytes());
    }
    context
}

/// Parent `span` to the remote trace carried in `header`'s `traceparent`, so an
/// activity span joins the workflow's trace. No-op when the header is absent or
/// carries no trace context.
pub fn set_remote_parent(span: &tracing::Span, header: Option<&Header>) {
    let Some(header) = header else {
        return;
    };
    let extractor = HeaderExtractor::new(header);
    let parent_cx =
        opentelemetry::global::get_text_map_propagator(|propagator| propagator.extract(&extractor));
    span.set_parent(parent_cx);
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use opentelemetry::trace::{
        SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState, TracerProvider as _,
    };
    use opentelemetry_sdk::propagation::TraceContextPropagator;
    use tracing_opentelemetry::OpenTelemetrySpanExt;
    use tracing_subscriber::layer::SubscriberExt;

    use crabdance_core::propagation::ContextPropagator;
    use crabdance_core::{PropagationCarrier, W3CTraceContextPropagator, TRACEPARENT_HEADER};
    use crabdance_proto::shared::Header;

    use super::{propagation_context_from_current_span, propagation_context_from_otel_context};

    fn install_w3c_global_propagator() {
        opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    }

    /// A known remote span context round-trips through the bridge into the
    /// exact W3C `traceparent`, survives the wire propagator
    /// (`W3CTraceContextPropagator` → Cadence header), and extracts back to the
    /// same trace on the receiving side (the `set_remote_parent` path).
    #[test]
    fn test_otel_context_bridge_round_trips_traceparent() {
        install_w3c_global_propagator();

        let trace_id = TraceId::from_hex("0af7651916cd43dd8448eb211c80319c").unwrap();
        let span_id = SpanId::from_hex("b7ad6b7169203331").unwrap();
        let span_context = SpanContext::new(
            trace_id,
            span_id,
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let cx = opentelemetry::Context::new().with_remote_span_context(span_context);

        let context = propagation_context_from_otel_context(&cx);
        assert_eq!(
            context.get(TRACEPARENT_HEADER),
            Some(&b"00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"[..])
        );

        // Wire round trip: inject into a Cadence header, extract on the
        // receiving side through the same global propagator.
        let mut carrier = PropagationCarrier::new();
        W3CTraceContextPropagator.inject(&context, &mut carrier);
        let header = Header { fields: carrier };
        let extractor = super::HeaderExtractor::new(&header);
        let extracted = opentelemetry::global::get_text_map_propagator(|p| p.extract(&extractor));
        let remote = extracted.span().span_context().clone();
        assert_eq!(remote.trace_id(), trace_id);
        assert_eq!(remote.span_id(), span_id);
        assert!(remote.is_sampled());
    }

    /// The current-span variant captures the active `tracing` span (through the
    /// tracing-opentelemetry layer) and produces a `traceparent` carrying that
    /// span's trace id; with no active span it yields an empty context.
    #[test]
    fn test_current_span_bridge_captures_active_tracing_span() {
        use opentelemetry::propagation::text_map_propagator::TextMapPropagator;

        install_w3c_global_propagator();

        assert!(
            propagation_context_from_current_span().is_empty(),
            "no active span yields an empty (nothing-to-inject) context"
        );

        let provider = opentelemetry_sdk::trace::TracerProvider::builder().build();
        let tracer = provider.tracer("otel-bridge-test");
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("start-workflow-caller");
            let _guard = span.enter();
            let expected_trace_id = span.context().span().span_context().trace_id();
            assert_ne!(expected_trace_id, TraceId::INVALID);

            let context = propagation_context_from_current_span();
            let carrier: HashMap<String, String> = context
                .iter()
                .map(|(k, v)| (k.clone(), String::from_utf8(v.clone()).unwrap()))
                .collect();
            let extracted = TraceContextPropagator::new().extract(&carrier);
            assert_eq!(
                extracted.span().span_context().trace_id(),
                expected_trace_id,
                "bridged traceparent carries the active span's trace id"
            );
        });
    }
}
