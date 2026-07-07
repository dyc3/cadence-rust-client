//! Worker implementation for hosting workflows and activities.
//!
//! This module provides the worker for polling tasks from the Cadence server
//! and executing workflow and activity implementations.

use async_trait::async_trait;

use crate::executor::cache::WorkflowCache;
use crate::executor::local_activity::LocalActivityExecutor;
use crate::executor::workflow::WorkflowExecutor;
use crate::handlers::activity::ActivityTaskHandler;
use crate::handlers::decision::DecisionTaskHandler;
use crate::local_activity_queue::LocalActivityQueue;
use crate::pollers::{ActivityTaskPoller, DecisionTaskPoller, PollerManager};
use crate::registry::Registry;
use crabdance_core::{
    CadenceError, ContextPropagator, DataConverter, Interceptor, JsonDataConverter, TransportError,
};
use crabdance_proto::workflow_service::WorkflowService;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{error, info};

/// Worker trait for hosting workflows and activities
#[async_trait]
pub trait Worker: Send + Sync {
    /// Start the worker in non-blocking mode
    fn start(&self) -> Result<(), WorkerError>;

    /// Run the worker until an interrupt (Ctrl+C) is received, then stop it.
    ///
    /// Mirrors Go's `worker.Run`, which starts the worker and blocks on the
    /// process kill signal. Awaits on the ambient Tokio runtime.
    async fn run(&self) -> Result<(), WorkerError>;

    /// Stop the worker
    fn stop(&self);
}

/// Worker errors
#[derive(Debug, thiserror::Error)]
pub enum WorkerError {
    #[error("Worker already started")]
    AlreadyStarted,
    #[error("Failed to connect to Cadence server: {0}")]
    ConnectionFailed(String),
    #[error("Invalid configuration: {0}")]
    InvalidConfiguration(String),
    #[error("Worker is shutting down")]
    ShuttingDown,
    #[error("Cadence error: {0}")]
    CadenceError(#[from] CadenceError),
}

/// Worker options for configuration
#[derive(Clone)]
pub struct WorkerOptions {
    /// Maximum concurrent activity executions
    pub max_concurrent_activity_execution_size: usize,
    /// Maximum concurrent local activity executions
    pub max_concurrent_local_activity_execution_size: usize,
    /// Maximum concurrent decision task executions
    pub max_concurrent_decision_task_execution_size: usize,
    /// Worker activities per second (rate limit)
    pub worker_activities_per_second: f64,
    /// Worker local activities per second (rate limit)
    pub worker_local_activities_per_second: f64,
    /// Worker decision tasks per second (rate limit)
    pub worker_decision_tasks_per_second: f64,
    /// Maximum concurrent decision task pollers
    pub max_concurrent_decision_task_pollers: usize,
    /// Maximum concurrent activity task pollers
    pub max_concurrent_activity_task_pollers: usize,
    /// Disable sticky execution
    pub disable_sticky_execution: bool,
    /// Sticky schedule to start timeout
    pub sticky_schedule_to_start_timeout: Duration,
    /// Graceful-shutdown drain window (Go's `WorkerStopTimeout`). On stop the
    /// worker halts its pollers, then waits up to this long for in-flight decision
    /// tasks and activities to finish before aborting whatever remains. Activities
    /// can observe the stop early via `ActivityContext::worker_stopping()`.
    /// `Duration::ZERO` (the default, matching Go) drains nothing — in-flight work
    /// is aborted immediately.
    pub worker_stop_timeout: Duration,
    /// Enable session worker
    pub enable_session_worker: bool,
    /// Max concurrent session execution size
    pub max_concurrent_session_execution_size: usize,
    /// Non-deterministic workflow policy
    pub non_deterministic_workflow_policy: NonDeterministicWorkflowPolicy,
    /// Identity
    pub identity: String,
    /// Deadlock-detection timeout for workflow-task execution. If the workflow
    /// dispatcher does not reach an all-blocked (or completed) state within this
    /// budget — because workflow code busy-loops or blocks the executor on a
    /// non-workflow operation — the decision task is failed with a
    /// [`CadenceError::PotentialDeadlock`], mirroring Go's `deadlockDetector`.
    /// `Duration::ZERO` disables detection. default: 1s (Go's
    /// `defaultDeadlockDetectionTimeout`).
    pub deadlock_detection_timeout: Duration,
    /// Max cached workflows
    pub max_cached_workflows: usize,
    /// Idle expiration for the sticky workflow cache. An execution untouched for
    /// longer than this is evicted even below `max_cached_workflows`, bounding
    /// memory under churn. `Duration::ZERO` (the default) disables idle expiration,
    /// leaving LRU capacity as the only bound.
    pub sticky_cache_idle_ttl: Duration,
    /// Emit workflow logs during replay (Go's `EnableLoggingInReplay`). Off by default,
    /// so replayed history does not re-emit logs.
    pub enable_logging_in_replay: bool,
    /// Poller auto-scaling. When enabled, the active poller pool is resized
    /// between `min_pollers` and `max_pollers` based on observed poll latency.
    /// Disabled by default (a fixed pool of `max_concurrent_*_task_pollers`).
    pub autoscaler: AutoScalerOptions,
    /// Disable the workflow (decision) worker — no decision pollers are started.
    /// Mirrors Go's `DisableWorkflowWorker`. default: false
    pub disable_workflow_worker: bool,
    /// Disable the activity worker — no activity pollers or local-activity
    /// executor are started. Mirrors Go's `DisableActivityWorker`. default: false
    pub disable_activity_worker: bool,
    /// Server-side rate limit on activities dispatched per second for the whole
    /// task list (Go's `TaskListActivitiesPerSecond`), sent to the server on each
    /// activity poll. Distinct from `worker_activities_per_second`, which is a
    /// per-worker client-side limit. default: 100k (unlimited)
    pub task_list_activities_per_second: f64,
    /// Around-execution interceptors applied at the activity and workflow
    /// (decision-task) boundaries (Go's `WorkflowInterceptorChainFactories`,
    /// reduced to the lean timing/fault-injection/policy-gate seam). default: none
    pub interceptors: Vec<Arc<dyn Interceptor>>,
    /// Context propagators carrying trace context / baggage across the
    /// workflow → activity / child-workflow boundary (Go's `ContextPropagators`).
    /// default: none
    pub context_propagators: Vec<Arc<dyn ContextPropagator>>,
    /// Worker binary checksum sent on every decision-task response (Go's
    /// per-worker binary checksum). When `None` the worker falls back to the
    /// process-level [`set_binary_checksum`] override, then to a hex-encoded md5
    /// of the running executable. default: none
    pub binary_checksum: Option<String>,
}

impl Default for WorkerOptions {
    fn default() -> Self {
        Self {
            max_concurrent_activity_execution_size: 1000,
            max_concurrent_local_activity_execution_size: 1000,
            max_concurrent_decision_task_execution_size: 1000,
            worker_activities_per_second: 100_000.0, // Unlimited
            worker_local_activities_per_second: 100_000.0, // Unlimited
            worker_decision_tasks_per_second: 100_000.0, // Unlimited
            max_concurrent_decision_task_pollers: 2,
            max_concurrent_activity_task_pollers: 2,
            disable_sticky_execution: false,
            sticky_schedule_to_start_timeout: Duration::from_secs(5),
            worker_stop_timeout: Duration::ZERO, // Go's WorkerStopTimeout default (hard stop)
            enable_session_worker: false,
            max_concurrent_session_execution_size: 1000,
            non_deterministic_workflow_policy: NonDeterministicWorkflowPolicy::BlockWorkflow,
            identity: format!(
                "cadence-rust-worker@{}-pid-{}",
                std::env::var("HOSTNAME").unwrap_or_else(|_| "unknown".to_string()),
                std::process::id()
            ),
            deadlock_detection_timeout: Duration::from_secs(1), // Go's defaultDeadlockDetectionTimeout
            max_cached_workflows: 1000,
            sticky_cache_idle_ttl: Duration::ZERO, // Idle expiration disabled by default
            enable_logging_in_replay: false,
            autoscaler: AutoScalerOptions::default(),
            disable_workflow_worker: false,
            disable_activity_worker: false,
            task_list_activities_per_second: 100_000.0, // Unlimited
            interceptors: Vec::new(),
            context_propagators: Vec::new(),
            binary_checksum: None,
        }
    }
}

impl std::fmt::Debug for WorkerOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerOptions")
            .field(
                "max_concurrent_activity_execution_size",
                &self.max_concurrent_activity_execution_size,
            )
            .field(
                "max_concurrent_decision_task_execution_size",
                &self.max_concurrent_decision_task_execution_size,
            )
            .field("disable_sticky_execution", &self.disable_sticky_execution)
            .field("identity", &self.identity)
            .field("max_cached_workflows", &self.max_cached_workflows)
            .finish()
    }
}

/// Non-deterministic workflow policy
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonDeterministicWorkflowPolicy {
    /// Block the workflow (default)
    BlockWorkflow,
    /// Fail the workflow
    FailWorkflow,
}

/// Shadow options for workflow shadower
#[derive(Debug, Clone)]
pub struct ShadowOptions {
    pub workflow_query: String,
    pub shadow_mode: ShadowMode,
    pub exit_condition: Option<ShadowExitCondition>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShadowMode {
    Normal,
    Continuous,
}

#[derive(Debug, Clone)]
pub struct ShadowExitCondition {
    pub expiration_interval: Duration,
}

/// Replay options
#[derive(Debug, Clone)]
pub struct ReplayOptions {
    pub max_concurrent_decision_task_pollers: usize,
}

impl Default for ReplayOptions {
    fn default() -> Self {
        Self {
            max_concurrent_decision_task_pollers: 1,
        }
    }
}

/// Auto-scaler options
#[derive(Debug, Clone)]
pub struct AutoScalerOptions {
    pub enabled: bool,
    pub target_poll_duration: Duration,
    pub min_pollers: usize,
    pub max_pollers: usize,
}

impl Default for AutoScalerOptions {
    fn default() -> Self {
        Self {
            enabled: false,
            target_poll_duration: Duration::from_millis(100),
            min_pollers: 2,
            max_pollers: 10,
        }
    }
}

/// Worker implementation
pub struct CadenceWorker {
    domain: String,
    task_list: String,
    options: WorkerOptions,
    registry: Arc<dyn Registry>,
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    poller_manager: Arc<Mutex<Option<PollerManager>>>,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    data_converter: Arc<dyn DataConverter>,
}

impl CadenceWorker {
    pub fn new(
        domain: impl Into<String>,
        task_list: impl Into<String>,
        options: WorkerOptions,
        registry: Arc<dyn Registry>,
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    ) -> Self {
        Self {
            domain: domain.into(),
            task_list: task_list.into(),
            options,
            registry,
            service,
            poller_manager: Arc::new(Mutex::new(None)),
            resources: None,
            data_converter: Arc::new(JsonDataConverter),
        }
    }

    pub fn with_resources<R>(mut self, resources: R) -> Self
    where
        R: Send + Sync + 'static,
    {
        self.resources = Some(Arc::new(resources));
        self
    }

    /// Configure the payload converter for this worker. It is threaded into the
    /// workflow executor and activity handlers so all workflow/activity code on
    /// this worker encodes and decodes through the same `DataConverter` seam.
    /// Defaults to JSON.
    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.data_converter = converter;
        self
    }
}

#[async_trait]
impl Worker for CadenceWorker {
    fn start(&self) -> Result<(), WorkerError> {
        let mut manager_lock = self.poller_manager.lock().unwrap();
        if manager_lock.is_some() {
            return Err(WorkerError::AlreadyStarted);
        }

        let mut poller_manager = PollerManager::new();

        // Worker-stop signal (Go's `WorkerStopChannel`): flipped to `true` on stop
        // so in-flight activities can wind down early, and the tracker used to
        // drain in-flight executions within `worker_stop_timeout` (issue #59).
        let (worker_stop_tx, worker_stop_rx) = tokio::sync::watch::channel(false);
        let task_tracker = poller_manager.task_tracker();

        // Create cache, bounded by LRU capacity and (optionally) idle expiration.
        // A process-wide `set_sticky_workflow_cache_size` overrides the per-worker
        // capacity for parity with Go's shared package-level cache.
        let cache_capacity = crate::config::sticky_workflow_cache_size()
            .unwrap_or(self.options.max_cached_workflows);
        let cache = Arc::new(
            WorkflowCache::new(cache_capacity).with_idle_ttl(self.options.sticky_cache_idle_ttl),
        );

        // Create local activity queue and executor
        let local_activity_queue = LocalActivityQueue::new();
        let local_activity_executor = LocalActivityExecutor::new(
            self.registry.clone(),
            local_activity_queue.clone(),
            self.resources.clone(),
        )
        .with_data_converter(self.data_converter.clone())
        .with_context_propagators(self.options.context_propagators.clone())
        .with_concurrency_limit(self.options.max_concurrent_local_activity_execution_size)
        .with_rate_limit(self.options.worker_local_activities_per_second)
        .with_task_tracker(task_tracker.clone())
        .with_worker_stop_channel(worker_stop_rx.clone());

        // Create executor
        let executor = Arc::new(
            WorkflowExecutor::new(
                self.registry.clone(),
                cache,
                self.options.clone(),
                self.task_list.clone(),
                local_activity_queue,
                self.resources.clone(),
            )
            .with_data_converter(self.data_converter.clone())
            .with_domain(self.domain.clone())
            // Full-history fetch on a sticky cache miss / stale-cache rebuild
            // (issues #127, #139).
            .with_service(self.service.clone()),
        );

        // Resolve the binary checksum sent on decision responses: per-worker
        // option, then process-level override, then computed md5 default (#118).
        let binary_checksum = self
            .options
            .binary_checksum
            .clone()
            .unwrap_or_else(crate::config::binary_checksum);

        // The worker's sticky task list, when sticky execution is enabled. The
        // same name is used to poll the sticky list (below) and to advertise the
        // sticky attributes on decision completions (#117), so the server routes
        // follow-up decision tasks back to this worker.
        let sticky_task_list = (!self.options.disable_sticky_execution)
            .then(|| format!("{}-{}-sticky", self.task_list, self.options.identity));

        // Create decision handler
        let mut decision_handler = DecisionTaskHandler::new(
            self.service.clone(),
            executor,
            self.options.identity.clone(),
            binary_checksum,
        );
        if let Some(sticky_task_list) = sticky_task_list.clone() {
            decision_handler =
                decision_handler.with_sticky(crate::handlers::decision::StickyConfig {
                    task_list: sticky_task_list,
                    schedule_to_start_timeout: self.options.sticky_schedule_to_start_timeout,
                });
        }
        let decision_handler = Arc::new(decision_handler);

        // The session environment (token bucket + resource task list) for the session
        // worker, if enabled. The resource id defaults to the worker identity so each
        // worker owns a distinct resource task list.
        let session_environment = if self.options.enable_session_worker {
            Some(crate::session::SessionEnvironment::new(
                self.options.identity.clone(),
                self.options.max_concurrent_session_execution_size,
            ))
        } else {
            None
        };

        // Create activity handler
        let mut activity_handler_builder = ActivityTaskHandler::new(
            self.service.clone(),
            self.registry.clone(),
            self.options.identity.clone(),
            self.resources.clone(),
        )
        .with_data_converter(self.data_converter.clone())
        .with_interceptors(self.options.interceptors.clone())
        .with_context_propagators(self.options.context_propagators.clone())
        .with_worker_stop_channel(worker_stop_rx.clone());
        if let Some(env) = &session_environment {
            activity_handler_builder =
                activity_handler_builder.with_session_environment(env.clone());
        }
        let activity_handler = Arc::new(activity_handler_builder);

        // Size the bounded execution pools so decision and activity tasks execute
        // up to their configured `max_concurrent_*_execution_size` ceilings —
        // decoupled from the poller count — rather than inline in the poll loop
        // (issue #57). This also publishes the concurrent-task quota gauge and
        // keeps the in-flight gauge accurate.
        poller_manager.with_concurrency_limits(
            self.options.max_concurrent_decision_task_execution_size,
            self.options.max_concurrent_activity_execution_size,
            &self.task_list,
        );

        // Wire graceful shutdown: fire the worker-stop signal on stop and bound the
        // drain of in-flight executions to `worker_stop_timeout` (issue #59).
        poller_manager.set_worker_stop_signal(worker_stop_tx);
        poller_manager.set_worker_stop_timeout(self.options.worker_stop_timeout);

        // Pace polling to the configured per-second limits (Go's
        // WorkerDecisionTasksPerSecond / WorkerActivitiesPerSecond). Unlimited by default.
        poller_manager.with_rate_limits(
            self.options.worker_decision_tasks_per_second,
            self.options.worker_activities_per_second,
        );

        // When auto-scaling is enabled, spawn the full max-poller pool up front and
        // let each scaler's resizable gate bound how many poll concurrently between
        // min and max. Otherwise use a fixed pool of the configured poller count.
        let autoscaler = &self.options.autoscaler;
        let (decision_poller_count, activity_poller_count) = if autoscaler.enabled {
            let decision_scaler = crate::autoscaler::PollerAutoScaler::new(
                autoscaler.min_pollers,
                autoscaler.max_pollers,
                autoscaler.target_poll_duration,
            );
            let activity_scaler = crate::autoscaler::PollerAutoScaler::new(
                autoscaler.min_pollers,
                autoscaler.max_pollers,
                autoscaler.target_poll_duration,
            );
            poller_manager.set_decision_scaler(decision_scaler);
            poller_manager.set_activity_scaler(activity_scaler);
            (autoscaler.max_pollers, autoscaler.max_pollers)
        } else {
            (
                self.options.max_concurrent_decision_task_pollers,
                self.options.max_concurrent_activity_task_pollers,
            )
        };

        // Create decision pollers (unless the workflow worker is disabled).
        if !self.options.disable_workflow_worker {
            for i in 0..decision_poller_count {
                let identity = format!("{}-decision-{}", self.options.identity, i);
                let mut poller = DecisionTaskPoller::new(
                    self.service.clone(),
                    &self.domain,
                    &self.task_list,
                    &identity,
                    decision_handler.clone(),
                );

                if let Some(sticky_task_list) = sticky_task_list.clone() {
                    poller = poller.with_sticky_task_list(sticky_task_list);
                }

                crate::metrics::incr(
                    crate::metrics::POLLER_START,
                    crate::metrics::TAG_TASK_LIST,
                    &self.task_list,
                );
                poller_manager.add_decision_poller(Arc::new(poller));
            }
        }

        // Create activity pollers (unless the activity worker is disabled).
        if !self.options.disable_activity_worker {
            for i in 0..activity_poller_count {
                let identity = format!("{}-activity-{}", self.options.identity, i);
                let poller = ActivityTaskPoller::new(
                    self.service.clone(),
                    &self.domain,
                    &self.task_list,
                    &identity,
                    activity_handler.clone(),
                )
                .with_task_list_activities_per_second(self.options.task_list_activities_per_second);
                crate::metrics::incr(
                    crate::metrics::POLLER_START,
                    crate::metrics::TAG_TASK_LIST,
                    &self.task_list,
                );
                poller_manager.add_activity_poller(Arc::new(poller));
            }
        }

        // Session worker: poll the creation task list (for internal session-creation
        // activities) and the host-specific resource task list (for the session's
        // activities). Both use the same handler, which special-cases the internal
        // activities and runs ordinary registered activities on the resource list.
        // Sessions run activities, so they require the activity worker — skip when it
        // is disabled.
        if let Some(env) = session_environment
            .as_ref()
            .filter(|_| !self.options.disable_activity_worker)
        {
            let creation_task_list = crabdance_workflow::session_creation_tasklist(&self.task_list);
            for (suffix, task_list) in [
                ("session-creation", creation_task_list),
                ("session-resource", env.resource_tasklist.clone()),
            ] {
                let identity = format!("{}-{}", self.options.identity, suffix);
                let poller = ActivityTaskPoller::new(
                    self.service.clone(),
                    &self.domain,
                    &task_list,
                    &identity,
                    activity_handler.clone(),
                );
                crate::metrics::incr(
                    crate::metrics::POLLER_START,
                    crate::metrics::TAG_TASK_LIST,
                    &task_list,
                );
                poller_manager.add_activity_poller(Arc::new(poller));
            }
        }

        // Spawn the local activity executor (part of the activity worker).
        if !self.options.disable_activity_worker {
            let executor_handle = tokio::spawn(async move {
                local_activity_executor.run().await;
            });
            poller_manager.add_join_handle(executor_handle);
        }

        // Start pollers
        poller_manager.start();

        *manager_lock = Some(poller_manager);
        Ok(())
    }

    async fn run(&self) -> Result<(), WorkerError> {
        self.start()?;

        info!("Worker started. Press Ctrl+C to stop.");

        // Block on the process interrupt signal, awaiting on the ambient Tokio
        // runtime (Go's `worker.Run` blocks on `getKillSignal()`). Either way —
        // signal delivered or the listener failing to install — fall through to
        // a graceful stop.
        match tokio::signal::ctrl_c().await {
            Ok(()) => info!("Received Ctrl+C, shutting down worker..."),
            Err(err) => error!(error = %err, "Unable to listen for shutdown signal"),
        }

        self.stop();

        Ok(())
    }

    fn stop(&self) {
        // Take the manager out under the lock, then release it before draining so
        // the (potentially `worker_stop_timeout`-long) shutdown does not hold the
        // mutex.
        let manager = self.poller_manager.lock().unwrap().take();
        let Some(mut manager) = manager else {
            return;
        };

        // The graceful drain awaits a timer (`worker_stop_timeout`) and a
        // notification, so it needs a Tokio runtime with time enabled. `stop()` is
        // a synchronous call that may be invoked from anywhere (e.g. the blocking
        // `run()` signal thread, or user code inside another runtime), so run the
        // drain on a dedicated current-thread runtime to avoid reentrant `block_on`
        // panics. The tracked tasks and abort handles it touches live on the
        // worker's original runtime and are runtime-agnostic.
        let drain = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build worker shutdown runtime");
            runtime.block_on(manager.stop());
        });
        if drain.join().is_err() {
            error!("worker shutdown drain thread panicked");
        }
    }
}

/// Sets the process-wide sticky workflow cache size (Go's
/// `SetStickyWorkflowCacheSize`). Workers started after this call size their
/// sticky cache to `cache_size`, overriding their per-worker
/// [`WorkerOptions::max_cached_workflows`]; already-running workers keep the
/// cache they built. Set it before starting workers.
pub fn set_sticky_workflow_cache_size(cache_size: usize) {
    crate::config::set_sticky_workflow_cache_size(cache_size);
}

/// Sets the process-wide binary checksum (Go's `SetBinaryChecksum`) sent on
/// every decision-task response by workers started afterwards. When unset, the
/// worker falls back to a hex-encoded md5 of the running executable.
pub fn set_binary_checksum(checksum: &str) {
    crate::config::set_binary_checksum(checksum);
}

#[cfg(test)]
mod tests {
    use crabdance_proto::workflow_service::{
        PollForActivityTaskRequest, PollForActivityTaskResponse, PollForDecisionTaskRequest,
        PollForDecisionTaskResponse,
    };

    use crate::registry::WorkflowRegistry;
    use crate::test_support::{Stubbed, WorkflowServiceStub};

    use super::*;

    /// A service whose polls always report "no work", so a started worker's poll
    /// loops spin quietly (no `unimplemented!` panics) while a test inspects it.
    #[derive(Default)]
    struct QuietService;

    #[async_trait]
    impl WorkflowServiceStub for QuietService {
        async fn poll_for_decision_task(
            &self,
            _request: PollForDecisionTaskRequest,
        ) -> Result<PollForDecisionTaskResponse, TransportError> {
            // Empty task token => the poller treats it as no work.
            Ok(PollForDecisionTaskResponse {
                task_token: Vec::new(),
                workflow_execution: None,
                workflow_type: None,
                history: None,
                previous_started_event_id: 0,
                started_event_id: 0,
                attempt: 0,
                backlog_count_hint: 0,
                queries: None,
                next_page_token: Some(Vec::new()),
                query: None,
                workflow_execution_task_list: None,
                scheduled_timestamp: None,
                started_timestamp: None,
                next_event_id: 0,
                total_history_bytes: 0,
            })
        }

        async fn poll_for_activity_task(
            &self,
            _request: PollForActivityTaskRequest,
        ) -> Result<PollForActivityTaskResponse, TransportError> {
            Ok(PollForActivityTaskResponse {
                task_token: Vec::new(),
                workflow_execution: None,
                activity_id: String::new(),
                activity_type: None,
                input: None,
                scheduled_timestamp: None,
                started_timestamp: None,
                schedule_to_close_timeout_seconds: None,
                start_to_close_timeout_seconds: None,
                heartbeat_timeout_seconds: None,
                attempt: 0,
                scheduled_timestamp_of_this_attempt: None,
                heartbeat_details: None,
                workflow_type: None,
                workflow_domain: None,
                header: None,
            })
        }
    }

    fn worker(options: WorkerOptions) -> CadenceWorker {
        CadenceWorker::new(
            "test-domain",
            "test-task-list",
            options,
            Arc::new(WorkflowRegistry::new()),
            Arc::new(Stubbed(QuietService)),
        )
    }

    /// The `(decision, activity)` poller counts a started worker registered.
    fn started_poller_counts(worker: &CadenceWorker) -> (usize, usize) {
        let guard = worker.poller_manager.lock().unwrap();
        guard
            .as_ref()
            .expect("worker must be started")
            .poller_counts()
    }

    #[tokio::test]
    async fn test_double_start_yields_already_started() {
        let worker = worker(WorkerOptions::default());
        worker.start().expect("first start succeeds");
        assert!(
            matches!(worker.start(), Err(WorkerError::AlreadyStarted)),
            "a second start must be rejected as AlreadyStarted"
        );
        worker.stop();
    }

    #[tokio::test]
    async fn test_disable_workflow_worker_skips_decision_pollers() {
        let options = WorkerOptions {
            disable_workflow_worker: true,
            ..Default::default()
        };
        let expected_activity = options.max_concurrent_activity_task_pollers;
        let worker = worker(options);
        worker.start().expect("start");

        let (decision, activity) = started_poller_counts(&worker);
        assert_eq!(
            decision, 0,
            "no decision pollers when the workflow worker is disabled"
        );
        assert_eq!(
            activity, expected_activity,
            "activity pollers are still created"
        );
        worker.stop();
    }

    #[tokio::test]
    async fn test_disable_activity_worker_skips_activity_pollers() {
        let options = WorkerOptions {
            disable_activity_worker: true,
            ..Default::default()
        };
        let expected_decision = options.max_concurrent_decision_task_pollers;
        let worker = worker(options);
        worker.start().expect("start");

        let (decision, activity) = started_poller_counts(&worker);
        assert_eq!(
            activity, 0,
            "no activity pollers when the activity worker is disabled"
        );
        assert_eq!(
            decision, expected_decision,
            "decision pollers are still created"
        );
        worker.stop();
    }

    #[tokio::test]
    async fn test_both_workers_enabled_creates_both_poller_sets() {
        let options = WorkerOptions::default();
        let (exp_decision, exp_activity) = (
            options.max_concurrent_decision_task_pollers,
            options.max_concurrent_activity_task_pollers,
        );
        let worker = worker(options);
        worker.start().expect("start");

        let (decision, activity) = started_poller_counts(&worker);
        assert_eq!(decision, exp_decision);
        assert_eq!(activity, exp_activity);
        worker.stop();
    }
}
