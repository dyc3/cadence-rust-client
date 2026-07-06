//! Deterministic task scheduler for workflow execution.
//!
//! The WorkflowDispatcher manages the execution of spawned workflow tasks
//! in a deterministic manner by polling tasks in creation order until all
//! tasks are blocked.
//!
//! This ensures that workflow execution is reproducible during replay.
//!
//! # Wake-driven polling
//!
//! Each task carries a real [`Waker`] backed by a per-task `ready` flag. The pump
//! only polls a task whose flag is set, then clears it before polling (the standard
//! futures contract). A task blocked on a workflow primitive (channel, spawned-task
//! join, local activity, …) stays un-polled until that primitive wakes it, instead
//! of being re-polled on every pass. This turns the old O(N) re-poll-everything pass
//! into "poll only what was woken", while preserving deterministic execution order:
//! tasks are always polled in creation (task-id) order, never wake order.
//!
//! Correctness rests on the invariant that every intra-pump `Pending -> Ready`
//! transition wakes the task: workflow channels store and wake the real waker, local
//! activities block on a `oneshot` (real waker), spawned-task joins are woken here
//! when the awaited task completes (see `join_wakers`), and external results
//! (regular activities, timers, child workflows, signals) either resolve on the first
//! poll from replay history or park permanently for the rest of the decision task —
//! they never transition mid-pump, so never needing a wake is correct.
//!
//! Condition waiters (`await_condition`, ADR 0005) are the one primitive with no
//! event to wake on: a parked predicate over workflow-local state is instead
//! re-armed by the pump itself at quiescence — when a pass would otherwise conclude
//! all-blocked, every parked condition waiter is woken (tasks are still polled in
//! creation order) and the pump runs again, converging once a wake-pass resolves no
//! condition. See `execute_until_all_blocked`.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use tracing::debug;

use crate::condition::ConditionWaiters;

/// Per-task wake state backing a task's [`Waker`].
///
/// `ready` starts `true` so a freshly spawned task is polled on its first pass.
/// Waking (from a channel, join, local-activity oneshot, …) sets it back to `true`;
/// the pump clears it immediately before polling. Only tasks with `ready == true`
/// are polled, so blocked tasks are not re-polled until something wakes them.
struct TaskWaker {
    ready: AtomicBool,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.ready.store(true, Ordering::SeqCst);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.ready.store(true, Ordering::SeqCst);
    }
}

/// Shared registry of wakers parked on a spawned task's completion, keyed by the
/// awaited task's id. A [`JoinHandle`](crate::context::JoinHandle) that finds its
/// target incomplete registers its waker here; the pump drains and wakes them when
/// that task completes, so a blocked joiner is re-polled without re-polling every task.
pub type JoinWakers = Arc<Mutex<HashMap<u64, Vec<Waker>>>>;

/// Task state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Task is ready to be polled
    Ready,
    /// Task is blocked waiting for something
    Blocked,
    /// Task has completed
    Completed,
}

/// A workflow task that can be executed by the dispatcher
pub struct WorkflowTask {
    /// Unique task ID
    pub id: u64,
    /// Task name for debugging
    pub name: String,
    /// The future to execute
    future: Pin<Box<dyn Future<Output = Box<dyn Any + Send>> + Send>>,
    /// Current state of the task
    state: TaskState,
    /// Wake state backing `waker`; the pump reads/clears `ready` to decide whether
    /// this task should be polled.
    waker_state: Arc<TaskWaker>,
    /// The real waker handed to the task's future when polled. Cloning it is cheap
    /// (an `Arc` bump); primitives store the clone and call `wake()` to re-arm the task.
    waker: Waker,
}

impl WorkflowTask {
    /// Create a new workflow task
    pub fn new<F, T>(id: u64, name: String, future: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        // Wrap the future to type-erase its output
        let boxed = Box::pin(async move {
            let result = future.await;
            Box::new(result) as Box<dyn Any + Send>
        });

        // A new task starts `ready` so it is polled on its first pass.
        let waker_state = Arc::new(TaskWaker {
            ready: AtomicBool::new(true),
        });
        let waker = Waker::from(waker_state.clone());

        Self {
            id,
            name,
            future: boxed,
            state: TaskState::Ready,
            waker_state,
            waker,
        }
    }

    /// Poll the task's future using its own real waker.
    fn poll(&mut self) -> Poll<Box<dyn Any + Send>> {
        // Clone (cheap Arc bump) so the immutable borrow of `self.waker` does not
        // conflict with the mutable borrow of `self.future`.
        let waker = self.waker.clone();
        let mut cx = Context::from_waker(&waker);
        self.future.as_mut().poll(&mut cx)
    }

    /// Whether this task has been woken since it was last polled (and clear the flag).
    fn take_ready(&self) -> bool {
        self.waker_state.ready.swap(false, Ordering::SeqCst)
    }

    /// Whether this task is currently armed to be polled.
    fn is_ready(&self) -> bool {
        self.waker_state.ready.load(Ordering::SeqCst)
    }

    /// Re-arm this task so the next pass polls it.
    fn set_ready(&self) {
        self.waker_state.ready.store(true, Ordering::SeqCst);
    }
}

/// Dispatcher error type
#[derive(Debug, Clone)]
pub enum DispatcherError {
    /// Task not found
    TaskNotFound(u64),
    /// Task already completed
    TaskAlreadyCompleted(u64),
    /// Generic error
    Generic(String),
}

impl std::fmt::Display for DispatcherError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DispatcherError::TaskNotFound(id) => write!(f, "task {} not found", id),
            DispatcherError::TaskAlreadyCompleted(id) => {
                write!(f, "task {} already completed", id)
            }
            DispatcherError::Generic(msg) => write!(f, "{}", msg),
        }
    }
}

impl std::error::Error for DispatcherError {}

/// Deterministic workflow task dispatcher
///
/// The dispatcher maintains a list of tasks and executes them in a deterministic
/// order by polling tasks in creation order until all are blocked.
pub struct WorkflowDispatcher {
    /// List of tasks in creation order
    tasks: Vec<WorkflowTask>,
    /// Task sequence counter
    sequence: u64,
    /// Whether the dispatcher is currently executing
    executing: bool,
    /// Results of completed tasks
    completed_results: Arc<Mutex<HashMap<u64, Box<dyn Any + Send>>>>,
    /// Pending tasks to add (allows spawning while executing)
    pub(crate) pending_tasks: Arc<Mutex<Vec<WorkflowTask>>>,
    /// Wakers parked on a task's completion, keyed by the awaited task id. Drained and
    /// woken by the pump when a task completes, so blocked joiners are re-polled without
    /// re-polling every task. Shared with the [`WorkflowContext`](crate::WorkflowContext)
    /// so its `JoinHandle`s can register interest.
    join_wakers: JoinWakers,
    /// Parked condition waiters (ADR 0005), re-armed at quiescence so predicates
    /// over workflow-local state are re-evaluated once nothing else can run.
    /// Shared with the [`WorkflowContext`](crate::WorkflowContext) so
    /// `await_condition` can register waiters.
    condition_waiters: Arc<ConditionWaiters>,
}

impl WorkflowDispatcher {
    /// Create a new workflow dispatcher
    pub fn new() -> Self {
        Self {
            tasks: Vec::new(),
            sequence: 0,
            executing: false,
            completed_results: Arc::new(Mutex::new(HashMap::new())),
            pending_tasks: Arc::new(Mutex::new(Vec::new())),
            join_wakers: Arc::new(Mutex::new(HashMap::new())),
            condition_waiters: Arc::new(ConditionWaiters::default()),
        }
    }

    /// Get the next task ID
    pub fn next_task_id(&mut self) -> u64 {
        let id = self.sequence;
        self.sequence += 1;
        id
    }

    /// Spawn a new task
    ///
    /// Returns the task ID. If the dispatcher is currently executing,
    /// the task is added to a pending queue and will be added on the next iteration.
    pub fn spawn_task(&mut self, task: WorkflowTask) -> u64 {
        let id = task.id;
        if self.executing {
            // Add to pending queue if we're in the middle of execution
            let mut pending = self.pending_tasks.lock().unwrap();
            pending.push(task);
        } else {
            // Add directly if not executing
            self.tasks.push(task);
        }
        id
    }

    /// Check if a task is complete
    pub fn is_task_complete(&self, task_id: u64) -> bool {
        let results = self.completed_results.lock().unwrap();
        results.contains_key(&task_id)
    }

    /// Get the result of a completed task
    pub fn get_task_result(&self, task_id: u64) -> Option<Box<dyn Any + Send>> {
        let mut results = self.completed_results.lock().unwrap();
        results.remove(&task_id)
    }

    /// Get a clone of the completed_results Arc for lock-free access from JoinHandles
    pub fn get_completed_results_arc(&self) -> Arc<Mutex<HashMap<u64, Box<dyn Any + Send>>>> {
        self.completed_results.clone()
    }

    /// Get a clone of the join-wakers registry so the context's `JoinHandle`s can
    /// register interest in a spawned task's completion.
    pub fn get_join_wakers_arc(&self) -> JoinWakers {
        self.join_wakers.clone()
    }

    /// Get a clone of the condition-waiter registry so the context's
    /// `await_condition` futures can register waiters the pump re-arms at
    /// quiescence.
    pub fn get_condition_waiters_arc(&self) -> Arc<ConditionWaiters> {
        self.condition_waiters.clone()
    }

    /// Execute tasks until all are blocked
    ///
    /// This is the core scheduling algorithm:
    /// 1. Add any pending (spawned) tasks; new tasks start armed (`ready`).
    /// 2. Poll each *ready* task in creation order, clearing its ready flag first.
    ///    A blocked task that was not woken is skipped — it cannot make progress and
    ///    re-polling it would be redundant (it would just re-return `Pending`).
    /// 3. When a task completes, wake any joiners parked on its id.
    /// 4. Repeat while a pass polled at least one task (a poll may have woken another
    ///    task) or new tasks were spawned.
    /// 5. At quiescence (a pass polled nothing and nothing is pending), re-arm any
    ///    parked condition waiters (ADR 0005): wake them all — the pump polls their
    ///    tasks in creation order — so every `await_condition` predicate is
    ///    re-evaluated against the state this pump produced. Repeat the re-arm at
    ///    each subsequent quiescence only while the previous wake-pass resolved at
    ///    least one condition (its continuation may have changed state another
    ///    predicate depends on); converge — and exit — once a wake-pass resolves
    ///    nothing. This terminates because predicates are pure: with no other task
    ///    running between two wake-passes, their answers cannot change.
    /// 6. Exit once a pass polls nothing, no tasks are pending and the condition
    ///    re-arm converged — every remaining task is blocked (or completed).
    ///
    /// Only tasks that were actually woken are polled, so a wake touching one of N
    /// blocked branches costs one poll rather than N. Execution order is unchanged:
    /// ready tasks are always polled in creation (task-id) order, never wake order,
    /// and a skipped blocked task emits no decisions (its command was already
    /// submitted on the poll that blocked it), so the observable decision stream is
    /// byte-for-byte identical to re-polling everything.
    ///
    /// Returns Ok(true) if all tasks completed, Ok(false) if some tasks are still blocked
    pub fn execute_until_all_blocked(&mut self) -> Result<bool, DispatcherError> {
        if self.executing {
            return Err(DispatcherError::Generic(
                "Dispatcher is already executing".to_string(),
            ));
        }

        self.executing = true;

        // Whether a quiescence re-arm of condition waiters may make progress.
        // True initially (this pump's passes may have changed state a predicate
        // parked in an earlier pump depends on); re-enabled whenever a condition
        // resolves; cleared after each re-arm so a wake-pass that resolves
        // nothing ends the loop instead of re-arming forever.
        let mut allow_condition_rearm = true;

        loop {
            // Add any pending tasks that were spawned during execution.
            {
                let mut pending = self.pending_tasks.lock().unwrap();
                if !pending.is_empty() {
                    debug!(
                        pending_count = pending.len(),
                        "adding pending spawned tasks"
                    );
                    self.tasks.append(&mut *pending);
                }
            }

            let mut polled_any = false;

            // Poll each *woken* task in creation order. Skipping blocked-and-unwoken
            // tasks is what avoids the old O(N) re-poll-everything pass.
            for task in &mut self.tasks {
                if task.state == TaskState::Completed {
                    continue;
                }
                // Only poll tasks that have been woken since their last poll. Clearing
                // the flag before polling follows the futures contract: a wake that
                // races in during the poll re-arms the task for the next pass.
                if !task.take_ready() {
                    task.state = TaskState::Blocked;
                    continue;
                }

                polled_any = true;
                debug!(task_id = task.id, task_name = %task.name, "polling task");
                match task.poll() {
                    Poll::Ready(result) => {
                        debug!(task_id = task.id, task_name = %task.name, "task completed");
                        task.state = TaskState::Completed;

                        // Store result.
                        {
                            let mut results = self.completed_results.lock().unwrap();
                            results.insert(task.id, result);
                            debug!(
                                task_id = task.id,
                                result_count = results.len(),
                                "stored task result"
                            );
                        }

                        // Wake any tasks parked on this task's completion (joiners).
                        let parked = self.join_wakers.lock().unwrap().remove(&task.id);
                        if let Some(wakers) = parked {
                            for waker in wakers {
                                waker.wake();
                            }
                        }
                    }
                    Poll::Pending => {
                        debug!(task_id = task.id, task_name = %task.name, "task blocked");
                        task.state = TaskState::Blocked;
                    }
                }
            }

            // A pass that polled nothing and left no pending tasks means every task is
            // stable (blocked or completed): the pump is settled.
            let has_pending = !self.pending_tasks.lock().unwrap().is_empty();
            debug!(
                polled_any,
                has_pending,
                task_count = self.tasks.len(),
                "loop iteration complete"
            );
            if !polled_any && !has_pending {
                // Quiescence: re-arm parked condition waiters so their predicates
                // are re-evaluated (ADR 0005). A resolution since the last re-arm
                // means state may have changed and another wake-pass could help;
                // otherwise, if we already re-armed once without progress, settle.
                if self.condition_waiters.take_resolved() {
                    allow_condition_rearm = true;
                }
                if allow_condition_rearm {
                    allow_condition_rearm = false;
                    let woken = self.condition_waiters.wake_parked();
                    if woken > 0 {
                        debug!(woken, "quiescence: re-armed parked condition waiters");
                        continue;
                    }
                }
                debug!("nothing woken and nothing pending, exiting loop");
                break;
            }
        }

        self.executing = false;

        // Check if all tasks completed
        let all_done = self.tasks.iter().all(|t| t.state == TaskState::Completed);

        Ok(all_done)
    }

    /// Wake a specific task (re-arm it so the next pass polls it)
    ///
    /// This is used by channels and other coordination primitives to unblock tasks
    pub fn wake_task(&mut self, task_id: u64) -> Result<(), DispatcherError> {
        for task in &self.tasks {
            if task.id == task_id {
                if task.state == TaskState::Completed {
                    return Err(DispatcherError::TaskAlreadyCompleted(task_id));
                }
                task.set_ready();
                return Ok(());
            }
        }
        Err(DispatcherError::TaskNotFound(task_id))
    }

    /// Re-arm every not-yet-completed task so the next `execute_until_all_blocked`
    /// polls it again.
    ///
    /// Production paths never need this: tasks are woken through real wakers (channels,
    /// spawned-task joins, the local-activity `oneshot`), and regular
    /// activities/timers/signals resolve when the whole workflow re-runs against fresh
    /// history. It exists for in-process harnesses (the in-memory [`crate::driver`])
    /// that resolve a blocking primitive by mutating shared state the future re-polls —
    /// e.g. firing a mock-clock timer — *without* invoking the parked task's waker. Such
    /// a harness calls this after delivering an external event so the affected task is
    /// re-polled, exactly reproducing the pre-optimization "re-poll everything" behavior
    /// across external steps while keeping the efficient wake-driven settling within a
    /// single pump.
    pub fn rearm_all(&self) {
        for task in &self.tasks {
            if task.state != TaskState::Completed {
                task.set_ready();
            }
        }
    }

    /// Get the number of tasks
    pub fn task_count(&self) -> usize {
        self.tasks.len()
    }

    /// Get the number of ready (armed, not-yet-completed) tasks
    pub fn ready_task_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.state != TaskState::Completed && t.is_ready())
            .count()
    }

    /// Get the number of blocked (parked, not-yet-completed) tasks
    pub fn blocked_task_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.state != TaskState::Completed && !t.is_ready())
            .count()
    }

    /// Get the number of completed tasks
    pub fn completed_task_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.state == TaskState::Completed)
            .count()
    }
}

impl Default for WorkflowDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dispatcher_basic_task() {
        let mut dispatcher = WorkflowDispatcher::new();

        let task = WorkflowTask::new(0, "test".to_string(), async { 42 });
        dispatcher.spawn_task(task);

        let all_done = dispatcher.execute_until_all_blocked().unwrap();
        assert!(all_done);
        assert_eq!(dispatcher.completed_task_count(), 1);
    }

    #[test]
    fn test_dispatcher_multiple_tasks() {
        let mut dispatcher = WorkflowDispatcher::new();

        let task1 = WorkflowTask::new(0, "task1".to_string(), async { 1 });
        let task2 = WorkflowTask::new(1, "task2".to_string(), async { 2 });
        let task3 = WorkflowTask::new(2, "task3".to_string(), async { 3 });

        dispatcher.spawn_task(task1);
        dispatcher.spawn_task(task2);
        dispatcher.spawn_task(task3);

        let all_done = dispatcher.execute_until_all_blocked().unwrap();
        assert!(all_done);
        assert_eq!(dispatcher.completed_task_count(), 3);
    }

    #[tokio::test]
    async fn test_dispatcher_with_pending_task() {
        let mut dispatcher = WorkflowDispatcher::new();

        // Create a task that will pend forever
        let task = WorkflowTask::new(0, "pending".to_string(), async {
            std::future::pending::<()>().await;
            42
        });

        dispatcher.spawn_task(task);

        let all_done = dispatcher.execute_until_all_blocked().unwrap();
        assert!(!all_done);
        assert_eq!(dispatcher.blocked_task_count(), 1);
        assert_eq!(dispatcher.completed_task_count(), 0);
    }

    #[test]
    fn test_dispatcher_task_ordering() {
        let mut dispatcher = WorkflowDispatcher::new();

        // Tasks that complete immediately
        let task1 = WorkflowTask::new(0, "task1".to_string(), async { "first" });
        let task2 = WorkflowTask::new(1, "task2".to_string(), async { "second" });
        let task3 = WorkflowTask::new(2, "task3".to_string(), async { "third" });

        dispatcher.spawn_task(task1);
        dispatcher.spawn_task(task2);
        dispatcher.spawn_task(task3);

        dispatcher.execute_until_all_blocked().unwrap();

        // Results should be retrievable in any order
        let result1 = dispatcher.get_task_result(0).unwrap();
        let result2 = dispatcher.get_task_result(1).unwrap();
        let result3 = dispatcher.get_task_result(2).unwrap();

        assert_eq!(*result1.downcast::<&str>().unwrap(), "first");
        assert_eq!(*result2.downcast::<&str>().unwrap(), "second");
        assert_eq!(*result3.downcast::<&str>().unwrap(), "third");
    }

    #[test]
    fn test_is_task_complete() {
        let mut dispatcher = WorkflowDispatcher::new();

        let task = WorkflowTask::new(0, "test".to_string(), async { 42 });
        dispatcher.spawn_task(task);

        assert!(!dispatcher.is_task_complete(0));

        dispatcher.execute_until_all_blocked().unwrap();

        assert!(dispatcher.is_task_complete(0));
    }

    #[test]
    fn test_next_task_id() {
        let mut dispatcher = WorkflowDispatcher::new();

        assert_eq!(dispatcher.next_task_id(), 0);
        assert_eq!(dispatcher.next_task_id(), 1);
        assert_eq!(dispatcher.next_task_id(), 2);
    }

    use std::sync::atomic::AtomicUsize;

    /// A blockable future for poll-accounting tests. It counts every poll, records the
    /// (creation) order in which it is polled, and stays `Pending` — parking the task's
    /// real waker — until its `ready` flag is set. Waking it through the stored waker is
    /// exactly what a channel / join / local-activity does in production.
    struct Gate {
        id: u64,
        polls: Arc<AtomicUsize>,
        poll_order: Arc<Mutex<Vec<u64>>>,
        ready: Arc<AtomicBool>,
        parked: Arc<Mutex<Option<Waker>>>,
    }

    impl Future for Gate {
        type Output = u64;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u64> {
            self.polls.fetch_add(1, Ordering::SeqCst);
            self.poll_order.lock().unwrap().push(self.id);
            if self.ready.load(Ordering::SeqCst) {
                Poll::Ready(self.id)
            } else {
                *self.parked.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }

    /// N blocked branches: the first pump polls each exactly once, and waking a single
    /// branch re-polls only that branch — not all N. This is the O(N)-per-wake ->
    /// O(1)-per-wake reduction the dispatcher optimization targets.
    #[test]
    fn test_blocked_tasks_not_repolled_until_woken() {
        const N: u64 = 50;
        let polls = Arc::new(AtomicUsize::new(0));
        let poll_order = Arc::new(Mutex::new(Vec::new()));

        let mut dispatcher = WorkflowDispatcher::new();
        let mut readies = Vec::new();
        let mut parked_wakers = Vec::new();
        for id in 0..N {
            let ready = Arc::new(AtomicBool::new(false));
            let parked = Arc::new(Mutex::new(None));
            readies.push(ready.clone());
            parked_wakers.push(parked.clone());
            dispatcher.spawn_task(WorkflowTask::new(
                id,
                format!("gate-{id}"),
                Gate {
                    id,
                    polls: polls.clone(),
                    poll_order: poll_order.clone(),
                    ready,
                    parked,
                },
            ));
        }

        // First pump: every branch is polled exactly once, then blocks.
        let all_done = dispatcher.execute_until_all_blocked().unwrap();
        assert!(!all_done);
        assert_eq!(
            polls.load(Ordering::SeqCst),
            N as usize,
            "each branch should be polled exactly once on the first pass"
        );
        assert_eq!(dispatcher.blocked_task_count(), N as usize);

        // Wake a single branch through its stored (real) waker and unblock it.
        let target = 7u64;
        readies[target as usize].store(true, Ordering::SeqCst);
        parked_wakers[target as usize]
            .lock()
            .unwrap()
            .take()
            .expect("branch should have parked its waker")
            .wake();

        let polls_before = polls.load(Ordering::SeqCst);
        let all_done = dispatcher.execute_until_all_blocked().unwrap();
        assert!(!all_done);
        let extra = polls.load(Ordering::SeqCst) - polls_before;

        // Only the woken branch is re-polled (1 poll), not all N. The old
        // re-poll-everything pump would have polled all N remaining branches.
        assert_eq!(
            extra, 1,
            "waking one of {N} blocked branches must re-poll only that branch"
        );
        assert!(dispatcher.is_task_complete(target));
        assert_eq!(dispatcher.blocked_task_count(), (N - 1) as usize);
    }

    /// When several branches are woken before a pump, they are polled in creation
    /// (task-id) order, never wake order — the determinism guarantee replay relies on.
    #[test]
    fn test_woken_tasks_polled_in_creation_order() {
        const N: u64 = 6;
        let polls = Arc::new(AtomicUsize::new(0));
        let poll_order = Arc::new(Mutex::new(Vec::new()));

        let mut dispatcher = WorkflowDispatcher::new();
        let mut parked_wakers = Vec::new();
        for id in 0..N {
            let parked = Arc::new(Mutex::new(None));
            parked_wakers.push(parked.clone());
            dispatcher.spawn_task(WorkflowTask::new(
                id,
                format!("gate-{id}"),
                Gate {
                    id,
                    polls: polls.clone(),
                    poll_order: poll_order.clone(),
                    ready: Arc::new(AtomicBool::new(false)),
                    parked,
                },
            ));
        }

        dispatcher.execute_until_all_blocked().unwrap();
        poll_order.lock().unwrap().clear();

        // Wake the branches in a deliberately scrambled order.
        for &id in &[4u64, 1, 5, 0, 3, 2] {
            parked_wakers[id as usize]
                .lock()
                .unwrap()
                .take()
                .expect("branch should have parked its waker")
                .wake();
        }

        dispatcher.execute_until_all_blocked().unwrap();

        // Despite the scrambled wake order, the pump polls in ascending task-id order.
        assert_eq!(*poll_order.lock().unwrap(), vec![0, 1, 2, 3, 4, 5]);
    }
}
