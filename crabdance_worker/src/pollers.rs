//! Task pollers for polling decision and activity tasks from Cadence server.
//!
//! This module provides the pollers that continuously poll for new tasks
//! from the Cadence server and dispatch them for processing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::time::interval;
use tracing::{debug, error, info, warn};

use crabdance_core::{CadenceError, TransportError};
use crabdance_proto::workflow_service::*;

use crate::autoscaler::{PollerAutoScaler, RateLimiter};
use crate::handlers::activity::ActivityTaskHandler;
use crate::handlers::decision::DecisionTaskHandler;
use crate::shutdown::TaskTracker;

/// Task poller trait
#[async_trait]
pub trait TaskPoller: Send + Sync {
    type Task: Send;
    type Response: Send;

    /// Poll for a new task
    async fn poll(&self) -> Result<Option<Self::Task>, TransportError>;

    /// Process a task
    async fn process(&self, task: Self::Task) -> Result<Self::Response, CadenceError>;
}

/// Decision task poller
pub struct DecisionTaskPoller {
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    domain: String,
    task_list: String,
    identity: String,
    binary_checksum: String,
    sticky_task_list: Option<String>,
    handler: Arc<DecisionTaskHandler>,
}

impl DecisionTaskPoller {
    pub fn new(
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
        domain: impl Into<String>,
        task_list: impl Into<String>,
        identity: impl Into<String>,
        handler: Arc<DecisionTaskHandler>,
    ) -> Self {
        Self {
            service,
            domain: domain.into(),
            task_list: task_list.into(),
            identity: identity.into(),
            binary_checksum: String::new(),
            sticky_task_list: None,
            handler,
        }
    }

    pub fn with_sticky_task_list(mut self, sticky_task_list: impl Into<String>) -> Self {
        self.sticky_task_list = Some(sticky_task_list.into());
        self
    }

    pub fn with_binary_checksum(mut self, checksum: impl Into<String>) -> Self {
        self.binary_checksum = checksum.into();
        self
    }

    /// Poll for decision task with sticky execution support
    async fn poll_decision_task(
        &self,
    ) -> Result<Option<PollForDecisionTaskResponse>, TransportError> {
        // Try sticky task list first if available
        if let Some(ref sticky) = self.sticky_task_list {
            let request = PollForDecisionTaskRequest {
                domain: self.domain.clone(),
                task_list: Some(crabdance_proto::shared::TaskList {
                    name: sticky.clone(),
                    kind: crabdance_proto::shared::TaskListKind::Sticky,
                }),
                identity: self.identity.clone(),
                binary_checksum: self.binary_checksum.clone(),
            };

            // Poll with shorter timeout for sticky queue
            match tokio::time::timeout(
                Duration::from_millis(500),
                self.service.poll_for_decision_task(request),
            )
            .await
            {
                Ok(Ok(response)) => return Ok(Some(response)),
                Ok(Err(_)) => {} // Error polling sticky, fall through to normal
                Err(_) => {}     // Timeout, fall through to normal
            }
        }

        // Poll normal task list
        let request = PollForDecisionTaskRequest {
            domain: self.domain.clone(),
            task_list: Some(crabdance_proto::shared::TaskList {
                name: self.task_list.clone(),
                kind: crabdance_proto::shared::TaskListKind::Normal,
            }),
            identity: self.identity.clone(),
            binary_checksum: self.binary_checksum.clone(),
        };

        match self.service.poll_for_decision_task(request).await {
            Ok(response) => {
                if response.task_token.is_empty() {
                    return Ok(None);
                }
                Ok(Some(response))
            }
            Err(e) => {
                // Log error and return None to continue polling
                tracing::error!("Error polling decision task: {}", e);
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl TaskPoller for DecisionTaskPoller {
    type Task = PollForDecisionTaskResponse;
    type Response = RespondDecisionTaskCompletedResponse;

    async fn poll(&self) -> Result<Option<Self::Task>, TransportError> {
        self.poll_decision_task().await
    }

    async fn process(&self, task: Self::Task) -> Result<Self::Response, CadenceError> {
        self.handler.handle(task).await
    }
}

/// Activity task poller
pub struct ActivityTaskPoller {
    service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    domain: String,
    task_list: String,
    identity: String,
    /// Server-side per-task-list activities/sec (Go's `TaskListActivitiesPerSecond`).
    /// `None` when unlimited.
    task_list_activities_per_second: Option<f64>,
    handler: Arc<ActivityTaskHandler>,
}

impl ActivityTaskPoller {
    pub fn new(
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
        domain: impl Into<String>,
        task_list: impl Into<String>,
        identity: impl Into<String>,
        handler: Arc<ActivityTaskHandler>,
    ) -> Self {
        Self {
            service,
            domain: domain.into(),
            task_list: task_list.into(),
            identity: identity.into(),
            task_list_activities_per_second: None,
            handler,
        }
    }

    /// Set the server-side per-task-list activity rate limit sent on each poll.
    /// Rates at or above the unlimited sentinel leave it unset.
    pub fn with_task_list_activities_per_second(mut self, rate: f64) -> Self {
        self.task_list_activities_per_second = if rate >= crate::autoscaler::UNLIMITED_RPS {
            None
        } else {
            Some(rate)
        };
        self
    }

    /// Poll for activity task
    async fn poll_activity_task(
        &self,
    ) -> Result<Option<PollForActivityTaskResponse>, TransportError> {
        debug!(task_list = %self.task_list, "polling activity task list");

        let request = PollForActivityTaskRequest {
            domain: self.domain.clone(),
            task_list: Some(crabdance_proto::shared::TaskList {
                name: self.task_list.clone(),
                kind: crabdance_proto::shared::TaskListKind::Normal,
            }),
            identity: self.identity.clone(),
            task_list_metadata: self.task_list_activities_per_second.map(|rate| {
                crabdance_proto::workflow_service::TaskListMetadata {
                    max_tasks_per_second: Some(rate),
                }
            }),
        };

        match self.service.poll_for_activity_task(request).await {
            Ok(response) => {
                if response.task_token.is_empty() {
                    return Ok(None);
                }
                info!(
                    task_list = %self.task_list,
                    activity_id = ?response.activity_id,
                    "received activity task"
                );
                Ok(Some(response))
            }
            Err(e) => {
                error!(
                    task_list = %self.task_list,
                    error = %e,
                    "error polling activity task list"
                );
                Ok(None)
            }
        }
    }
}

#[async_trait]
impl TaskPoller for ActivityTaskPoller {
    type Task = PollForActivityTaskResponse;
    type Response = RespondActivityTaskCompletedResponse;

    async fn poll(&self) -> Result<Option<Self::Task>, TransportError> {
        self.poll_activity_task().await
    }

    async fn process(&self, task: Self::Task) -> Result<Self::Response, CadenceError> {
        self.handler.handle(task).await
    }
}

use tokio::task::JoinHandle;

/// A bounded execution pool for one task category (decision or activity).
///
/// Decouples task *execution* from *polling*: a poller must acquire an execution
/// slot **before** it polls, so it never fetches a task the worker has no room to
/// run — that pre-poll acquisition is the back-pressure. The slot is held across
/// execution and released when the task finishes, so at most `capacity` tasks of
/// this category execute concurrently regardless of how many pollers are running.
/// One limiter is shared by all pollers of a category (cloning shares the
/// underlying semaphore), mirroring Go's `baseWorker` single `concurrency.TaskPermit`.
///
/// Without this, tasks executed inline in the poll loop and effective concurrency
/// was capped at the poller count (default 2) rather than the configured
/// `max_concurrent_*_execution_size` (default 1000) (issue #57).
#[derive(Clone)]
pub struct ConcurrencyLimiter {
    semaphore: Arc<Semaphore>,
    /// Live count of occupied slots, mirrored onto the in-flight gauge.
    in_flight: Arc<AtomicUsize>,
    task_list: Arc<str>,
    /// Worker category tag (`"decision"` / `"activity"`) for the gauges.
    worker_type: &'static str,
}

impl ConcurrencyLimiter {
    /// Build a limiter admitting `capacity` concurrent executions. A capacity of
    /// zero is clamped to one, since a permit-less semaphore would deadlock every
    /// poller. Publishes the quota gauge immediately.
    pub fn new(capacity: usize, task_list: impl Into<Arc<str>>, worker_type: &'static str) -> Self {
        let capacity = capacity.max(1);
        let task_list = task_list.into();
        crate::metrics::set_gauge_2(
            crate::metrics::CONCURRENT_TASK_QUOTA,
            crate::metrics::TAG_TASK_LIST,
            &task_list,
            crate::metrics::TAG_WORKER_TYPE,
            worker_type,
            capacity as f64,
        );
        Self {
            semaphore: Arc::new(Semaphore::new(capacity)),
            in_flight: Arc::new(AtomicUsize::new(0)),
            task_list,
            worker_type,
        }
    }

    /// Acquire an execution slot, awaiting one when the pool is saturated. The
    /// returned guard holds the slot until dropped and keeps the in-flight gauge
    /// accurate on both acquire and release. Returns `None` only if the semaphore
    /// has been closed (never in normal operation), signalling the caller to stop.
    async fn acquire(&self) -> Option<ExecutionSlot> {
        let permit = Arc::clone(&self.semaphore).acquire_owned().await.ok()?;
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.emit_in_flight(in_flight);
        Some(ExecutionSlot {
            _permit: permit,
            limiter: self.clone(),
        })
    }

    /// Current number of occupied execution slots (true in-flight count).
    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.in_flight.load(Ordering::SeqCst)
    }

    fn emit_in_flight(&self, value: usize) {
        crate::metrics::set_gauge_2(
            crate::metrics::CONCURRENT_TASK_IN_FLIGHT,
            crate::metrics::TAG_TASK_LIST,
            &self.task_list,
            crate::metrics::TAG_WORKER_TYPE,
            self.worker_type,
            value as f64,
        );
    }
}

/// RAII guard for one occupied execution slot. Holds the semaphore permit and, on
/// drop, decrements the in-flight count and re-emits the gauge, freeing the slot
/// so a parked poller may fetch its next task.
struct ExecutionSlot {
    _permit: OwnedSemaphorePermit,
    limiter: ConcurrencyLimiter,
}

impl Drop for ExecutionSlot {
    fn drop(&mut self) {
        let in_flight = self.limiter.in_flight.fetch_sub(1, Ordering::SeqCst) - 1;
        self.limiter.emit_in_flight(in_flight);
    }
}

/// Poller manager that runs multiple pollers.
///
/// Each poll loop paces itself through a [`RateLimiter`] (per-second poll limit)
/// and, when an [`PollerAutoScaler`] is attached, acquires a permit from the
/// scaler's resizable gate so the active poller count tracks the configured
/// min/max. Both default to no-ops (unlimited rate, no gate).
pub struct PollerManager {
    decision_pollers: Vec<Arc<DecisionTaskPoller>>,
    activity_pollers: Vec<Arc<ActivityTaskPoller>>,
    decision_rate_limiter: Arc<RateLimiter>,
    activity_rate_limiter: Arc<RateLimiter>,
    decision_concurrency: ConcurrencyLimiter,
    activity_concurrency: ConcurrencyLimiter,
    decision_scaler: Option<Arc<PollerAutoScaler>>,
    activity_scaler: Option<Arc<PollerAutoScaler>>,
    join_handles: Vec<JoinHandle<()>>,
    /// Tracks in-flight task executions (spawned by the poll loops and, when
    /// shared, the local-activity executor) so [`Self::stop`] can drain them.
    task_tracker: TaskTracker,
    /// Fired on stop so activities can observe shutdown (Go's `WorkerStopChannel`).
    worker_stop_signal: Option<watch::Sender<bool>>,
    /// Bounded drain window: how long [`Self::stop`] waits for in-flight
    /// executions before aborting them (Go's `WorkerStopTimeout`).
    worker_stop_timeout: Duration,
}

impl PollerManager {
    pub fn new() -> Self {
        Self {
            decision_pollers: Vec::new(),
            activity_pollers: Vec::new(),
            decision_rate_limiter: Arc::new(RateLimiter::new(crate::autoscaler::UNLIMITED_RPS)),
            activity_rate_limiter: Arc::new(RateLimiter::new(crate::autoscaler::UNLIMITED_RPS)),
            decision_concurrency: ConcurrencyLimiter::new(1000, "", "decision"),
            activity_concurrency: ConcurrencyLimiter::new(1000, "", "activity"),
            decision_scaler: None,
            activity_scaler: None,
            join_handles: Vec::new(),
            task_tracker: TaskTracker::new(),
            worker_stop_signal: None,
            worker_stop_timeout: Duration::ZERO,
        }
    }

    /// Share tracker used to drain in-flight executions on stop. Clone it into
    /// other subsystems (e.g. the local-activity executor) so they drain together.
    pub fn task_tracker(&self) -> TaskTracker {
        self.task_tracker.clone()
    }

    /// Provide the worker-stop signal fired on [`Self::stop`], letting activities
    /// observe shutdown through their context (Go's `WorkerStopChannel`).
    pub fn set_worker_stop_signal(&mut self, signal: watch::Sender<bool>) {
        self.worker_stop_signal = Some(signal);
    }

    /// Set the bounded drain window used on [`Self::stop`] (Go's `WorkerStopTimeout`).
    pub fn set_worker_stop_timeout(&mut self, timeout: Duration) {
        self.worker_stop_timeout = timeout;
    }

    /// Apply per-second poll rate limits (Go's `WorkerDecisionTasksPerSecond` /
    /// `WorkerActivitiesPerSecond`). Rates at or above the unlimited sentinel
    /// disable pacing.
    pub fn with_rate_limits(&mut self, decision_per_second: f64, activity_per_second: f64) {
        self.decision_rate_limiter = Arc::new(RateLimiter::new(decision_per_second));
        self.activity_rate_limiter = Arc::new(RateLimiter::new(activity_per_second));
    }

    /// Size the bounded execution pools from `max_concurrent_decision_task_execution_size`
    /// and `max_concurrent_activity_execution_size`. Each category shares one pool
    /// across all of its pollers, so these are the true ceilings on concurrent
    /// decision-task / activity execution (Go's `MaxConcurrent*ExecutionSize`).
    pub fn with_concurrency_limits(
        &mut self,
        decision_execution_size: usize,
        activity_execution_size: usize,
        task_list: &str,
    ) {
        self.decision_concurrency =
            ConcurrencyLimiter::new(decision_execution_size, task_list, "decision");
        self.activity_concurrency =
            ConcurrencyLimiter::new(activity_execution_size, task_list, "activity");
    }

    /// Attach a decision-poller auto-scaler. Its control loop is started in [`Self::start`].
    pub fn set_decision_scaler(&mut self, scaler: Arc<PollerAutoScaler>) {
        self.decision_scaler = Some(scaler);
    }

    /// Attach an activity-poller auto-scaler. Its control loop is started in [`Self::start`].
    pub fn set_activity_scaler(&mut self, scaler: Arc<PollerAutoScaler>) {
        self.activity_scaler = Some(scaler);
    }

    /// Add a decision task poller
    pub fn add_decision_poller(&mut self, poller: Arc<DecisionTaskPoller>) {
        self.decision_pollers.push(poller);
    }

    /// Add an activity task poller
    pub fn add_activity_poller(&mut self, poller: Arc<ActivityTaskPoller>) {
        self.activity_pollers.push(poller);
    }

    /// Add a join handle for a background task
    pub fn add_join_handle(&mut self, handle: tokio::task::JoinHandle<()>) {
        self.join_handles.push(handle);
    }

    /// Number of `(decision, activity)` pollers registered — used by worker
    /// tests to assert the `disable_workflow_worker` / `disable_activity_worker`
    /// gating without reaching into private fields.
    #[cfg(test)]
    pub(crate) fn poller_counts(&self) -> (usize, usize) {
        (self.decision_pollers.len(), self.activity_pollers.len())
    }

    /// Start all pollers
    pub fn start(&mut self) {
        // Start decision pollers
        for poller in &self.decision_pollers {
            let handle = spawn_poll_loop(
                Arc::clone(poller),
                self.decision_concurrency.clone(),
                Arc::clone(&self.decision_rate_limiter),
                self.decision_scaler.clone(),
                self.task_tracker.clone(),
                "decision",
            );
            self.join_handles.push(handle);
        }

        // Start activity pollers
        for poller in &self.activity_pollers {
            let handle = spawn_poll_loop(
                Arc::clone(poller),
                self.activity_concurrency.clone(),
                Arc::clone(&self.activity_rate_limiter),
                self.activity_scaler.clone(),
                self.task_tracker.clone(),
                "activity",
            );
            self.join_handles.push(handle);
        }

        // Start auto-scaler control loops (one each, even though several pollers
        // share a scaler).
        if let Some(scaler) = &self.decision_scaler {
            let scaler = Arc::clone(scaler);
            self.join_handles
                .push(tokio::spawn(async move { scaler.run().await }));
        }
        if let Some(scaler) = &self.activity_scaler {
            let scaler = Arc::clone(scaler);
            self.join_handles
                .push(tokio::spawn(async move { scaler.run().await }));
        }
    }

    /// Gracefully stop the worker (issue #59).
    ///
    /// 1. **Signal shutdown** so activities observing the worker-stop channel can
    ///    wind down early (Go's `WorkerStopChannel` closure).
    /// 2. **Stop the pollers** (and scalers / local-activity dispatch loop) by
    ///    aborting their handles. These only fetch and hand off work, so aborting
    ///    them halts new task intake without disturbing executions already in
    ///    flight — those are spawned onto the shared [`TaskTracker`], not these
    ///    handles.
    /// 3. **Drain** the in-flight executions, waiting up to `worker_stop_timeout`
    ///    for them to finish (Go's `AwaitWaitGroup(shutdownWG, shutdownTimeout)`).
    /// 4. **Abort** whatever is still running once the window elapses. (Go merely
    ///    stops waiting; tokio lets us cancel the stragglers.)
    pub async fn stop(&mut self) {
        // 1. Tell activities the worker is stopping.
        if let Some(signal) = &self.worker_stop_signal {
            let _ = signal.send(true);
        }

        // 2. Stop the pollers so no new tasks are fetched.
        for handle in &self.join_handles {
            handle.abort();
        }
        self.join_handles.clear();

        // 3. Drain in-flight executions within the stop timeout, then 4. abort.
        match tokio::time::timeout(self.worker_stop_timeout, self.task_tracker.wait_idle()).await {
            Ok(()) => {
                debug!("worker drained all in-flight tasks before the stop timeout");
            }
            Err(_) => {
                warn!(
                    timeout_ms = self.worker_stop_timeout.as_millis(),
                    remaining = self.task_tracker.len(),
                    "worker graceful shutdown timed out; aborting in-flight tasks"
                );
                self.task_tracker.abort_all();
            }
        }
    }
}

impl Default for PollerManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn one poller's loop, with task execution decoupled from polling.
///
/// Each iteration:
/// 1. **Acquire an execution slot** from the shared [`ConcurrencyLimiter`]
///    *before* polling. When the bounded pool is saturated the poller parks here
///    and stops fetching — this is the back-pressure, so a poll never returns a
///    task the worker cannot run (Go's `runPoller` waiting on
///    `concurrency.TaskPermit`).
/// 2. (Optionally) acquire an auto-scaler gate permit, then pace through the rate
///    limiter, then poll and record the poll latency for scaling.
/// 3. On a task, **spawn** execution onto a detached task holding the slot, and
///    immediately loop to fetch the next one (bounded only by free slots). On no
///    task or a poll error, the slot is released at the end of the iteration,
///    freeing capacity right away.
///
/// So the number of tasks executing concurrently is bounded by the pool capacity
/// (`max_concurrent_*_execution_size`), *not* by the poller count — several
/// pollers share one pool. The gate permit covers only the poll (mirroring Go's
/// `PollerPermit`, released right after the poll), so polling continues while
/// execution proceeds in the background.
///
/// # Ordering safety (decision tasks)
///
/// Spawning decision-task execution cannot interleave two decision tasks for the
/// same workflow execution: the server keeps at most one decision task
/// outstanding per execution and does not schedule the next until this worker
/// calls `RespondDecisionTaskCompleted` — which happens at the end of
/// `process` — so a subsequent poll cannot even return the next task until the
/// current one has finished responding. This mirrors Go's `baseWorker`, which
/// likewise spawns `go processTask` for the decision worker without a client-side
/// per-execution lock. (The sticky cache's per-entry mutex is not relied on for
/// this; it only guards the cache map.)
///
/// Spawned execution tasks are registered on the shared [`TaskTracker`] rather
/// than left fully detached: on worker stop the poll-loop handle is aborted (no
/// new tasks are fetched) while the tracker lets in-flight executions be drained
/// within `worker_stop_timeout` and then aborted (issue #59).
fn spawn_poll_loop<P>(
    poller: Arc<P>,
    concurrency: ConcurrencyLimiter,
    rate_limiter: Arc<RateLimiter>,
    scaler: Option<Arc<PollerAutoScaler>>,
    task_tracker: TaskTracker,
    kind: &'static str,
) -> JoinHandle<()>
where
    P: TaskPoller + 'static,
{
    let gate = scaler.as_ref().map(|s| s.gate());
    tokio::spawn(async move {
        let mut poll_interval = interval(Duration::from_millis(100));
        loop {
            poll_interval.tick().await;

            // Back-pressure: take an execution slot before polling. Parks here
            // when the pool is saturated, throttling the poller. The slot is held
            // until the task it fetches finishes executing (moved into the spawn
            // below); on no task / error it is dropped at the end of this
            // iteration, immediately freeing capacity.
            let slot = match concurrency.acquire().await {
                Some(slot) => slot,
                // The semaphore is never closed in normal operation; bail out of
                // the loop defensively if it ever is.
                None => break,
            };

            let _gate_permit = match &gate {
                Some(g) => Some(g.acquire().await),
                None => None,
            };
            rate_limiter.acquire().await;

            let started = std::time::Instant::now();
            let result = poller.poll().await;
            if let Some(s) = &scaler {
                s.record_poll(started.elapsed());
            }

            match result {
                Ok(Some(task)) => {
                    // Decouple execution from polling: run the task on its own
                    // spawned task, holding the execution slot for its whole
                    // lifetime and releasing it (slot drop) when it finishes. The
                    // poll loop is then free to fetch the next task as soon as
                    // another slot is available. The execution is registered on the
                    // shared task tracker so worker stop can drain it (issue #59).
                    let poller = Arc::clone(&poller);
                    task_tracker.spawn(async move {
                        if let Err(e) = poller.process(task).await {
                            error!(kind, error = %e, "error processing task");
                        }
                        drop(slot);
                    });
                }
                Ok(None) => {} // No task available; `slot` released at iteration end.
                Err(e) => {
                    error!(kind, error = %e, "error polling task");
                    // `slot` released at iteration end.
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autoscaler::UNLIMITED_RPS;
    use std::sync::atomic::AtomicUsize;

    /// A [`TaskPoller`] test double that hands out a fixed number of tasks and,
    /// for each one, tracks how many `process` calls are running concurrently
    /// (live count + high-water mark) while holding for `hold`. This lets a test
    /// observe the effective execution concurrency the poll loop achieves.
    struct CountingPoller {
        /// Tasks still to hand out; each successful poll consumes one.
        remaining: AtomicUsize,
        /// Tasks whose `process` has finished.
        completed: AtomicUsize,
        /// Executions currently inside `process`. Shared across pollers that pass a
        /// common counter, so it measures *aggregate* live concurrency.
        live: Arc<AtomicUsize>,
        /// Maximum observed value of `live` (peak concurrency), also shareable.
        high_water: Arc<AtomicUsize>,
        hold: Duration,
    }

    impl CountingPoller {
        fn new(total: usize, hold: Duration) -> Arc<Self> {
            Self::with_probe(
                total,
                hold,
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicUsize::new(0)),
            )
        }

        fn with_probe(
            total: usize,
            hold: Duration,
            live: Arc<AtomicUsize>,
            high_water: Arc<AtomicUsize>,
        ) -> Arc<Self> {
            Arc::new(Self {
                remaining: AtomicUsize::new(total),
                completed: AtomicUsize::new(0),
                live,
                high_water,
                hold,
            })
        }
    }

    #[async_trait]
    impl TaskPoller for CountingPoller {
        type Task = ();
        type Response = ();

        async fn poll(&self) -> Result<Option<()>, TransportError> {
            // Hand out one task if any remain; otherwise report "no task" after a
            // short pause so the loop does not busy-spin virtual time.
            loop {
                let cur = self.remaining.load(Ordering::SeqCst);
                if cur == 0 {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    return Ok(None);
                }
                if self
                    .remaining
                    .compare_exchange(cur, cur - 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    return Ok(Some(()));
                }
            }
        }

        async fn process(&self, _task: ()) -> Result<(), CadenceError> {
            let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
            self.high_water.fetch_max(now, Ordering::SeqCst);
            tokio::time::sleep(self.hold).await;
            self.live.fetch_sub(1, Ordering::SeqCst);
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Spin (yielding to the virtual clock) until `f` holds or a generous virtual
    /// deadline elapses, so a hang fails the test instead of blocking forever.
    async fn wait_until(mut f: impl FnMut() -> bool) {
        for _ in 0..100_000 {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("condition not met before deadline");
    }

    // A single poll loop with a pool capacity of M > 1 must run up to M tasks
    // concurrently even though there is only ONE poller: execution is decoupled
    // from polling, so concurrency tracks the pool size, not the poller count.
    // Under the old inline model one poller executed one task at a time (peak 1).
    #[tokio::test(start_paused = true)]
    async fn test_execution_decoupled_from_poller_count() {
        const LIMIT: usize = 3;
        const TOTAL: usize = 10;

        let poller = CountingPoller::new(TOTAL, Duration::from_secs(1));
        let concurrency = ConcurrencyLimiter::new(LIMIT, "tl", "activity");
        let rate_limiter = Arc::new(RateLimiter::new(UNLIMITED_RPS));

        let handle = spawn_poll_loop(
            Arc::clone(&poller),
            concurrency.clone(),
            rate_limiter,
            None,
            TaskTracker::new(),
            "activity",
        );

        wait_until(|| poller.completed.load(Ordering::SeqCst) >= TOTAL).await;

        assert_eq!(
            poller.high_water.load(Ordering::SeqCst),
            LIMIT,
            "peak concurrency must reach the pool capacity (not the poller count)"
        );
        assert_eq!(
            poller.completed.load(Ordering::SeqCst),
            TOTAL,
            "every task must eventually execute"
        );
        // The slot drops just after `process` records completion; wait for the
        // pool to drain before asserting the gauge returns to zero.
        wait_until(|| concurrency.in_flight() == 0).await;

        handle.abort();
    }

    // Many pollers sharing ONE bounded pool must never exceed the pool capacity:
    // at most M tasks execute concurrently across all pollers, and all tasks
    // still complete. This is the decision/activity worker shape (several pollers,
    // one shared `max_concurrent_*_execution_size`).
    #[tokio::test(start_paused = true)]
    async fn test_shared_pool_bounds_concurrency_across_pollers() {
        const LIMIT: usize = 3;
        const POLLERS: usize = 5;
        const PER_POLLER: usize = 4;

        let concurrency = ConcurrencyLimiter::new(LIMIT, "tl", "decision");
        // One shared probe across all pollers so `high_water` is the *aggregate*
        // peak concurrency, which the shared pool must bound to LIMIT.
        let live = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let pollers: Vec<Arc<CountingPoller>> = (0..POLLERS)
            .map(|_| {
                CountingPoller::with_probe(
                    PER_POLLER,
                    Duration::from_secs(1),
                    Arc::clone(&live),
                    Arc::clone(&high_water),
                )
            })
            .collect();

        let mut handles = Vec::new();
        for poller in &pollers {
            handles.push(spawn_poll_loop(
                Arc::clone(poller),
                concurrency.clone(),
                Arc::new(RateLimiter::new(UNLIMITED_RPS)),
                None,
                TaskTracker::new(),
                "decision",
            ));
        }

        wait_until(|| {
            pollers
                .iter()
                .all(|p| p.completed.load(Ordering::SeqCst) >= PER_POLLER)
        })
        .await;

        // The shared pool caps simultaneous executions across all pollers at
        // exactly LIMIT: peak aggregate concurrency reaches, but never exceeds, it.
        assert_eq!(
            high_water.load(Ordering::SeqCst),
            LIMIT,
            "aggregate peak concurrency must equal the shared pool capacity"
        );
        for p in &pollers {
            assert_eq!(p.completed.load(Ordering::SeqCst), PER_POLLER);
        }
        // Wait for the shared pool to drain before asserting the gauge is zero.
        wait_until(|| concurrency.in_flight() == 0).await;

        for h in handles {
            h.abort();
        }
    }

    // A capacity of zero must be clamped to one so pollers never deadlock on a
    // permit-less semaphore, and tasks still make progress serially.
    #[tokio::test(start_paused = true)]
    async fn test_zero_capacity_clamped_to_one() {
        let poller = CountingPoller::new(3, Duration::from_millis(100));
        let concurrency = ConcurrencyLimiter::new(0, "tl", "activity");

        let handle = spawn_poll_loop(
            Arc::clone(&poller),
            concurrency.clone(),
            Arc::new(RateLimiter::new(UNLIMITED_RPS)),
            None,
            TaskTracker::new(),
            "activity",
        );

        wait_until(|| poller.completed.load(Ordering::SeqCst) >= 3).await;
        assert_eq!(
            poller.high_water.load(Ordering::SeqCst),
            1,
            "clamped pool runs one task at a time"
        );

        handle.abort();
    }

    // Graceful shutdown, drain-completes path (issue #59): an in-flight execution
    // that finishes within `worker_stop_timeout` runs to completion, while
    // `stop()` also fires the worker-stop signal and halts the (fake) poller.
    #[tokio::test(start_paused = true)]
    async fn test_stop_drains_inflight_execution_within_timeout() {
        use std::sync::atomic::AtomicBool;

        let mut manager = PollerManager::new();
        manager.set_worker_stop_timeout(Duration::from_secs(30));
        let (stop_tx, stop_rx) = watch::channel(false);
        manager.set_worker_stop_signal(stop_tx);

        // A never-ending "poller" that must be aborted by stop() (otherwise the
        // test would hang below).
        manager.add_join_handle(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }));

        // An in-flight execution that finishes well within the 30s window.
        let completed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&completed);
        manager.task_tracker().spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            flag.store(true, Ordering::SeqCst);
        });

        manager.stop().await;

        assert!(*stop_rx.borrow(), "stop must fire the worker-stop signal");
        assert!(
            completed.load(Ordering::SeqCst),
            "an execution that finishes within the timeout must run to completion"
        );
    }

    // Graceful shutdown, drain-times-out path (issue #59): an execution that
    // outlives `worker_stop_timeout` is aborted at the deadline and never
    // completes; stop() returns promptly rather than waiting for the execution.
    #[tokio::test(start_paused = true)]
    async fn test_stop_aborts_inflight_execution_after_timeout() {
        use std::sync::atomic::AtomicBool;

        let mut manager = PollerManager::new();
        manager.set_worker_stop_timeout(Duration::from_secs(2));
        let (stop_tx, stop_rx) = watch::channel(false);
        manager.set_worker_stop_signal(stop_tx);

        // An execution that runs far longer than the 2s drain window.
        let completed = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&completed);
        manager.task_tracker().spawn(async move {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            flag.store(true, Ordering::SeqCst);
        });

        let start = tokio::time::Instant::now();
        manager.stop().await;
        let elapsed = start.elapsed();

        assert!(*stop_rx.borrow(), "stop must fire the worker-stop signal");
        assert!(
            !completed.load(Ordering::SeqCst),
            "work exceeding the drain window must be aborted, not completed"
        );
        // stop() waited only the drain window, not the full 3600s execution.
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(60),
            "stop must return at the drain deadline (elapsed {elapsed:?})"
        );
    }

    // ---- Poll-method behavior (issue #179) -------------------------------------

    mod poll_methods {
        use crabdance_proto::shared::{TaskListKind, WorkflowType};

        use crate::executor::cache::WorkflowCache;
        use crate::executor::workflow::WorkflowExecutor;
        use crate::handlers::activity::ActivityTaskHandler;
        use crate::handlers::decision::DecisionTaskHandler;
        use crate::local_activity_queue::LocalActivityQueue;
        use crate::registry::WorkflowRegistry;
        use crate::test_support::{Stubbed, WorkflowServiceStub};
        use crate::WorkerOptions;

        use super::*;

        /// A decision task carrying `token`; an empty token means "no work".
        fn decision_response(token: Vec<u8>) -> PollForDecisionTaskResponse {
            PollForDecisionTaskResponse {
                task_token: token,
                workflow_execution: None,
                workflow_type: Some(WorkflowType {
                    name: "Wf".to_string(),
                }),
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
            }
        }

        fn activity_response(token: Vec<u8>) -> PollForActivityTaskResponse {
            PollForActivityTaskResponse {
                task_token: token,
                workflow_execution: None,
                activity_id: "a-1".to_string(),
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
            }
        }

        type Service = Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>;

        fn decision_poller(service: Service, sticky: bool) -> DecisionTaskPoller {
            let registry = Arc::new(WorkflowRegistry::new());
            let executor = Arc::new(WorkflowExecutor::new(
                registry,
                Arc::new(WorkflowCache::new(1)),
                WorkerOptions::default(),
                "tl".to_string(),
                LocalActivityQueue::new(),
                None,
            ));
            let handler = Arc::new(DecisionTaskHandler::new(
                service.clone(),
                executor,
                "id".to_string(),
                "checksum".to_string(),
            ));
            let poller = DecisionTaskPoller::new(service, "domain", "tl", "id", handler);
            if sticky {
                poller.with_sticky_task_list("tl-sticky")
            } else {
                poller
            }
        }

        fn activity_poller(service: Service) -> ActivityTaskPoller {
            let handler = Arc::new(ActivityTaskHandler::new(
                service.clone(),
                Arc::new(WorkflowRegistry::new()),
                "id".to_string(),
                None,
            ));
            ActivityTaskPoller::new(service, "domain", "tl", "id", handler)
        }

        /// Errors on the sticky list, hands out a task on the normal list — the
        /// sticky-then-normal fallback in `poll_decision_task`.
        #[derive(Default)]
        struct StickyErrThenNormalTask;
        #[async_trait]
        impl WorkflowServiceStub for StickyErrThenNormalTask {
            async fn poll_for_decision_task(
                &self,
                request: PollForDecisionTaskRequest,
            ) -> Result<PollForDecisionTaskResponse, TransportError> {
                match request.task_list.map(|t| t.kind) {
                    Some(TaskListKind::Sticky) => {
                        Err(TransportError::InvalidEndpoint("sticky unavailable".into()))
                    }
                    _ => Ok(decision_response(vec![42])),
                }
            }
        }

        /// Every poll returns an empty task token ("no work").
        #[derive(Default)]
        struct EmptyToken;
        #[async_trait]
        impl WorkflowServiceStub for EmptyToken {
            async fn poll_for_decision_task(
                &self,
                _request: PollForDecisionTaskRequest,
            ) -> Result<PollForDecisionTaskResponse, TransportError> {
                Ok(decision_response(Vec::new()))
            }
            async fn poll_for_activity_task(
                &self,
                _request: PollForActivityTaskRequest,
            ) -> Result<PollForActivityTaskResponse, TransportError> {
                Ok(activity_response(Vec::new()))
            }
        }

        /// Every poll RPC fails.
        #[derive(Default)]
        struct PollErrors;
        #[async_trait]
        impl WorkflowServiceStub for PollErrors {
            async fn poll_for_decision_task(
                &self,
                _request: PollForDecisionTaskRequest,
            ) -> Result<PollForDecisionTaskResponse, TransportError> {
                Err(TransportError::InvalidEndpoint("poll failed".into()))
            }
            async fn poll_for_activity_task(
                &self,
                _request: PollForActivityTaskRequest,
            ) -> Result<PollForActivityTaskResponse, TransportError> {
                Err(TransportError::InvalidEndpoint("poll failed".into()))
            }
        }

        #[tokio::test]
        async fn test_sticky_error_falls_through_to_normal_list() {
            let service = Arc::new(Stubbed(StickyErrThenNormalTask));
            let poller = decision_poller(service, true);
            let task = poller
                .poll()
                .await
                .expect("a sticky error must not surface as fatal")
                .expect("the normal-list task must be returned after the sticky error");
            assert_eq!(task.task_token, vec![42], "the fallen-through normal task");
        }

        #[tokio::test]
        async fn test_empty_decision_token_is_benign_no_work() {
            let service = Arc::new(Stubbed(EmptyToken));
            let poller = decision_poller(service, false);
            let result = poller.poll().await.expect("empty token is not an error");
            assert!(
                result.is_none(),
                "an empty task token means no work, not a task"
            );
        }

        #[tokio::test]
        async fn test_decision_poll_error_is_swallowed_to_no_work() {
            let service = Arc::new(Stubbed(PollErrors));
            let poller = decision_poller(service, false);
            let result = poller
                .poll()
                .await
                .expect("a poll RPC error must be swallowed to Ok(None), not surfaced");
            assert!(result.is_none());
        }

        #[tokio::test]
        async fn test_empty_activity_token_is_benign_no_work() {
            let service = Arc::new(Stubbed(EmptyToken));
            let poller = activity_poller(service);
            let result = poller.poll().await.expect("empty token is not an error");
            assert!(result.is_none(), "an empty activity token means no work");
        }

        #[tokio::test]
        async fn test_activity_poll_error_is_swallowed_to_no_work() {
            let service = Arc::new(Stubbed(PollErrors));
            let poller = activity_poller(service);
            let result = poller
                .poll()
                .await
                .expect("a poll RPC error must be swallowed to Ok(None)");
            assert!(result.is_none());
        }
    }
}
