//! Native worker metrics, emitted through the [`metrics`] facade.
//!
//! These are the Rust analogue of the Go client's tally metrics. The worker emits them
//! at the decision-task, activity-task and poller boundaries; applications install
//! their own recorder/exporter (e.g. `metrics-exporter-prometheus`) to collect them —
//! the SDK does not bundle one.
//!
//! # Example: exporting to Prometheus
//!
//! ```ignore
//! // Cargo.toml: metrics-exporter-prometheus = "0.16"
//! use metrics_exporter_prometheus::PrometheusBuilder;
//!
//! // Installs a global recorder and serves /metrics on 0.0.0.0:9000.
//! PrometheusBuilder::new()
//!     .install()
//!     .expect("failed to install Prometheus recorder");
//! // ... start your worker; metrics below will be scraped by Prometheus.
//! ```

use std::time::Duration;

// Counter metric names.
pub const DECISION_TASK_STARTED: &str = "cadence_decision_task_started_total";
pub const DECISION_TASK_COMPLETED: &str = "cadence_decision_task_completed_total";
pub const DECISION_TASK_FAILED: &str = "cadence_decision_task_failed_total";
/// Direct (legacy) query tasks are processed on the decision worker but are not
/// decision tasks: they emit no decisions and never mutate the sticky cache, so
/// they must not inflate the `cadence_decision_task_*` series. They are counted
/// under their own `cadence_query_task_*` names instead — the analogue of Go
/// tracking query-task processing separately (its `cadence-QueryWorkflow` /
/// `cadence-RespondQueryTaskCompleted` operation scopes) rather than under the
/// `cadence-decision-task-*` counters.
pub const QUERY_TASK_STARTED: &str = "cadence_query_task_started_total";
pub const QUERY_TASK_COMPLETED: &str = "cadence_query_task_completed_total";
pub const QUERY_TASK_FAILED: &str = "cadence_query_task_failed_total";
pub const ACTIVITY_TASK_STARTED: &str = "cadence_activity_task_started_total";
pub const ACTIVITY_TASK_COMPLETED: &str = "cadence_activity_task_completed_total";
pub const ACTIVITY_TASK_FAILED: &str = "cadence_activity_task_failed_total";
/// Activities that handed off to async/external completion — counted so
/// `started ≈ completed + failed + async_pending` reconciles (the worker does not
/// finish these; the result arrives out of band).
pub const ACTIVITY_TASK_ASYNC_PENDING: &str = "cadence_activity_task_async_pending_total";
pub const WORKFLOW_PANIC: &str = "cadence_workflow_panic_total";
pub const POLLER_START: &str = "cadence_poller_start_total";

// Histogram metric names (seconds).
pub const DECISION_TASK_LATENCY: &str = "cadence_decision_task_execution_latency_seconds";
/// Execution latency for a direct query task, kept separate from
/// [`DECISION_TASK_LATENCY`] so query processing does not skew decision-task
/// timing (see [`QUERY_TASK_STARTED`]).
pub const QUERY_TASK_LATENCY: &str = "cadence_query_task_execution_latency_seconds";
pub const ACTIVITY_TASK_LATENCY: &str = "cadence_activity_task_execution_latency_seconds";

// Gauge metric names.
pub const CONCURRENT_TASK_QUOTA: &str = "cadence_concurrent_task_quota";
/// Number of tasks currently occupying an execution slot in a worker's bounded
/// execution pool (a permit held from just-before-poll until execution finishes).
/// The analogue of Go's `PollerRequestBufferUsage` (`TaskPermit.Count()`): it
/// reflects true in-flight concurrency, bounded by [`CONCURRENT_TASK_QUOTA`].
pub const CONCURRENT_TASK_IN_FLIGHT: &str = "cadence_concurrent_task_in_flight";

/// Increment a named counter by one, with a single `(key, value)` tag.
pub fn incr(name: &'static str, tag_key: &'static str, tag_value: &str) {
    metrics::counter!(name, tag_key => tag_value.to_string()).increment(1);
}

/// Record a duration (in seconds) on a named histogram, with a single `(key, value)` tag.
pub fn record_latency(
    name: &'static str,
    tag_key: &'static str,
    tag_value: &str,
    elapsed: Duration,
) {
    metrics::histogram!(name, tag_key => tag_value.to_string()).record(elapsed.as_secs_f64());
}

/// Set a named gauge, with a single `(key, value)` tag.
pub fn set_gauge(name: &'static str, tag_key: &'static str, tag_value: &str, value: f64) {
    metrics::gauge!(name, tag_key => tag_value.to_string()).set(value);
}

/// Set a named gauge, tagged with two `(key, value)` pairs (e.g. task list plus
/// worker type), so a single metric can distinguish decision from activity pools.
pub fn set_gauge_2(
    name: &'static str,
    tag_key1: &'static str,
    tag_value1: &str,
    tag_key2: &'static str,
    tag_value2: &str,
    value: f64,
) {
    metrics::gauge!(name, tag_key1 => tag_value1.to_string(), tag_key2 => tag_value2.to_string())
        .set(value);
}

/// Conventional tag keys.
pub const TAG_TASK_LIST: &str = "task_list";
pub const TAG_ACTIVITY_TYPE: &str = "activity_type";
/// Distinguishes worker categories that share a metric (e.g. `"decision"` vs
/// `"activity"` execution pools). Mirrors Go's `WorkerType` tag.
pub const TAG_WORKER_TYPE: &str = "worker_type";
