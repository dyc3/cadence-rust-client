//! In-memory workflow driver loop with a mock clock and a pluggable command resolver.
//!
//! This is the shared, in-process foundation that powers both the replay harness
//! (resolve commands from recorded history) and the unit-test suite (resolve by
//! running or mocking activities). It mirrors the production worker loop
//! (`crabdance_worker`'s executor): it drives the *real* [`WorkflowContext`] and
//! [`WorkflowDispatcher`] to "all tasks blocked", and — when the workflow is blocked
//! only on timers — auto-fires the earliest timer on a deterministic mock clock. This
//! is the Rust analogue of the Go client's `startMainLoop` / `autoFireNextTimer`.
//!
//! The seam is the existing [`CommandSink`] trait: every workflow operation
//! (`execute_activity`, `new_timer`, `execute_child_workflow`, signals, markers) is
//! submitted through it. Production supplies a server-backed sink; here
//! [`InMemoryCommandSink`] resolves timers against the mock clock, acknowledges
//! markers, and delegates everything else to a caller-supplied [`CommandResolver`].

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use serde::{Deserialize, Serialize};

use crabdance_core::WorkflowInfo;

use crate::commands::{StartTimerCommand, WorkflowCommand};
use crate::context::{CommandSink, ReplayState, WorkflowContext};
use crate::dispatcher::{WorkflowDispatcher, WorkflowTask};
use crate::future::DefaultWorkflowError;

/// Safety bound on driver iterations to surface a non-terminating workflow as a
/// clear panic rather than an infinite hang in a test.
const MAX_DRIVER_ITERATIONS: usize = 1_000_000;

/// An ordered, owned summary of a command submitted through the sink.
///
/// `WorkflowCommand` is not `Clone`, so the driver records this lightweight
/// projection of each submission. The recorded sequence is what the replay harness
/// asserts against history (the emitted-command sequence) and what the testsuite
/// inspects to verify a workflow scheduled the operations it was expected to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandRecord {
    ScheduleActivity {
        activity_id: String,
        activity_type: String,
    },
    ScheduleLocalActivity {
        activity_id: String,
        activity_type: String,
    },
    StartChildWorkflow {
        workflow_id: String,
        workflow_type: String,
    },
    StartTimer {
        timer_id: String,
        duration_millis: u128,
    },
    CancelTimer {
        timer_id: String,
    },
    RequestCancelActivity {
        activity_id: String,
    },
    RequestCancelLocalActivity {
        activity_id: String,
    },
    RequestCancelChildWorkflow {
        workflow_id: String,
    },
    SignalExternalWorkflow {
        workflow_id: String,
        signal_name: String,
    },
    RequestCancelExternalWorkflow {
        workflow_id: String,
    },
    RecordMarker {
        marker_name: String,
    },
    UpsertSearchAttributes {
        keys: Vec<String>,
    },
    ContinueAsNewWorkflow {
        workflow_type: String,
    },
    CompleteWorkflow,
    FailWorkflow,
    CancelWorkflow,
}

impl CommandRecord {
    fn from_command(command: &WorkflowCommand) -> Self {
        match command {
            WorkflowCommand::ScheduleActivity(c) => CommandRecord::ScheduleActivity {
                activity_id: c.activity_id.clone(),
                activity_type: c.activity_type.clone(),
            },
            WorkflowCommand::ScheduleLocalActivity(c) => CommandRecord::ScheduleLocalActivity {
                activity_id: c.activity_id.clone(),
                activity_type: c.activity_type.clone(),
            },
            WorkflowCommand::StartChildWorkflow(c) => CommandRecord::StartChildWorkflow {
                workflow_id: c.workflow_id.clone(),
                workflow_type: c.workflow_type.clone(),
            },
            WorkflowCommand::StartTimer(c) => CommandRecord::StartTimer {
                timer_id: c.timer_id.clone(),
                duration_millis: c.duration.as_millis(),
            },
            WorkflowCommand::CancelTimer(c) => CommandRecord::CancelTimer {
                timer_id: c.timer_id.clone(),
            },
            WorkflowCommand::RequestCancelActivity(c) => CommandRecord::RequestCancelActivity {
                activity_id: c.activity_id.clone(),
            },
            WorkflowCommand::RequestCancelLocalActivity(c) => {
                CommandRecord::RequestCancelLocalActivity {
                    activity_id: c.activity_id.clone(),
                }
            }
            WorkflowCommand::RequestCancelChildWorkflow(c) => {
                CommandRecord::RequestCancelChildWorkflow {
                    workflow_id: c.workflow_id.clone(),
                }
            }
            WorkflowCommand::SignalExternalWorkflow(c) => CommandRecord::SignalExternalWorkflow {
                workflow_id: c.workflow_id.clone(),
                signal_name: c.signal_name.clone(),
            },
            WorkflowCommand::RequestCancelExternalWorkflow(c) => {
                CommandRecord::RequestCancelExternalWorkflow {
                    workflow_id: c.workflow_id.clone(),
                }
            }
            WorkflowCommand::RecordMarker(c) => CommandRecord::RecordMarker {
                marker_name: c.marker_name.clone(),
            },
            WorkflowCommand::UpsertSearchAttributes(c) => CommandRecord::UpsertSearchAttributes {
                keys: c.search_attributes.iter().map(|(k, _)| k.clone()).collect(),
            },
            WorkflowCommand::ContinueAsNewWorkflow(c) => CommandRecord::ContinueAsNewWorkflow {
                workflow_type: c.workflow_type.clone(),
            },
            WorkflowCommand::CompleteWorkflow(_) => CommandRecord::CompleteWorkflow,
            WorkflowCommand::FailWorkflow(_) => CommandRecord::FailWorkflow,
            WorkflowCommand::CancelWorkflow(_) => CommandRecord::CancelWorkflow,
        }
    }
}

/// A deferred resolution body: invoked exactly once when virtual time reaches the
/// scheduled deadline, producing the operation's result at *delivery* time.
pub type DeferredResolution = Box<dyn FnOnce() -> Result<Vec<u8>, DefaultWorkflowError> + Send>;

/// How a [`CommandResolver`] resolves a single non-timer command.
pub enum Resolution {
    /// The command resolves immediately to this result. `Ok(bytes)` unblocks the
    /// awaiting workflow task with the given payload; `Err` fails the operation.
    Done(Result<Vec<u8>, DefaultWorkflowError>),
    /// The command resolves to this result only after `delay` of *virtual* time.
    /// The completion is scheduled on the driver's mock clock — exactly like a
    /// timer — so it interleaves deterministically with timers and with other
    /// delayed completions (deadline order, not scheduling order). Backs the
    /// testsuite's `.after(duration)` mock configuration.
    DelayedDone(std::time::Duration, Result<Vec<u8>, DefaultWorkflowError>),
    /// Like [`DelayedDone`](Resolution::DelayedDone), but the result is *computed*
    /// only when virtual time reaches the deadline: the closure runs at delivery
    /// time, after the mock clock has advanced past the delay. Backs mock `.runs`
    /// closures under `.after(duration)` (Go runs the mock fn after the wait) and
    /// delivery-time completion listeners.
    DelayedFn(std::time::Duration, DeferredResolution),
    /// The command blocks indefinitely (e.g. awaiting a signal that never arrives in
    /// this run). The driver will report [`DriverOutcome::Blocked`] once no timer can
    /// make further progress.
    Blocked,
}

/// Resolves the non-timer, non-marker commands a workflow submits during an
/// in-memory driver run.
///
/// Timers are resolved by the driver's mock clock and markers are acknowledged
/// automatically, so implementors only handle activities, local activities, child
/// workflows, external signals/cancels and continue-as-new. The replay harness
/// implements this by looking results up in recorded history; the testsuite
/// implements it by running or mocking activities.
pub trait CommandResolver: Send + Sync {
    fn resolve(&self, command: &WorkflowCommand) -> Resolution;
}

/// Blanket impl so a closure can be used directly as a resolver.
impl<F> CommandResolver for F
where
    F: Fn(&WorkflowCommand) -> Resolution + Send + Sync,
{
    fn resolve(&self, command: &WorkflowCommand) -> Resolution {
        self(command)
    }
}

struct TimerEntry {
    deadline_nanos: i64,
    fired: bool,
}

/// A callback to fire at an absolute mock-clock deadline (unix-epoch nanoseconds),
/// run against the workflow context — e.g. to deliver a signal at a workflow-time
/// offset. Backs the testsuite's `register_delayed_callback`.
pub type DelayedCallback = (i64, Box<dyn FnOnce(&WorkflowContext) + Send>);

/// Details of a continue-as-new emitted by the workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuedAsNew {
    pub workflow_type: String,
    pub input: Option<Vec<u8>>,
}

struct SinkInner {
    /// Current mock-clock time in unix-epoch nanoseconds.
    clock_nanos: i64,
    /// Pending and fired timers keyed by insertion order; deadline ties break by key
    /// so firing order is deterministic.
    timers: BTreeMap<u64, TimerEntry>,
    next_timer_key: u64,
    /// Ordered log of every submitted command.
    commands: Vec<CommandRecord>,
    /// Set when the workflow emits a `ContinueAsNewWorkflow` command. This is a terminal
    /// outcome: `continue_as_new` parks the root task forever after submitting, so
    /// without this the driver would otherwise mistake it for a blocked workflow.
    continued_as_new: Option<ContinuedAsNew>,
    /// Cancellation state for in-flight local-activity submissions, keyed by
    /// activity id. A `ScheduleLocalActivity` registers one when it is submitted
    /// (whether the resolver returns `Blocked` or a `Delayed*` completion), and a
    /// later `RequestCancelLocalActivity` flips it so the pending submission
    /// resolves with a cancelled error. First resolution wins: once cancelled, the
    /// underlying (possibly delayed) completion future is abandoned, so a delayed
    /// completion that later fires cannot double-resolve the workflow future.
    la_cancels: HashMap<String, Arc<LaCancelState>>,
}

/// Shared cancel latch for one in-flight local-activity submission in the
/// in-memory driver (the analogue of the worker's per-task cancellation token).
#[derive(Default)]
struct LaCancelState {
    cancelled: AtomicBool,
    waker: Mutex<Option<Waker>>,
}

impl LaCancelState {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

/// A [`CommandSink`] that resolves timers against a mock clock, acknowledges markers,
/// and delegates all other commands to a [`CommandResolver`].
pub struct InMemoryCommandSink {
    inner: Arc<Mutex<SinkInner>>,
    resolver: Arc<dyn CommandResolver>,
}

impl InMemoryCommandSink {
    fn new(start_nanos: i64, resolver: Arc<dyn CommandResolver>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SinkInner {
                clock_nanos: start_nanos,
                timers: BTreeMap::new(),
                next_timer_key: 0,
                commands: Vec::new(),
                continued_as_new: None,
                la_cancels: HashMap::new(),
            })),
            resolver,
        }
    }

    /// The ordered sequence of commands submitted so far.
    pub fn recorded_commands(&self) -> Vec<CommandRecord> {
        self.inner.lock().unwrap().commands.clone()
    }

    /// Current mock-clock time in unix-epoch nanoseconds.
    pub fn clock_nanos(&self) -> i64 {
        self.inner.lock().unwrap().clock_nanos
    }

    /// The earliest unfired timer as `(key, deadline_nanos)`, if any.
    fn earliest_unfired_timer(&self) -> Option<(u64, i64)> {
        let inner = self.inner.lock().unwrap();
        inner
            .timers
            .iter()
            .filter(|(_, t)| !t.fired)
            .min_by_key(|(key, t)| (t.deadline_nanos, **key))
            .map(|(key, t)| (*key, t.deadline_nanos))
    }

    /// The continue-as-new the workflow emitted, if any (a terminal outcome).
    fn continued_as_new(&self) -> Option<ContinuedAsNew> {
        self.inner.lock().unwrap().continued_as_new.clone()
    }

    /// Fire the given timer and advance the mock clock to `new_clock_nanos`.
    fn fire_timer(&self, key: u64, new_clock_nanos: i64) {
        let mut inner = self.inner.lock().unwrap();
        inner.clock_nanos = new_clock_nanos;
        if let Some(timer) = inner.timers.get_mut(&key) {
            timer.fired = true;
        }
    }

    /// Advance the mock clock without firing a timer (used when a delayed callback,
    /// not a timer, is the next event).
    fn set_clock_nanos(&self, new_clock_nanos: i64) {
        self.inner.lock().unwrap().clock_nanos = new_clock_nanos;
    }

    /// Schedule `compute` on the mock clock: it reuses the timer table, so the
    /// driver's auto-fire loop delivers it at its virtual deadline, interleaved
    /// with real timers in deadline order. The closure runs when the deadline
    /// fires (delivery time), not when the command was submitted.
    fn schedule_deferred(
        &self,
        delay: std::time::Duration,
        compute: DeferredResolution,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>> {
        let key = {
            let mut inner = self.inner.lock().unwrap();
            let key = inner.next_timer_key;
            inner.next_timer_key += 1;
            let deadline = inner.clock_nanos.saturating_add(delay.as_nanos() as i64);
            inner.timers.insert(
                key,
                TimerEntry {
                    deadline_nanos: deadline,
                    fired: false,
                },
            );
            key
        };
        Box::pin(DelayedResolutionFuture {
            inner: self.inner.clone(),
            key,
            compute: Some(compute),
        })
    }
}

impl CommandSink for InMemoryCommandSink {
    fn submit(
        &self,
        command: WorkflowCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>> {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.commands.push(CommandRecord::from_command(&command));
        }

        match command {
            WorkflowCommand::StartTimer(StartTimerCommand { duration, .. }) => {
                let key = {
                    let mut inner = self.inner.lock().unwrap();
                    let key = inner.next_timer_key;
                    inner.next_timer_key += 1;
                    let deadline = inner.clock_nanos.saturating_add(duration.as_nanos() as i64);
                    inner.timers.insert(
                        key,
                        TimerEntry {
                            deadline_nanos: deadline,
                            fired: false,
                        },
                    );
                    key
                };
                Box::pin(InMemoryTimerFuture {
                    inner: self.inner.clone(),
                    key,
                })
            }
            // Cancelling a timer is a deterministic acknowledgement in an in-memory run:
            // the paired `CancellableTimer` future resolves as cancelled from its own
            // flag, so the pending `TimerEntry` is simply abandoned (harmless — it only
            // ever advances the mock clock if later fired). Recorded above so
            // `recorded_commands` reflects the cancellation.
            WorkflowCommand::CancelTimer(_) => Box::pin(async { Ok(Vec::new()) }),
            // Requesting activity cancellation is a deterministic acknowledgement in an
            // in-memory run: the paired `CancellableActivity` future resolves from its own
            // `wait_for_cancellation` flag (immediately, when false), and the in-flight
            // schedule is simply abandoned. Recorded above so `recorded_commands` reflects
            // the cancellation request.
            WorkflowCommand::RequestCancelActivity(_) => Box::pin(async { Ok(Vec::new()) }),
            // A local activity is resolved by the caller's resolver just like any
            // other command, but wrapped so a later `RequestCancelLocalActivity`
            // can resolve the pending submission with a cancelled error (the
            // in-memory analogue of the worker cancelling the running attempt).
            WorkflowCommand::ScheduleLocalActivity(ref cmd) => {
                let activity_id = cmd.activity_id.clone();
                let state = {
                    let mut inner = self.inner.lock().unwrap();
                    let state = Arc::new(LaCancelState::default());
                    inner.la_cancels.insert(activity_id, state.clone());
                    state
                };
                let inner: Pin<Box<dyn Future<Output = _> + Send>> = match self
                    .resolver
                    .resolve(&command)
                {
                    Resolution::Done(result) => Box::pin(async move { result }),
                    Resolution::DelayedDone(delay, result) => {
                        self.schedule_deferred(delay, Box::new(move || result))
                    }
                    Resolution::DelayedFn(delay, compute) => self.schedule_deferred(delay, compute),
                    Resolution::Blocked => Box::pin(std::future::pending()),
                };
                Box::pin(CancellableLocalActivityFuture { state, inner })
            }
            // Requesting local-activity cancellation flips the pending submission's
            // cancel latch (set when it was scheduled) so its future resolves with a
            // cancelled error, then acknowledges. Recorded above so
            // `recorded_commands` reflects the cancellation.
            WorkflowCommand::RequestCancelLocalActivity(ref cmd) => {
                let state = self
                    .inner
                    .lock()
                    .unwrap()
                    .la_cancels
                    .get(&cmd.activity_id)
                    .cloned();
                if let Some(state) = state {
                    state.cancel();
                }
                Box::pin(async { Ok(Vec::new()) })
            }
            // Requesting child-workflow cancellation is likewise a deterministic
            // acknowledgement in an in-memory run: the paired future resolves from its
            // own `wait_for_cancellation` flag, and the in-flight start is abandoned.
            WorkflowCommand::RequestCancelChildWorkflow(_) => Box::pin(async { Ok(Vec::new()) }),
            // Markers (side effects, mutable side effects, version) and search-attribute
            // upserts are deterministic acknowledgements in an in-memory run.
            WorkflowCommand::RecordMarker(_) | WorkflowCommand::UpsertSearchAttributes(_) => {
                Box::pin(async { Ok(Vec::new()) })
            }
            // Continue-as-new is terminal: record it (the workflow then parks forever)
            // and acknowledge so the submitting `.await` resolves.
            WorkflowCommand::ContinueAsNewWorkflow(c) => {
                let mut inner = self.inner.lock().unwrap();
                inner.continued_as_new = Some(ContinuedAsNew {
                    workflow_type: c.workflow_type,
                    input: c.input,
                });
                Box::pin(async { Ok(Vec::new()) })
            }
            other => match self.resolver.resolve(&other) {
                Resolution::Done(result) => Box::pin(async move { result }),
                // A pre-computed result delivered at its virtual deadline.
                Resolution::DelayedDone(delay, result) => {
                    self.schedule_deferred(delay, Box::new(move || result))
                }
                // A result computed at its virtual deadline (delivery time).
                Resolution::DelayedFn(delay, compute) => self.schedule_deferred(delay, compute),
                Resolution::Blocked => Box::pin(std::future::pending()),
            },
        }
    }
}

/// Future returned for a timer submission; resolves once the driver fires the timer.
struct InMemoryTimerFuture {
    inner: Arc<Mutex<SinkInner>>,
    key: u64,
}

impl Future for InMemoryTimerFuture {
    type Output = Result<Vec<u8>, DefaultWorkflowError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.inner.lock().unwrap();
        match inner.timers.get(&self.key) {
            Some(timer) if timer.fired => Poll::Ready(Ok(Vec::new())),
            _ => Poll::Pending,
        }
    }
}

/// Future returned for a [`Resolution::DelayedDone`] / [`Resolution::DelayedFn`];
/// runs the deferred body and resolves with its result once the driver fires the
/// backing mock-clock deadline — so the body executes at *delivery* time, after
/// the clock has advanced.
struct DelayedResolutionFuture {
    inner: Arc<Mutex<SinkInner>>,
    key: u64,
    compute: Option<DeferredResolution>,
}

impl Future for DelayedResolutionFuture {
    type Output = Result<Vec<u8>, DefaultWorkflowError>;

    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let fired = {
            let inner = this.inner.lock().unwrap();
            matches!(inner.timers.get(&this.key), Some(timer) if timer.fired)
        };
        if fired {
            let compute = this
                .compute
                .take()
                .expect("DelayedResolutionFuture polled after completion");
            Poll::Ready(compute())
        } else {
            Poll::Pending
        }
    }
}

/// Wraps a pending local-activity submission so a `RequestCancelLocalActivity`
/// can resolve it with a cancelled error. The workflow-side [`ScopedOpFuture`]
/// for a local activity uses `wait_for_cancellation = true`, so it resolves only
/// from this completion — mirroring the worker, where the cancelled attempt's
/// result flows back through the marker/oneshot path rather than resolving the
/// future eagerly on the cancel request itself.
///
/// [`ScopedOpFuture`]: crate::cancel_scope
struct CancellableLocalActivityFuture {
    state: Arc<LaCancelState>,
    inner: Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>>,
}

impl Future for CancellableLocalActivityFuture {
    type Output = Result<Vec<u8>, DefaultWorkflowError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        // Cancellation wins over a not-yet-ready completion: once the latch is
        // set, resolve cancelled and abandon the (possibly delayed) inner future
        // so it can never double-fire.
        if this.state.cancelled.load(Ordering::SeqCst) {
            return Poll::Ready(Err(crate::future::WorkflowError::cancelled()));
        }
        match this.inner.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(result),
            Poll::Pending => {
                // Park so a cross-task `RequestCancelLocalActivity` re-polls us.
                *this.state.waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

/// The result of driving a workflow with [`WorkflowDriver::run`].
#[derive(Debug)]
pub enum DriverOutcome {
    /// The workflow's root task completed with this result.
    Completed(Result<Vec<u8>, DefaultWorkflowError>),
    /// The workflow terminated by continuing as new (a terminal outcome, not a block).
    ContinuedAsNew(ContinuedAsNew),
    /// The workflow is blocked on an external event (e.g. a signal) that this run
    /// will never deliver, with no timer left to fire.
    Blocked,
}

impl DriverOutcome {
    /// Returns the completion result, or `None` if the run continued-as-new or blocked.
    pub fn into_completed(self) -> Option<Result<Vec<u8>, DefaultWorkflowError>> {
        match self {
            DriverOutcome::Completed(result) => Some(result),
            DriverOutcome::ContinuedAsNew(_) | DriverOutcome::Blocked => None,
        }
    }

    pub fn is_blocked(&self) -> bool {
        matches!(self, DriverOutcome::Blocked)
    }

    /// The continue-as-new details if the workflow terminated by continuing as new.
    pub fn continued_as_new(&self) -> Option<&ContinuedAsNew> {
        match self {
            DriverOutcome::ContinuedAsNew(c) => Some(c),
            _ => None,
        }
    }
}

/// Drives a real [`WorkflowContext`] / [`WorkflowDispatcher`] to completion in-process.
///
/// Build it with a [`CommandResolver`], optionally configure the [`context`](Self::context)
/// (seed replay caches, set replay mode, register query handlers), then [`run`](Self::run)
/// the workflow future.
pub struct WorkflowDriver {
    context: WorkflowContext,
    dispatcher: Arc<Mutex<WorkflowDispatcher>>,
    sink: Arc<InMemoryCommandSink>,
}

impl WorkflowDriver {
    /// Create a driver for `workflow_info`, resolving commands with `resolver`.
    ///
    /// The mock clock starts at `workflow_info.start_time`.
    pub fn new(workflow_info: WorkflowInfo, resolver: Arc<dyn CommandResolver>) -> Self {
        let start_nanos = workflow_info.start_time.timestamp_nanos_opt().unwrap_or(0);
        let sink = Arc::new(InMemoryCommandSink::new(start_nanos, resolver));

        let context = WorkflowContext::with_replay_state(
            workflow_info,
            sink.clone() as Arc<dyn CommandSink>,
            ReplayState::empty(start_nanos),
            None,
        );

        let dispatcher = Arc::new(Mutex::new(WorkflowDispatcher::new()));
        context.set_dispatcher(dispatcher.clone());

        Self {
            context,
            dispatcher,
            sink,
        }
    }

    /// A clone of the workflow context to pass to the workflow function. Use it to
    /// seed replay state (`set_replay_mode`, `set_change_versions`, …) before `run`.
    pub fn context(&self) -> WorkflowContext {
        self.context.clone()
    }

    /// Access the in-memory sink (recorded commands, mock-clock time).
    pub fn sink(&self) -> &InMemoryCommandSink {
        &self.sink
    }

    /// The ordered sequence of commands the workflow has submitted.
    pub fn recorded_commands(&self) -> Vec<CommandRecord> {
        self.sink.recorded_commands()
    }

    /// Current mock-clock time in unix-epoch nanoseconds.
    pub fn now_nanos(&self) -> i64 {
        self.sink.clock_nanos()
    }

    /// Run `root` (the workflow function applied to [`context`](Self::context)) to
    /// completion, auto-firing timers on the mock clock whenever the workflow blocks
    /// solely on them.
    pub fn run<F>(&self, root: F) -> DriverOutcome
    where
        F: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
    {
        self.run_with_callbacks(root, Vec::new())
    }

    /// Like [`run`](Self::run), but also fires `callbacks` at their scheduled mock-clock
    /// deadlines, interleaved with timers. Each callback runs against the workflow
    /// context (e.g. to deliver a signal) when virtual time reaches its deadline,
    /// advancing the clock if needed — the testsuite's `register_delayed_callback`.
    ///
    /// At each blocked step the earliest pending event (timer or callback) fires;
    /// callbacks win ties so a signal delivered at time T is visible to any timer-driven
    /// logic that also wakes at T.
    pub fn run_with_callbacks<F>(&self, root: F, callbacks: Vec<DelayedCallback>) -> DriverOutcome
    where
        F: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
    {
        // Order callbacks by deadline; fired front-to-back.
        let mut pending: VecDeque<DelayedCallback> = {
            let mut v = callbacks;
            v.sort_by_key(|(deadline, _)| *deadline);
            v.into()
        };

        {
            let mut dispatcher = self.dispatcher.lock().unwrap();
            dispatcher.spawn_task(WorkflowTask::new(0, "root".to_string(), root));
        }

        for _ in 0..MAX_DRIVER_ITERATIONS {
            let all_done = {
                let mut dispatcher = self.dispatcher.lock().unwrap();
                // The driver resolves timers/activities by mutating the sink's shared
                // state (e.g. `fire_timer` flips a `fired` flag the timer future
                // re-polls) without invoking the parked task's waker, and delivers
                // signals via callbacks the same way. Re-arm every task before each
                // pump so a task blocked on such a primitive is re-polled once the
                // external step that could unblock it has been applied. The wake-driven
                // settling *within* `execute_until_all_blocked` is unaffected.
                dispatcher.rearm_all();
                dispatcher
                    .execute_until_all_blocked()
                    .expect("dispatcher should not already be executing")
            };

            if all_done {
                let dispatcher = self.dispatcher.lock().unwrap();
                let result_any = dispatcher
                    .get_task_result(0)
                    .expect("root task result missing after completion");
                let result = *result_any
                    .downcast::<Result<Vec<u8>, DefaultWorkflowError>>()
                    .expect("root task output must be Result<Vec<u8>, DefaultWorkflowError>");
                return DriverOutcome::Completed(result);
            }

            // Continue-as-new is terminal: the root task parks forever after emitting
            // the command, so treat it as a completed (continued) run rather than blocked.
            if let Some(continued) = self.sink.continued_as_new() {
                return DriverOutcome::ContinuedAsNew(continued);
            }

            // Blocked: fire the earliest pending event — a delayed callback or a timer,
            // whichever is due first (callbacks win ties).
            let next_timer = self.sink.earliest_unfired_timer();
            let next_callback_deadline = pending.front().map(|(d, _)| *d);

            let fire_callback = match (next_callback_deadline, next_timer) {
                (Some(cb), Some((_, timer))) => cb <= timer,
                (Some(_), None) => true,
                _ => false,
            };

            if fire_callback {
                let (deadline, callback) = pending.pop_front().expect("callback present");
                let new_clock = deadline.max(self.sink.clock_nanos());
                self.sink.set_clock_nanos(new_clock);
                self.context.set_current_time_nanos(new_clock);
                callback(&self.context);
                continue;
            }

            if let Some((key, deadline)) = next_timer {
                let new_clock = deadline.max(self.sink.clock_nanos());
                self.sink.fire_timer(key, new_clock);
                self.context.set_current_time_nanos(new_clock);
                continue;
            }

            // No timer or callback can make progress: blocked on external input.
            return DriverOutcome::Blocked;
        }

        panic!(
            "workflow driver exceeded {} iterations; the workflow may not terminate",
            MAX_DRIVER_ITERATIONS
        );
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use chrono::Utc;
    use crabdance_core::{WorkflowExecution, WorkflowType};

    use super::*;

    fn test_workflow_info() -> WorkflowInfo {
        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: "wf-1".to_string(),
                run_id: "run-1".to_string(),
            },
            workflow_type: WorkflowType {
                name: "TestWorkflow".to_string(),
            },
            task_list: "test-tl".to_string(),
            start_time: Utc::now(),
            execution_start_to_close_timeout: Duration::from_secs(3600),
            task_start_to_close_timeout: Duration::from_secs(10),
            attempt: 1,
            continued_execution_run_id: None,
            parent_workflow_execution: None,
            cron_schedule: None,
            memo: None,
            search_attributes: None,
            domain: String::new(),
            original_run_id: None,
            parent_workflow_domain: None,
            retry_policy: None,
            first_execution_run_id: None,
            binary_checksum: None,
            decision_started_event_id: 0,
            history_bytes_server: 0,
            history_count: 0,
            total_history_bytes: 0,
            last_completion_result: None,
        }
    }

    /// A resolver that returns the activity type's name bytes as the result.
    fn echo_resolver() -> Arc<dyn CommandResolver> {
        Arc::new(|command: &WorkflowCommand| match command {
            WorkflowCommand::ScheduleActivity(c) => {
                Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
            }
            _ => Resolution::Blocked,
        })
    }

    #[test]
    fn runs_workflow_to_completion() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let result = ctx
                .execute_activity("greet", None, Default::default())
                .await?;
            Ok(result)
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(result, b"greet".to_vec());
    }

    #[test]
    fn auto_fires_timer_on_mock_clock() {
        let info = test_workflow_info();
        let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
        let driver = WorkflowDriver::new(info, echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            ctx.sleep(Duration::from_secs(60)).await;
            // After the timer fires, deterministic time has advanced by the duration.
            let now = ctx.now().timestamp_nanos_opt().unwrap();
            Ok(now.to_string().into_bytes())
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        let observed: i64 = String::from_utf8(result).unwrap().parse().unwrap();
        assert_eq!(
            observed,
            start_nanos + Duration::from_secs(60).as_nanos() as i64
        );
    }

    #[test]
    fn delayed_resolution_fires_on_mock_clock_and_advances_time() {
        let info = test_workflow_info();
        let start_nanos = info.start_time.timestamp_nanos_opt().unwrap();
        // Every activity completes 30s of virtual time after it is scheduled.
        let resolver: Arc<dyn CommandResolver> =
            Arc::new(|command: &WorkflowCommand| match command {
                WorkflowCommand::ScheduleActivity(_) => {
                    Resolution::DelayedDone(Duration::from_secs(30), Ok(b"late".to_vec()))
                }
                _ => Resolution::Blocked,
            });
        let driver = WorkflowDriver::new(info, resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let result = ctx
                .execute_activity("slow", None, Default::default())
                .await?;
            assert_eq!(result, b"late".to_vec());
            Ok(ctx
                .now()
                .timestamp_nanos_opt()
                .unwrap()
                .to_string()
                .into_bytes())
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        let observed: i64 = String::from_utf8(result).unwrap().parse().unwrap();
        assert_eq!(
            observed,
            start_nanos + Duration::from_secs(30).as_nanos() as i64,
            "the delayed completion must advance the mock clock by its delay"
        );
    }

    #[test]
    fn delayed_fn_resolution_computes_at_delivery_time_not_schedule_time() {
        // The DelayedFn body must run when the virtual deadline fires (delivery),
        // not when the command is scheduled: a 2s timer that logs before the 5s
        // delayed body proves the ordering.
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let log_resolver = log.clone();
        let resolver: Arc<dyn CommandResolver> =
            Arc::new(move |command: &WorkflowCommand| match command {
                WorkflowCommand::ScheduleActivity(_) => {
                    let log = log_resolver.clone();
                    Resolution::DelayedFn(
                        Duration::from_secs(5),
                        Box::new(move || {
                            log.lock().unwrap().push("computed");
                            Ok(b"late".to_vec())
                        }),
                    )
                }
                _ => Resolution::Blocked,
            });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let log_wf = log.clone();
        let outcome = driver.run(async move {
            let activity = ctx.execute_activity("slow", None, Default::default());
            let timer = ctx.sleep(Duration::from_secs(2));
            futures::pin_mut!(activity, timer);
            let activity = match futures::future::select(timer, activity).await {
                futures::future::Either::Left((_, activity)) => {
                    log_wf.lock().unwrap().push("timer");
                    activity
                }
                futures::future::Either::Right(_) => panic!("5s activity must not beat 2s timer"),
            };
            let result = activity.await?;
            assert_eq!(result, b"late".to_vec());
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *log.lock().unwrap(),
            vec!["timer", "computed"],
            "the deferred body must run at delivery time (after the 2s timer), \
             not when the activity was scheduled"
        );
    }

    #[test]
    fn delayed_resolution_interleaves_with_timers_in_deadline_order() {
        // Activity completes at +5s (virtual); a 2s timer must beat it and a 10s
        // timer must lose to it.
        let resolver: Arc<dyn CommandResolver> =
            Arc::new(|command: &WorkflowCommand| match command {
                WorkflowCommand::ScheduleActivity(_) => {
                    Resolution::DelayedDone(Duration::from_secs(5), Ok(Vec::new()))
                }
                _ => Resolution::Blocked,
            });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let mut order = Vec::new();

            let activity = ctx.execute_activity("slow", None, Default::default());
            let short_timer = ctx.new_timer(Duration::from_secs(2));
            futures::pin_mut!(activity, short_timer);
            match futures::future::select(activity, short_timer).await {
                futures::future::Either::Left(_) => order.push("activity"),
                futures::future::Either::Right((_, activity)) => {
                    order.push("short-timer");
                    // Drain the activity so the next race starts clean.
                    let _ = activity.await;
                }
            }

            let activity = ctx.execute_activity("slow", None, Default::default());
            let long_timer = ctx.new_timer(Duration::from_secs(10));
            futures::pin_mut!(activity, long_timer);
            match futures::future::select(activity, long_timer).await {
                futures::future::Either::Left(_) => order.push("activity"),
                futures::future::Either::Right(_) => order.push("long-timer"),
            }

            Ok(order.join(",").into_bytes())
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(String::from_utf8(result).unwrap(), "short-timer,activity");
    }

    #[test]
    fn fires_multiple_timers_in_deadline_order() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            // Two concurrent timers; the shorter one should resolve first but both fire.
            let short = ctx.new_timer(Duration::from_secs(5));
            let long = ctx.new_timer(Duration::from_secs(10));
            let (short_res, long_res) = futures::future::join(short, long).await;
            assert!(short_res.is_ok() && long_res.is_ok(), "both timers fire");
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        let timers: Vec<_> = driver
            .recorded_commands()
            .into_iter()
            .filter(|c| matches!(c, CommandRecord::StartTimer { .. }))
            .collect();
        assert_eq!(timers.len(), 2);
    }

    #[test]
    fn cancelled_timer_future_resolves_as_cancelled() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let timer = ctx.new_timer(Duration::from_secs(60));
            let handle = timer.cancel_handle();
            // Cancel before awaiting: the future must resolve as cancelled rather
            // than waiting out the (never-firing, since cancelled) 60s timer.
            handle.cancel();
            let was_cancelled = timer.await.is_err();
            Ok(vec![was_cancelled as u8])
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(result, vec![1], "timer future should resolve as cancelled");

        // A cancel that precedes the first poll suppresses the start decision
        // entirely, so neither StartTimer nor CancelTimer is emitted (Go's
        // `Created -> Completed` net-zero behavior).
        let commands = driver.recorded_commands();
        assert!(!commands
            .iter()
            .any(|c| matches!(c, CommandRecord::StartTimer { .. })));
        assert!(!commands
            .iter()
            .any(|c| matches!(c, CommandRecord::CancelTimer { .. })));
    }

    #[test]
    fn cancel_handle_is_idempotent() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            let timer = ctx.new_timer(Duration::from_secs(60));
            let handle = timer.cancel_handle();
            // Await the timer from a spawned task so its StartTimer decision is
            // submitted (first poll) before the cancels.
            let join = ctx.spawn(timer);
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            handle.cancel(); // second cancel is a no-op
            let _ = join.join().await;
            Ok(Vec::new())
        });

        // The started timer was cancelled exactly once despite two cancel() calls.
        let commands = driver.recorded_commands();
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::StartTimer { duration_millis, .. } if *duration_millis == 60_000)));
        let cancels = commands
            .into_iter()
            .filter(|c| matches!(c, CommandRecord::CancelTimer { .. }))
            .count();
        assert_eq!(cancels, 1);
    }

    /// A resolver that blocks every activity forever (an in-flight, never-completing
    /// activity), used to exercise cancellation of a running activity.
    fn blocking_resolver() -> Arc<dyn CommandResolver> {
        Arc::new(|_: &WorkflowCommand| Resolution::Blocked)
    }

    /// A cancel that precedes the activity's first poll suppresses the schedule
    /// decision entirely and resolves the future as cancelled (Go's
    /// `Created -> Completed` net-zero behavior) — regardless of
    /// `wait_for_cancellation`, since no cancel request was ever sent to wait on.
    #[test]
    fn cancelled_before_poll_activity_fails_fast_without_decisions() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let activity = ctx.execute_activity_cancellable(
                "slow",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: true,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();
            handle.cancel();
            let was_cancelled = matches!(activity.await, Err(ref e) if e.is_cancelled());
            Ok(vec![was_cancelled as u8])
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(
            result,
            vec![1],
            "activity future should resolve as cancelled"
        );

        // Neither the ScheduleActivity nor a RequestCancelActivity was emitted.
        let commands = driver.recorded_commands();
        assert!(!commands
            .iter()
            .any(|c| matches!(c, CommandRecord::ScheduleActivity { .. })));
        assert!(!commands
            .iter()
            .any(|c| matches!(c, CommandRecord::RequestCancelActivity { .. })));
    }

    /// AC #1 / AC #3 (false): cancelling a started (polled, in-flight) activity emits
    /// a `RequestCancelActivity` command, and with `wait_for_cancellation: false` the
    /// future resolves as cancelled immediately rather than waiting out the (blocked)
    /// activity.
    #[test]
    fn cancelled_activity_resolves_as_cancelled_when_not_waiting() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let activity = ctx.execute_activity_cancellable(
                "slow",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: false,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();
            // Await from a spawned task so the schedule decision is submitted
            // (first poll) before the cancel.
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                let was_cancelled = matches!(activity.await, Err(ref e) if e.is_cancelled());
                *obs.lock().unwrap() = Some(was_cancelled);
            });
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            let _ = join.join().await;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "activity future should resolve as cancelled"
        );

        // Both the ScheduleActivity and the RequestCancelActivity were recorded.
        let commands = driver.recorded_commands();
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::ScheduleActivity { .. })));
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::RequestCancelActivity { .. })));
    }

    /// AC #3 (true): `wait_for_cancellation: true` does not resolve the future on the
    /// cancel request alone; it blocks until the activity's terminal event (never
    /// delivered here, so the run reports Blocked).
    #[test]
    fn cancellable_activity_waits_for_terminal_event_when_configured() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let activity = ctx.execute_activity_cancellable(
                "slow",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: true,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();
            // Await from a spawned task so the schedule decision is submitted
            // (first poll) before the cancel.
            let join = ctx.spawn(activity);
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            let _ = join.join().await;
            Ok(Vec::new())
        });

        assert!(
            outcome.is_blocked(),
            "wait_for_cancellation=true must not resolve on the cancel request alone"
        );
    }

    /// AC #3 (true): with `wait_for_cancellation: true`, a cancel request does not
    /// pre-empt a terminal result that arrives — the future resolves on the
    /// activity's completion (delivered at +30s of virtual time here).
    #[test]
    fn cancellable_activity_resolves_on_completion_when_waiting() {
        let resolver: Arc<dyn CommandResolver> =
            Arc::new(|command: &WorkflowCommand| match command {
                WorkflowCommand::ScheduleActivity(_) => {
                    Resolution::DelayedDone(Duration::from_secs(30), Ok(b"late".to_vec()))
                }
                _ => Resolution::Blocked,
            });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let activity = ctx.execute_activity_cancellable(
                "greet",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: true,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                if let Ok(result) = activity.await {
                    *obs.lock().unwrap() = Some(result);
                }
            });
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            let _ = join.join().await;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *observed.lock().unwrap(),
            Some(b"late".to_vec()),
            "the waiting future must resolve with the terminal result, not the cancel"
        );
    }

    /// The activity cancel handle is idempotent: repeated `cancel()` calls on a
    /// started activity submit only a single `RequestCancelActivity` command.
    #[test]
    fn activity_cancel_handle_is_idempotent() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            let activity = ctx.execute_activity_cancellable(
                "slow",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: false,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();
            let join = ctx.spawn(activity);
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            handle.cancel(); // second cancel is a no-op
            let _ = join.join().await;
            Ok(Vec::new())
        });

        let cancels = driver
            .recorded_commands()
            .into_iter()
            .filter(|c| matches!(c, CommandRecord::RequestCancelActivity { .. }))
            .count();
        assert_eq!(cancels, 1);
    }

    /// ADR 0004: cancelling a scope with an in-flight (Blocked) local activity
    /// submits a `RequestCancelLocalActivity` and resolves the local-activity
    /// future as cancelled — via the completion path (`wait_for_cancellation =
    /// true`), never eagerly. Mirrors the activity/timer cancellation tests.
    #[test]
    fn scope_cancel_resolves_inflight_local_activity_as_cancelled() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let scope = ctx.new_scope();
            let la = scope.execute_local_activity(
                "slow_la",
                None,
                crate::context::LocalActivityOptions {
                    schedule_to_close_timeout: Duration::from_secs(60),
                    retry_policy: None,
                },
            );
            // Await from a spawned task so the ScheduleLocalActivity is submitted
            // (first poll) before the cancel.
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                let was_cancelled = matches!(la.await, Err(ref e) if e.is_cancelled());
                *obs.lock().unwrap() = Some(was_cancelled);
            });
            ctx.sleep(Duration::from_secs(1)).await;
            scope.cancel();
            let _ = join.join().await;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "an in-flight local activity must resolve as cancelled when its scope is cancelled"
        );

        // Both the schedule and the worker-local cancel were recorded.
        let commands = driver.recorded_commands();
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::ScheduleLocalActivity { .. })));
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::RequestCancelLocalActivity { .. })));
    }

    #[test]
    fn reports_blocked_when_waiting_on_signal() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let mut channel = ctx.get_signal_channel("never-arrives");
            let _ = channel.recv().await;
            Ok(Vec::new())
        });

        assert!(outcome.is_blocked());
    }

    #[test]
    fn get_version_records_marker_synchronously_in_order() {
        // Regression test for the get_version determinism leak: the version marker must
        // be recorded synchronously and in order (before the subsequent activity),
        // not via a detached tokio::spawn that escapes the dispatcher.
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            let _v = ctx.get_version("change-1", crate::context::DEFAULT_VERSION, 1);
            ctx.execute_activity("after", None, Default::default())
                .await?;
            Ok(Vec::new())
        });

        let commands = driver.recorded_commands();
        // The version marker is recorded first and synchronously, followed by the
        // CadenceChangeVersion search-attribute upsert, then the activity — all before
        // the next await point, proving in-order synchronous recording.
        assert_eq!(
            commands[0],
            CommandRecord::RecordMarker {
                marker_name: "Version".to_string()
            },
            "version marker must be recorded first, in order"
        );
        assert!(matches!(
            commands[1],
            CommandRecord::UpsertSearchAttributes { .. }
        ));
        assert!(matches!(
            commands[2],
            CommandRecord::ScheduleActivity { .. }
        ));
    }

    #[test]
    fn upsert_search_attributes_emits_command_and_updates_set() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();
        let read_ctx = ctx.clone();

        let outcome = driver.run(async move {
            ctx.upsert_search_attributes(vec![(
                "CustomKeyword".to_string(),
                b"\"orders\"".to_vec(),
            )]);
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        // The decision was emitted through the deterministic pipeline...
        let commands = driver.recorded_commands();
        assert_eq!(
            commands,
            vec![CommandRecord::UpsertSearchAttributes {
                keys: vec!["CustomKeyword".to_string()]
            }]
        );
        // ...and the attribute is visible to the workflow.
        let attrs = read_ctx.get_search_attributes();
        assert_eq!(
            attrs.get("CustomKeyword").map(|v| v.as_slice()),
            Some(b"\"orders\"".as_slice())
        );
    }

    #[test]
    fn workflow_accessors_reflect_state() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        // is_replaying
        assert!(!ctx.is_replaying());
        ctx.set_replay_mode(true);
        assert!(ctx.is_replaying());

        // history size
        ctx.set_history_size(5, 1024);
        assert_eq!(ctx.get_history_count(), 5);
        assert_eq!(ctx.get_total_history_bytes(), 1024);

        // cron last-completion result
        assert!(!ctx.has_last_completion_result());
        ctx.set_last_completion_result(Some(b"prev".to_vec()));
        assert!(ctx.has_last_completion_result());
        assert_eq!(ctx.get_last_completion_result(), Some(b"prev".to_vec()));

        // NewValue
        let value = ctx.new_value(serde_json::to_vec(&42i32).unwrap());
        assert_eq!(value.decode::<i32>().unwrap(), 42);
    }

    #[test]
    fn replay_aware_logging_guard() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        // Live execution: always log.
        assert!(ctx.should_log());

        // Replay: suppressed by default...
        ctx.set_replay_mode(true);
        assert!(!ctx.should_log());

        // ...unless logging-in-replay is enabled (Go's EnableLoggingInReplay).
        ctx.set_logging_enabled_in_replay(true);
        assert!(ctx.should_log());

        // These must not panic regardless of guard state.
        ctx.log_info("hello");
        ctx.log_error("oops");
    }

    #[test]
    fn propagation_context_round_trips_through_propagator() {
        use crabdance_core::{
            ContextPropagator, PropagationContext, W3CTraceContextPropagator, TRACEPARENT_HEADER,
        };

        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        // The worker would set this after extracting the start header.
        let mut incoming = PropagationContext::new();
        incoming.set(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());
        ctx.set_propagation_context(incoming);

        // Workflow code can read the propagated trace context...
        assert_eq!(
            ctx.propagation_context().get(TRACEPARENT_HEADER),
            Some(&b"00-abc-def-01"[..])
        );

        // ...and inject it into an outbound activity/child carrier.
        let propagators: Vec<Arc<dyn ContextPropagator>> =
            vec![Arc::new(W3CTraceContextPropagator)];
        let carrier = ctx.inject_propagation(&propagators);
        assert_eq!(
            carrier.get(TRACEPARENT_HEADER).map(|v| v.as_slice()),
            Some(&b"00-abc-def-01"[..])
        );
    }

    #[test]
    fn activity_result_pending_sentinel() {
        use crate::future::{ActivityError, DefaultActivityError};

        let pending: DefaultActivityError = ActivityError::result_pending();
        assert!(pending.is_result_pending());

        let failed = ActivityError::retryable("boom");
        assert!(!failed.is_result_pending());
    }

    #[test]
    fn workflow_error_predicates() {
        use crate::future::WorkflowError;

        let generic = WorkflowError::message("boom");
        assert!(generic.is_workflow_error());
        assert!(!generic.is_cancelled());

        let cancelled: DefaultWorkflowError = WorkflowError::cancelled();
        assert!(cancelled.is_cancelled());
        assert!(!cancelled.is_workflow_error());

        let can: DefaultWorkflowError = WorkflowError::ContinueAsNew;
        assert!(can.is_continue_as_new());
        assert!(!can.is_workflow_error());

        let nd: DefaultWorkflowError = WorkflowError::NonDeterministic("mismatch".to_string());
        assert!(nd.is_non_deterministic());
        assert!(nd.is_workflow_error());
    }

    #[test]
    fn get_version_options_select_first_execution_version() {
        use crate::context::{GetVersionOptions, DEFAULT_VERSION};

        // default → max_supported
        let d = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = d.context();
        d.run(async move {
            assert_eq!(ctx.get_version("a", DEFAULT_VERSION, 5), 5);
            Ok(Vec::new())
        });

        // ExecuteWithVersion → the supplied version
        let d = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = d.context();
        d.run(async move {
            let v = ctx.get_version_with_options(
                "a",
                DEFAULT_VERSION,
                5,
                GetVersionOptions::execute_with_version(3),
            );
            assert_eq!(v, 3);
            Ok(Vec::new())
        });

        // ExecuteWithMinVersion → min_supported
        let d = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = d.context();
        d.run(async move {
            let v = ctx.get_version_with_options(
                "a",
                2,
                5,
                GetVersionOptions::execute_with_min_version(),
            );
            assert_eq!(v, 2);
            Ok(Vec::new())
        });
    }

    #[test]
    fn continue_as_new_is_terminal_not_blocked() {
        // Regression: continue_as_new submits its command then parks the root task
        // forever. The driver must treat that as a terminal ContinuedAsNew outcome, not
        // mistake the parked task for a blocked workflow.
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            ctx.continue_as_new("NextRun", Some(b"carry".to_vec()), Default::default())
                .await
        });

        match outcome {
            DriverOutcome::ContinuedAsNew(c) => {
                assert_eq!(c.workflow_type, "NextRun");
                assert_eq!(c.input.as_deref(), Some(b"carry".as_slice()));
            }
            other => panic!("expected ContinuedAsNew, got {other:?}"),
        }

        // The terminal command is recorded in the emitted sequence.
        assert!(driver
            .recorded_commands()
            .iter()
            .any(|c| matches!(c, CommandRecord::ContinueAsNewWorkflow { .. })));
    }

    #[test]
    fn records_command_sequence() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            ctx.sleep(Duration::from_secs(1)).await;
            ctx.execute_activity("a", None, Default::default()).await?;
            Ok(Vec::new())
        });

        let commands = driver.recorded_commands();
        assert!(matches!(commands[0], CommandRecord::StartTimer { .. }));
        assert!(matches!(
            commands[1],
            CommandRecord::ScheduleActivity { .. }
        ));
    }

    /// Parks an activity future in a `workflow_select!` against a signal, then
    /// schedules a follow-up activity. The "parked" activity never resolves,
    /// so the signal always wins the race; whether the parked branch is ever
    /// *polled* depends on when the signal arrives.
    async fn select_race_workflow(ctx: WorkflowContext) -> Result<Vec<u8>, DefaultWorkflowError> {
        let mut signal = ctx.get_signal_channel("go");
        let parked = ctx.execute_activity("parked", None, Default::default());
        crate::workflow_select! {
            // Branch priority is fixed top-to-bottom: with the signal already
            // queued, the parked branch is never polled.
            _ = signal.recv() => {}
            _ = parked => {}
        }
        ctx.execute_activity("after", None, Default::default())
            .await?;
        Ok(Vec::new())
    }

    /// A resolver that blocks the "parked" activity forever and echoes the rest.
    fn parked_resolver() -> Arc<dyn CommandResolver> {
        Arc::new(|command: &WorkflowCommand| match command {
            WorkflowCommand::ScheduleActivity(c) if c.activity_type == "parked" => {
                Resolution::Blocked
            }
            WorkflowCommand::ScheduleActivity(c) => {
                Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
            }
            _ => Resolution::Blocked,
        })
    }

    #[test]
    fn activity_parked_in_select_keeps_ids_stable_across_poll_order() {
        // Regression test (issue #71): ids are drawn at call time, so an activity
        // future parked in a racing combinator consumes its sequence number
        // whether or not the select ever polls it. The follow-up activity must
        // get the same id in a run where the signal arrives late (original
        // execution: the parked branch is polled and its decision submitted) and
        // in a run where the signal is already queued at the first poll (replay:
        // the parked branch is never polled).

        // Original execution: the signal arrives only after the select blocks.
        let driver = WorkflowDriver::new(test_workflow_info(), parked_resolver());
        let ctx = driver.context();
        let deadline = driver.now_nanos() + Duration::from_secs(10).as_nanos() as i64;
        let callbacks: Vec<DelayedCallback> = vec![(
            deadline,
            Box::new(|ctx: &WorkflowContext| ctx.add_signal("go", Vec::new())),
        )];
        let outcome = driver.run_with_callbacks(select_race_workflow(ctx), callbacks);
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            driver.recorded_commands(),
            vec![
                CommandRecord::ScheduleActivity {
                    activity_id: "0".to_string(),
                    activity_type: "parked".to_string(),
                },
                CommandRecord::ScheduleActivity {
                    activity_id: "1".to_string(),
                    activity_type: "after".to_string(),
                },
            ]
        );

        // Replay-shaped run: the signal is already queued when the select first
        // polls, so the biased select never polls the parked branch — no decision
        // is registered for it — but its sequence number was still consumed at
        // call time, keeping the follow-up activity at the recorded id "1".
        let driver = WorkflowDriver::new(test_workflow_info(), parked_resolver());
        let ctx = driver.context();
        ctx.add_signal("go", Vec::new());
        let outcome = driver.run(select_race_workflow(ctx));
        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            driver.recorded_commands(),
            vec![CommandRecord::ScheduleActivity {
                activity_id: "1".to_string(),
                activity_type: "after".to_string(),
            }]
        );
    }

    #[test]
    fn unpolled_activity_future_registers_no_decision_but_consumes_its_id() {
        // A future that is created but never polled must not submit a decision —
        // but it does consume its sequence number at creation, so later
        // operations keep their ids.
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let never_polled = ctx.execute_activity("never", None, Default::default());
            drop(never_polled);
            ctx.execute_activity("after", None, Default::default())
                .await?;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            driver.recorded_commands(),
            vec![CommandRecord::ScheduleActivity {
                activity_id: "1".to_string(),
                activity_type: "after".to_string(),
            }]
        );
    }

    #[test]
    fn explicit_child_workflow_id_consumes_no_sequence_number() {
        // The child-workflow id draw is conditional: an explicit id must not
        // consume a sequence number, so the next operation still gets id "0".
        let resolver: Arc<dyn CommandResolver> =
            Arc::new(|command: &WorkflowCommand| match command {
                WorkflowCommand::StartChildWorkflow(_) => Resolution::Done(Ok(Vec::new())),
                WorkflowCommand::ScheduleActivity(c) => {
                    Resolution::Done(Ok(c.activity_type.clone().into_bytes()))
                }
                _ => Resolution::Blocked,
            });
        let driver = WorkflowDriver::new(test_workflow_info(), resolver);
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "explicit-child".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("child", None, options).await?;
            ctx.execute_activity("after", None, Default::default())
                .await?;
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            driver.recorded_commands(),
            vec![
                CommandRecord::StartChildWorkflow {
                    workflow_id: "explicit-child".to_string(),
                    workflow_type: "child".to_string(),
                },
                CommandRecord::ScheduleActivity {
                    activity_id: "0".to_string(),
                    activity_type: "after".to_string(),
                },
            ]
        );
    }

    #[test]
    fn side_effect_draws_its_sequence_number_at_call_time() {
        // The side-effect id is consumed when the future is created; the closure
        // runs and the marker is recorded only when it is polled.
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            // Created first (consumes sequence number 0), awaited after the activity.
            let effect = ctx.side_effect(|| 7u64);
            ctx.execute_activity("first", None, Default::default())
                .await?;
            let value: u64 = effect.await;
            assert_eq!(value, 7);
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert_eq!(
            driver.recorded_commands(),
            vec![
                CommandRecord::ScheduleActivity {
                    activity_id: "1".to_string(),
                    activity_type: "first".to_string(),
                },
                CommandRecord::RecordMarker {
                    marker_name: "SideEffect".to_string(),
                },
            ]
        );
    }

    /// A [`DataConverter`] that delegates to [`JsonDataConverter`] but records
    /// every payload it produces, so a test can assert the side-effect paths
    /// route the value through the configured converter and check its bytes.
    #[derive(Default)]
    struct RecordingConverter {
        encoded: Mutex<Vec<Vec<u8>>>,
    }

    impl crabdance_core::DataConverter for RecordingConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, crabdance_core::EncodingError> {
            let bytes = crabdance_core::JsonDataConverter.to_payload(value)?;
            self.encoded.lock().unwrap().push(bytes.clone());
            Ok(bytes)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), crabdance_core::EncodingError> {
            crabdance_core::JsonDataConverter.deserialize_payload(data, f)
        }
    }

    /// Go-compatible framing from #51: compact JSON followed by a single newline.
    fn go_framed<T: serde::Serialize>(value: &T) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(value).unwrap();
        bytes.push(b'\n');
        bytes
    }

    #[test]
    fn side_effect_routes_value_through_configured_converter() {
        let converter = Arc::new(RecordingConverter::default());
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context().with_converter(converter.clone());

        let outcome = driver.run(async move {
            let value: u64 = ctx.side_effect(|| 7u64).await;
            assert_eq!(value, 7);
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        let encoded = converter.encoded.lock().unwrap();
        // The value flowed through the configured converter, with default-converter
        // byte parity (Go-compatible framing).
        assert!(encoded.iter().any(|e| *e == go_framed(&7u64)));
    }

    #[test]
    fn mutable_side_effect_routes_value_through_configured_converter() {
        let converter = Arc::new(RecordingConverter::default());
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context().with_converter(converter.clone());

        let outcome = driver.run(async move {
            let value: u64 = ctx
                .mutable_side_effect("counter", || 42u64, None::<fn(&u64, &u64) -> bool>)
                .await;
            assert_eq!(value, 42);
            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        let encoded = converter.encoded.lock().unwrap();
        assert!(encoded.iter().any(|e| *e == go_framed(&42u64)));
    }

    // ---------------------------------------------------------------------------------
    // Issue #131: wake-wiring under the poll-on-wake dispatcher.
    //
    // These tests drive a *single* `execute_until_all_blocked` directly against the
    // dispatcher, deliberately bypassing `WorkflowDriver::run`'s per-iteration
    // `rearm_all()`. That isolates the intra-pump wake path: a blocked task can only be
    // re-polled within one pump if the primitive that unblocks it woke its real waker.
    // Before the fix these pumps would settle with the awaiting task still blocked, so
    // `all_done` would be `false` and the observed value would be missing.
    // ---------------------------------------------------------------------------------

    /// Run `root` through exactly one dispatcher pump (no `rearm_all`) and report whether
    /// every task completed. Used to prove that an intra-pump wake actually re-polls the
    /// awaiting task within the same decision task.
    fn run_single_pump<F>(driver: &WorkflowDriver, root: F) -> bool
    where
        F: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
    {
        let mut dispatcher = driver.dispatcher.lock().unwrap();
        dispatcher.spawn_task(WorkflowTask::new(0, "root".to_string(), root));
        dispatcher
            .execute_until_all_blocked()
            .expect("dispatcher should not already be executing")
    }

    #[test]
    fn signal_delivered_mid_pump_wakes_blocked_recv_within_one_pump() {
        // Task A blocks on `signal.recv()` (parks its waker); task B delivers the signal
        // via `add_signal` in the same pump. A can only observe the payload this pump if
        // `add_signal` woke A's parked waker.
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<Vec<u8>>>> = Arc::new(Mutex::new(None));
        let observed_root = observed.clone();

        let root = async move {
            let mut signal = ctx.get_signal_channel("go");
            let ctx_deliver = ctx.clone();

            let obs = observed_root.clone();
            // Task A (id 1): block on recv, then record what it received.
            let a = ctx.spawn(async move {
                *obs.lock().unwrap() = signal.recv().await;
            });

            // Task B (id 2): deliver the signal mid-pump.
            ctx.spawn(async move {
                ctx_deliver.add_signal("go", vec![7, 7, 7]);
            });

            // Await A so its completion is observable within this single pump.
            a.join().await.ok();
            Ok(Vec::new())
        };

        let all_done = run_single_pump(&driver, root);
        assert!(
            all_done,
            "a signal delivered mid-pump must wake the blocked recv and complete all \
             tasks within one pump"
        );
        assert_eq!(
            *observed.lock().unwrap(),
            Some(vec![7, 7, 7]),
            "the blocked recv must observe the mid-pump signal payload"
        );
    }

    #[test]
    fn cross_task_timer_cancel_wakes_awaiting_task_within_one_pump() {
        // Task A awaits a cancellable timer (parks); task B cancels it in the same pump.
        // A can only resolve as cancelled this pump if `cancel()` woke A's parked waker.
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_root = observed.clone();

        let root = async move {
            let timer = ctx.new_timer(Duration::from_secs(30));
            let handle = timer.cancel_handle();

            let obs = observed_root.clone();
            // Task A (id 1): await the timer, recording whether it resolved as cancelled.
            let a = ctx.spawn(async move {
                *obs.lock().unwrap() = Some(timer.await.is_err());
            });

            // Task B (id 2): cancel A's timer mid-pump.
            ctx.spawn(async move {
                handle.cancel();
            });

            a.join().await.ok();
            Ok(Vec::new())
        };

        let all_done = run_single_pump(&driver, root);
        assert!(
            all_done,
            "a cross-task timer cancel must wake the awaiting task and complete all \
             tasks within one pump"
        );
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the awaiting task must observe the timer as cancelled"
        );
    }

    #[test]
    fn cancel_delivery_mid_pump_wakes_blocked_cancelled_future_within_one_pump() {
        // Issue #153 (rebased onto scopes, ADR 0004): task A blocks on
        // `ctx.cancelled()` (parks its waker in the root scope); task B delivers a
        // workflow-level cancellation in the same pump. A can only observe the
        // cancellation this pump if the cancelled-future registered its real waker
        // and delivery woke it — otherwise A stays blocked until the next decision
        // task.
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed = Arc::new(AtomicBool::new(false));
        let observed_root = observed.clone();

        let root = async move {
            let cancellation = ctx.cancelled();
            let ctx_cancel = ctx.clone();

            let obs = observed_root.clone();
            // Task A (id 1): block on cancellation, then record the wake.
            let a = ctx.spawn(async move {
                cancellation.await;
                obs.store(true, Ordering::SeqCst);
            });

            // Task B (id 2): deliver a workflow-level cancellation mid-pump.
            ctx.spawn(async move {
                ctx_cancel.deliver_cancellation();
            });

            a.join().await.ok();
            Ok(Vec::new())
        };

        let all_done = run_single_pump(&driver, root);
        assert!(
            all_done,
            "cancel delivery mid-pump must wake the blocked cancelled() future and \
             complete all tasks within one pump"
        );
        assert!(
            observed.load(Ordering::SeqCst),
            "the task awaiting cancellation must observe the mid-pump cancel request"
        );
    }

    #[test]
    fn cross_task_activity_cancel_wakes_awaiting_task_within_one_pump() {
        // Task A awaits a cancellable activity (`wait_for_cancellation: false`, parks);
        // task B cancels it in the same pump. A can only resolve as cancelled this pump
        // if `cancel()` woke A's parked waker.
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_root = observed.clone();

        let root = async move {
            let activity = ctx.execute_activity_cancellable(
                "slow",
                None,
                crabdance_core::ActivityOptions {
                    wait_for_cancellation: false,
                    ..Default::default()
                },
            );
            let handle = activity.cancel_handle();

            let obs = observed_root.clone();
            // Task A (id 1): await the activity, recording whether it resolved cancelled.
            let a = ctx.spawn(async move {
                *obs.lock().unwrap() =
                    Some(matches!(activity.await, Err(ref e) if e.is_cancelled()));
            });

            // Task B (id 2): cancel A's activity mid-pump.
            ctx.spawn(async move {
                handle.cancel();
            });

            a.join().await.ok();
            Ok(Vec::new())
        };

        let all_done = run_single_pump(&driver, root);
        assert!(
            all_done,
            "a cross-task activity cancel must wake the awaiting task and complete all \
             tasks within one pump"
        );
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the awaiting task must observe the activity as cancelled"
        );
    }

    // ------------------------------------------------------------------------------
    // Cancellation scopes (ADR 0004).
    // ------------------------------------------------------------------------------

    /// Extract the ids of all RequestCancelActivity records, in emission order.
    fn cancelled_activity_ids(commands: &[CommandRecord]) -> Vec<String> {
        commands
            .iter()
            .filter_map(|c| match c {
                CommandRecord::RequestCancelActivity { activity_id } => Some(activity_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// AC: scoped cancel cancels exactly its subtree — a sibling scope's
    /// in-flight operation is untouched.
    #[test]
    fn scope_cancel_cancels_exactly_its_subtree() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();
        let sibling: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let sibling_wf = sibling.clone();

        let _ = driver.run(async move {
            let scope_a = ctx.new_scope();
            let scope_b = ctx.new_scope();

            let a1 = scope_a.execute_activity("a1", None, Default::default());
            let obs = observed_wf.clone();
            let join_a = ctx.spawn(async move {
                *obs.lock().unwrap() = Some(matches!(a1.await, Err(ref e) if e.is_cancelled()));
            });

            let b1 = scope_b.execute_activity("b1", None, Default::default());
            let sib = sibling_wf.clone();
            ctx.spawn(async move {
                // Never resolves in this run: the sibling scope is not cancelled.
                let _ = b1.await;
                *sib.lock().unwrap() = Some(true);
            });

            // Let both spawned tasks poll (and schedule) their activities.
            ctx.sleep(Duration::from_secs(1)).await;

            scope_a.cancel();
            assert!(scope_a.is_cancelled());
            assert!(!scope_b.is_cancelled(), "sibling scope must be unaffected");

            let _ = join_a.join().await;
            Ok(Vec::new())
        });

        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the cancelled scope's activity must resolve as cancelled"
        );
        assert_eq!(
            *sibling.lock().unwrap(),
            None,
            "the sibling scope's activity must stay in flight"
        );
        // Exactly one cancel decision: a1's (id 0), not b1's (id 1).
        assert_eq!(
            cancelled_activity_ids(&driver.recorded_commands()),
            vec!["0".to_string()]
        );
    }

    /// The cascade walks the subtree in creation order: ops and nested scopes
    /// interleave as they were created.
    #[test]
    fn scope_cancel_emits_subtree_cancels_in_creation_order() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            let scope = ctx.new_scope();
            let first = scope.execute_activity("first", None, Default::default());
            let nested = scope.new_scope();
            let second = nested.execute_activity("second", None, Default::default());
            let third = scope.execute_activity("third", None, Default::default());

            let j1 = ctx.spawn(first);
            let j2 = ctx.spawn(second);
            let j3 = ctx.spawn(third);
            ctx.sleep(Duration::from_secs(1)).await;

            scope.cancel();
            assert!(nested.is_cancelled(), "nested scope cancelled with parent");
            let _ = (j1.join().await, j2.join().await, j3.join().await);
            Ok(Vec::new())
        });

        // Creation order: first (id 0), the nested scope (its op: id 1), third (id 2).
        assert_eq!(
            cancelled_activity_ids(&driver.recorded_commands()),
            vec!["0".to_string(), "1".to_string(), "2".to_string()],
            "cancel decisions must be emitted for the whole subtree in creation order"
        );
    }

    /// AC (#182): the cascade recurses in creation order through a scope tree
    /// deeper than two levels. A depth-3 tree with ops interleaved at each level
    /// emits its cancel decisions in strict creation order, descending into each
    /// nested scope where it was created.
    #[test]
    fn nested_scope_cancel_cascades_creation_order_depth_three() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            // Tree (creation order, activity ids drawn at call time):
            //   scope: a(0), l1{ b(1), l2{ c(2) }, d(3) }, e(4)
            let scope = ctx.new_scope();
            let a = scope.execute_activity("a", None, Default::default()); // id 0
            let l1 = scope.new_scope();
            let b = l1.execute_activity("b", None, Default::default()); // id 1
            let l2 = l1.new_scope();
            let c = l2.execute_activity("c", None, Default::default()); // id 2
            let d = l1.execute_activity("d", None, Default::default()); // id 3
            let e = scope.execute_activity("e", None, Default::default()); // id 4

            let ja = ctx.spawn(a);
            let jb = ctx.spawn(b);
            let jc = ctx.spawn(c);
            let jd = ctx.spawn(d);
            let je = ctx.spawn(e);
            // Let every spawned task poll (and schedule) its activity.
            ctx.sleep(Duration::from_secs(1)).await;

            scope.cancel();
            assert!(l1.is_cancelled(), "depth-2 scope cancelled with its parent");
            assert!(
                l2.is_cancelled(),
                "depth-3 scope cancelled with its ancestor"
            );

            let _ = (
                ja.join().await,
                jb.join().await,
                jc.join().await,
                jd.join().await,
                je.join().await,
            );
            Ok(Vec::new())
        });

        // Depth-first, creation order: a(0), then l1's subtree [b(1), l2's c(2),
        // d(3)], then e(4).
        assert_eq!(
            cancelled_activity_ids(&driver.recorded_commands()),
            vec!["0", "1", "2", "3", "4"]
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>(),
            "a depth-3 scope tree cancels in creation order, recursing into each nested scope"
        );
    }

    /// AC (#182): a disconnected scope's own `.cancel()` cascades to its subtree
    /// (in creation order) while the root scope stays live — the path sessions
    /// rely on to tear down their in-flight work without cancelling the workflow.
    #[test]
    fn disconnected_scope_self_cancel_cascades_while_root_stays_live() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            let disc = ctx.new_disconnected_scope();
            let act = disc.execute_activity("cleanup", None, Default::default()); // id 0
            let timer = disc.new_timer(Duration::from_secs(3600)); // id 1

            let ja = ctx.spawn(act);
            let jt = ctx.spawn(async move {
                let _ = timer.await;
            });
            // Let both spawned tasks poll (and schedule) their operations.
            ctx.sleep(Duration::from_secs(1)).await;

            disc.cancel();
            assert!(disc.is_cancelled());
            assert!(
                !ctx.is_cancelled(),
                "the root scope stays live when a disconnected scope self-cancels"
            );

            let _ = (ja.join().await, jt.join().await);
            Ok(Vec::new())
        });

        let commands = driver.recorded_commands();
        // Exactly the disconnected activity (id 0) is request-cancelled.
        assert_eq!(
            cancelled_activity_ids(&commands),
            vec!["0".to_string()],
            "the disconnected scope's activity is cancelled"
        );
        // Creation order across kinds: the activity's RequestCancelActivity
        // precedes the timer's CancelTimer.
        let cancel_kinds: Vec<&str> = commands
            .iter()
            .filter_map(|c| match c {
                CommandRecord::RequestCancelActivity { .. } => Some("cancel-activity"),
                CommandRecord::CancelTimer { .. } => Some("cancel-timer"),
                _ => None,
            })
            .collect();
        assert_eq!(
            cancel_kinds,
            vec!["cancel-activity", "cancel-timer"],
            "disconnected self-cancel emits subtree cancels in creation order"
        );
    }

    /// AC: a disconnected scope survives workflow-level cancellation — its
    /// operations still schedule and complete, while root-scope operations fail
    /// fast.
    #[test]
    fn disconnected_scope_survives_workflow_cancellation() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let cleanup = ctx.new_disconnected_scope();

            // Workflow-level cancellation (the server's cancel request).
            ctx.deliver_cancellation();
            assert!(ctx.is_cancelled());
            assert!(
                !cleanup.is_cancelled(),
                "no inbound cancel edge into a disconnected scope"
            );

            // Root-scope ops fail fast without a schedule decision...
            let err = ctx
                .execute_activity("root-op", None, Default::default())
                .await
                .expect_err("root scope is cancelled");
            assert!(err.is_cancelled());

            // ...while the disconnected scope still does real work.
            let out = cleanup
                .execute_activity("cleanup", None, Default::default())
                .await?;
            Ok(out)
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(result, b"cleanup".to_vec());

        // Only the cleanup activity was ever scheduled.
        let scheduled: Vec<String> = driver
            .recorded_commands()
            .into_iter()
            .filter_map(|c| match c {
                CommandRecord::ScheduleActivity { activity_type, .. } => Some(activity_type),
                _ => None,
            })
            .collect();
        assert_eq!(scheduled, vec!["cleanup".to_string()]);
    }

    /// AC: new ops on a cancelled scope fail fast with no schedule decision;
    /// scopes created under a cancelled parent are born cancelled.
    #[test]
    fn cancelled_scope_fails_fast_and_children_born_cancelled() {
        let driver = WorkflowDriver::new(test_workflow_info(), echo_resolver());
        let ctx = driver.context();

        let outcome = driver.run(async move {
            let scope = ctx.new_scope();
            scope.cancel();

            let err = scope
                .execute_activity("never", None, Default::default())
                .await
                .expect_err("op on a cancelled scope");
            assert!(err.is_cancelled());

            // Timers fail fast too: the sleep resolves immediately (no timer
            // decision), observable as no virtual time passing.
            let before = scope.now();
            scope.sleep(Duration::from_secs(3600)).await;
            assert_eq!(scope.now(), before, "cancelled sleep must not fire a timer");

            // Local activities fail fast without recording a marker.
            let err = scope
                .execute_local_activity(
                    "local",
                    None,
                    crate::context::LocalActivityOptions {
                        schedule_to_close_timeout: Duration::from_secs(10),
                        retry_policy: None,
                    },
                )
                .await
                .expect_err("local activity on a cancelled scope");
            assert!(err.is_cancelled());

            let child = scope.new_scope();
            assert!(
                child.is_cancelled(),
                "child of a cancelled parent is born cancelled"
            );

            Ok(Vec::new())
        });

        assert!(matches!(outcome, DriverOutcome::Completed(Ok(_))));
        assert!(
            driver.recorded_commands().is_empty(),
            "fail-fast ops must emit no decisions at all: {:?}",
            driver.recorded_commands()
        );
    }

    /// The `scoped` combinator cancels leftovers on every exit path: the select
    /// loser (a still-in-flight activity) receives a cancel request when the
    /// closure's future completes.
    #[test]
    fn scoped_combinator_cancels_leftovers_on_exit() {
        let driver = WorkflowDriver::new(test_workflow_info(), parked_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let outcome = driver.run(async move {
            let obs = observed_wf.clone();
            let winner = ctx
                .scoped(|scope| async move {
                    // The loser: an activity that never completes, awaited in a
                    // spawned task so it is scheduled.
                    let parked = scope.execute_activity("parked", None, Default::default());
                    let obs = obs.clone();
                    scope.spawn(async move {
                        *obs.lock().unwrap() =
                            Some(matches!(parked.await, Err(ref e) if e.is_cancelled()));
                    });
                    // Yield so the spawned task polls (and schedules) the loser
                    // before the winner completes the block.
                    scope.sleep(Duration::from_secs(1)).await;
                    // The winner.
                    scope
                        .execute_activity("after", None, Default::default())
                        .await
                })
                .await?;
            Ok(winner)
        });

        let result = outcome.into_completed().expect("should complete").unwrap();
        assert_eq!(result, b"after".to_vec());
        assert_eq!(
            cancelled_activity_ids(&driver.recorded_commands()),
            vec!["0".to_string()],
            "the leftover activity must be cancelled when the scoped block exits"
        );
        assert_eq!(
            *observed.lock().unwrap(),
            Some(true),
            "the leftover's future resolves as cancelled"
        );
    }

    /// `drop_guard` gives opt-in RAII cancel-on-drop; plain drops of scopes and
    /// futures never cancel anything.
    #[test]
    fn drop_guard_cancels_on_drop_but_plain_drop_never_does() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let _ = driver.run(async move {
            // Plain drop: no cancellation.
            let plain = ctx.new_scope();
            let op = plain.execute_activity("plain-op", None, Default::default());
            let _join = ctx.spawn(op);
            ctx.sleep(Duration::from_secs(1)).await;
            let probe = plain.clone();
            drop(plain);
            assert!(!probe.is_cancelled(), "plain drop must not cancel");

            // Drop guard: cancels on drop...
            let guarded = ctx.new_scope();
            {
                let _guard = guarded.drop_guard();
            }
            assert!(guarded.is_cancelled(), "drop_guard must cancel on drop");

            // ...unless disarmed.
            let disarmed = ctx.new_scope();
            {
                let guard = disarmed.drop_guard();
                guard.disarm();
            }
            assert!(!disarmed.is_cancelled(), "disarmed guard must not cancel");

            Ok(Vec::new())
        });

        // The plain-dropped scope's in-flight activity was never cancelled.
        assert!(cancelled_activity_ids(&driver.recorded_commands()).is_empty());
    }

    /// AC: workflow-level cancellation propagates through the root scope to
    /// in-flight operations (activities and timers), which resolve with the
    /// existing cancelled errors.
    #[test]
    fn workflow_cancellation_propagates_to_in_flight_root_ops() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_wf = observed.clone();

        let _ = driver.run(async move {
            let activity = ctx.execute_activity("work", None, Default::default());
            let timer = ctx.new_timer(Duration::from_secs(3600));

            let obs_a = observed_wf.clone();
            let ja = ctx.spawn(async move {
                if matches!(activity.await, Err(ref e) if e.is_cancelled()) {
                    obs_a.lock().unwrap().push("activity-cancelled");
                }
            });
            let obs_t = observed_wf.clone();
            let jt = ctx.spawn(async move {
                if timer.await.is_err() {
                    obs_t.lock().unwrap().push("timer-cancelled");
                }
            });
            ctx.sleep(Duration::from_secs(1)).await;

            ctx.deliver_cancellation();
            let _ = (ja.join().await, jt.join().await);
            Ok(Vec::new())
        });

        let observed = observed.lock().unwrap();
        assert!(observed.contains(&"activity-cancelled"), "{observed:?}");
        assert!(observed.contains(&"timer-cancelled"), "{observed:?}");
        let commands = driver.recorded_commands();
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::RequestCancelActivity { .. })));
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::CancelTimer { .. })));
    }

    /// The child-workflow cancel handle (completing the #62/#63 symmetry):
    /// cancelling a started child emits a single RequestCancelChildWorkflow
    /// command (idempotent), and with `wait_for_cancellation: false` the future
    /// resolves as cancelled immediately.
    #[test]
    fn child_workflow_cancel_handle_cancels_started_child() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
        let observed_wf = observed.clone();

        let _ = driver.run(async move {
            let child = ctx.execute_child_workflow_cancellable("Child", None, Default::default());
            let handle = child.cancel_handle();
            let obs = observed_wf.clone();
            let join = ctx.spawn(async move {
                *obs.lock().unwrap() = Some(matches!(child.await, Err(ref e) if e.is_cancelled()));
            });
            ctx.sleep(Duration::from_secs(1)).await;
            handle.cancel();
            handle.cancel(); // idempotent
            let _ = join.join().await;
            Ok(Vec::new())
        });

        assert_eq!(*observed.lock().unwrap(), Some(true));
        let commands = driver.recorded_commands();
        assert!(commands
            .iter()
            .any(|c| matches!(c, CommandRecord::StartChildWorkflow { .. })));
        let cancels = commands
            .iter()
            .filter(|c| matches!(c, CommandRecord::RequestCancelChildWorkflow { .. }))
            .count();
        assert_eq!(cancels, 1, "repeated cancels emit a single command");
    }

    /// `cancelled()` is per-scope: a waiter on a child scope resolves when that
    /// scope is cancelled, while a waiter on the root does not.
    #[test]
    fn cancelled_future_is_per_scope() {
        let driver = WorkflowDriver::new(test_workflow_info(), blocking_resolver());
        let ctx = driver.context();

        let observed: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_wf = observed.clone();

        let _ = driver.run(async move {
            let scope = ctx.new_scope();

            let obs_s = observed_wf.clone();
            let scope_waiter = scope.cancelled();
            let js = ctx.spawn(async move {
                scope_waiter.await;
                obs_s.lock().unwrap().push("scope-cancelled");
            });
            let obs_r = observed_wf.clone();
            let root_waiter = ctx.cancelled();
            ctx.spawn(async move {
                root_waiter.await;
                obs_r.lock().unwrap().push("root-cancelled");
            });
            ctx.sleep(Duration::from_secs(1)).await;

            scope.cancel();
            let _ = js.join().await;
            Ok(Vec::new())
        });

        let observed = observed.lock().unwrap();
        assert_eq!(
            *observed,
            vec!["scope-cancelled"],
            "only the cancelled scope's waiter resolves"
        );
    }
}
