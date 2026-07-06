//! Unit-testing baseline that drives the **real** [`WorkflowContext`] — the Go-parity
//! core for testing workflows without a Cadence server.
//!
//! Unlike the now-removed legacy `TestWorkflowContext` mimic (which reimplemented a
//! parallel context and so could not test the workflows you actually deploy), this environment
//! runs the genuine [`WorkflowContext`]/dispatcher via the in-memory
//! [`WorkflowDriver`]. It resolves activities by
//! running real closures or mocked values, auto-fires timers on a mock clock, and
//! supports signals, versions, side effects and child workflows in-test.
//!
//! On top of that baseline it adds the Go-testsuite convenience layer: per-argument
//! mock matching ([`with_args`](MockCallBuilder::with_args), match-any default),
//! fluent per-call configuration ([`returns`](MockCallBuilder::returns) /
//! [`errors`](MockCallBuilder::errors) / [`runs`](MockCallBuilder::runs) /
//! [`after`](MockCallBuilder::after) on the virtual clock, with `.runs` closures and
//! completion listeners firing at the delayed *delivery* time, as in Go) with
//! matcher-scoped cardinality (`.once()` / `.times(n)`) checked by
//! [`assert_expectations`](TestRunResult::assert_expectations), fallthrough to real
//! [`register_activity`](WorkflowTestEnv::register_activity) /
//! [`register_workflow`](WorkflowTestEnv::register_workflow) implementations when no
//! mock matches, lifecycle listeners,
//! [`register_delayed_callback`](WorkflowTestEnv::register_delayed_callback)
//! that fires at workflow time, cron `last_completion_result`, per-attempt
//! activity results for retry simulation, and a header/propagation seam
//! ([`set_start_header`](WorkflowTestEnv::set_start_header) +
//! [`set_context_propagators`](WorkflowTestEnv::set_context_propagators), Go's
//! `SetHeader`): the start header is extracted into the workflow's propagation
//! context before it runs, and every outbound activity/child invocation's injected
//! header is observable via
//! [`activity_outbound_header`](TestRunResult::activity_outbound_header). A
//! [`cancel_workflow`](WorkflowTestEnv::cancel_workflow) /
//! [`cancel_workflow_after`](WorkflowTestEnv::cancel_workflow_after) trigger
//! simulates the server's `WorkflowExecutionCancelRequested` (Go's
//! `env.CancelWorkflow()`), delivered to the workflow's root cancellation scope.
//!
//! Child-workflow mocks are keyed by workflow **type**, matching Go's `OnWorkflow`
//! (see [`on_child_workflow_call`](WorkflowTestEnv::on_child_workflow_call)); a call
//! can be narrowed to one child instance with
//! [`with_workflow_id`](MockCallBuilder::with_workflow_id). Real (registered)
//! children run on nested drivers: continue-as-new re-runs the continued type/input
//! until a final outcome, and signals reach a running real child through
//! [`register_delayed_callback_for_child`](WorkflowTestEnv::register_delayed_callback_for_child).
//!
//! ```ignore
//! let mut env = WorkflowTestEnv::new();
//! env.on_activity_call("double")
//!     .with_args(serde_json::json!(21))
//!     .runs(|args| {
//!         let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
//!         Ok(serde_json::to_vec(&(n * 2)).unwrap())
//!     })
//!     .once();
//!
//! let run = env.execute(|ctx| async move {
//!     let out = ctx.execute_activity("double", Some(serde_json::to_vec(&21).unwrap()), Default::default()).await?;
//!     Ok(out)
//! });
//!
//! run.assert_expectations();
//! let n: i32 = serde_json::from_slice(&run.unwrap_output()).unwrap();
//! assert_eq!(n, 42);
//! ```

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crabdance_core::{
    ContextPropagator, PropagationCarrier, PropagationContext, WorkflowExecution, WorkflowInfo,
    WorkflowType,
};
use crabdance_workflow::commands::{StartChildWorkflowCommand, WorkflowCommand};
use crabdance_workflow::context::{QueryError, WorkflowContext};
use crabdance_workflow::future::{
    ActivityFailureInfo, ActivityFailureType, DefaultWorkflowError, WorkflowError,
};
use crabdance_workflow::{
    CommandRecord, CommandResolver, DelayedCallback, DriverOutcome, Resolution, WorkflowDriver,
};

type ActivityClosure = Arc<dyn Fn(Option<Vec<u8>>) -> Result<Vec<u8>, String> + Send + Sync>;
/// A registered *real* workflow implementation, runnable as a child workflow when no
/// child mock matches (Go's `RegisterWorkflow` fallthrough). Receives the child's own
/// live [`WorkflowContext`] and the invocation's input bytes.
type WorkflowClosure = Arc<
    dyn Fn(
            WorkflowContext,
            Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>>
        + Send
        + Sync,
>;
/// A lifecycle listener taking the operation's name (activity/child id).
type NameListener = Arc<dyn Fn(&str) + Send + Sync>;
/// A lifecycle listener taking the name and whether the operation succeeded.
type NameSuccessListener = Arc<dyn Fn(&str, bool) + Send + Sync>;
/// A delayed callback: a relative workflow-time delay and a one-shot closure.
type DelayedEntry = (Duration, Box<dyn FnOnce(&WorkflowContext) + Send>);
/// A one-shot callback addressed to a real child run (receives the *child's*
/// live [`WorkflowContext`]).
type ChildCallback = Box<dyn FnOnce(&WorkflowContext) + Send>;
/// Child-addressed callbacks grouped by workflow id, each with its absolute
/// virtual-clock deadline (unix-epoch nanoseconds).
type ChildCallbackMap = HashMap<String, Vec<(i64, ChildCallback)>>;

/// Matches a mock call against an invocation's serialized arguments (Go's
/// `mock.Anything` / argument-equality semantics).
#[derive(Clone, Debug, Default)]
pub enum ArgMatcher {
    /// Match any arguments — the default (Go's `mock.Anything`).
    #[default]
    Any,
    /// Match when the input bytes parse as JSON equal to this value.
    /// `Json(Value::Null)` also matches absent (`None`) args.
    Json(serde_json::Value),
    /// Match the exact raw input bytes (`None` matches absent args).
    Bytes(Option<Vec<u8>>),
}

impl ArgMatcher {
    fn matches(&self, args: &Option<Vec<u8>>) -> bool {
        match self {
            ArgMatcher::Any => true,
            ArgMatcher::Json(expected) => match args {
                Some(bytes) => serde_json::from_slice::<serde_json::Value>(bytes)
                    .map(|actual| actual == *expected)
                    .unwrap_or(false),
                None => expected.is_null(),
            },
            ArgMatcher::Bytes(expected) => args == expected,
        }
    }

    fn describe(&self) -> String {
        match self {
            ArgMatcher::Any => "<any>".to_string(),
            ArgMatcher::Json(v) => v.to_string(),
            ArgMatcher::Bytes(Some(b)) => String::from_utf8_lossy(b).into_owned(),
            ArgMatcher::Bytes(None) => "<none>".to_string(),
        }
    }
}

/// How a matched mock call produces its result.
#[derive(Clone, Default)]
enum MockBehavior {
    /// Registered but not yet configured — invoking it is a harness misconfiguration.
    #[default]
    Unset,
    /// Always return this fixed result (Ok bytes or Err reason).
    Value(Result<Vec<u8>, String>),
    /// Run this closure against the invocation's input bytes.
    Func(ActivityClosure),
    /// Return successive results on successive invocations of *this call* (retry
    /// simulation); the last entry repeats once exhausted.
    Seq(Vec<Result<Vec<u8>, String>>),
}

/// One configured mock call: an argument matcher plus its behavior, optional
/// virtual-time delay, and optional cardinality expectation — the Rust analogue of
/// Go's `MockCallWrapper` (`Return`/`Run`/`After`/`Times`).
#[derive(Clone, Default)]
struct MockCall {
    matcher: ArgMatcher,
    behavior: MockBehavior,
    /// Deliver the result only after this much *virtual* (mock-clock) time.
    delay: Option<Duration>,
    /// Expected invocation count for this specific call, checked by
    /// [`TestRunResult::assert_expectations`].
    expected_calls: Option<usize>,
    /// Child-workflow mocks only: restrict this call to invocations with this
    /// workflow **id** (set via [`MockCallBuilder::with_workflow_id`]). `None`
    /// matches any instance of the mocked workflow type.
    child_workflow_id: Option<String>,
}

impl MockCall {
    /// Whether this call accepts the invocation's instance id (`None` for
    /// activities, `Some(workflow_id)` for child workflows).
    fn matches_instance(&self, instance_id: Option<&str>) -> bool {
        self.child_workflow_id
            .as_deref()
            .is_none_or(|expected| instance_id == Some(expected))
    }
}

/// Which mock table a call lives in (used to key per-call invocation counts).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum MockKind {
    Activity,
    ChildWorkflow,
}

impl MockKind {
    fn noun(self) -> &'static str {
        match self {
            MockKind::Activity => "activity",
            MockKind::ChildWorkflow => "child workflow",
        }
    }
}

/// Per-call invocation-count key: (table, name, index of the call within the name).
type CallKey = (MockKind, String, usize);

/// A matcher-scoped cardinality expectation captured at `execute` time.
#[derive(Clone)]
struct Expectation {
    kind: MockKind,
    name: String,
    matcher: ArgMatcher,
    /// Child-workflow mocks only: the `.with_workflow_id(...)` restriction, echoed
    /// in assertion messages.
    child_workflow_id: Option<String>,
    index: usize,
    expected: usize,
}

/// Lifecycle listeners fired as the workflow schedules and resolves operations.
/// Closures are `Fn` so they may fire many times across a run.
#[derive(Clone, Default)]
struct Listeners {
    activity_scheduled: Vec<NameListener>,
    activity_completed: Vec<NameSuccessListener>,
    child_scheduled: Vec<NameListener>,
    child_completed: Vec<NameSuccessListener>,
    timer_scheduled: Vec<Arc<dyn Fn() + Send + Sync>>,
}

/// A test environment that drives the real `WorkflowContext` to completion in-process.
#[derive(Default)]
pub struct WorkflowTestEnv {
    /// Configured mock calls per activity type, in registration order.
    activity_mocks: HashMap<String, Vec<MockCall>>,
    /// Configured mock calls per child-workflow **type**, in registration order
    /// (Go's `OnWorkflow` keys mocks by the workflow function's registered name).
    /// Individual calls may further restrict themselves to a specific workflow id
    /// via [`MockCallBuilder::with_workflow_id`].
    child_mocks: HashMap<String, Vec<MockCall>>,
    /// Real activity implementations, executed when no mock call matches (Go's
    /// `RegisterActivity` fallthrough).
    registered_activities: HashMap<String, ActivityClosure>,
    /// Real workflow implementations keyed by workflow *type*, executed as a nested
    /// in-memory run when a child workflow is invoked with no matching mock (Go's
    /// `RegisterWorkflow` fallthrough).
    registered_workflows: HashMap<String, WorkflowClosure>,
    signals: Vec<(String, Vec<u8>)>,
    change_versions: HashMap<String, i32>,
    start_time_nanos: i64,
    workflow_id: String,
    run_id: String,
    listeners: Listeners,
    last_completion_result: Option<Vec<u8>>,
    /// Callbacks to fire at workflow-time offsets (drained on `execute`).
    delayed_callbacks: Mutex<Vec<DelayedEntry>>,
    /// Callbacks addressed to a *real child* run by workflow id, fired at
    /// workflow-time offsets on the child's own driver (drained on `execute`).
    delayed_child_callbacks: Mutex<Vec<(String, Duration, ChildCallback)>>,
    /// The workflow's start header (Go's `SetHeader`): extracted through the
    /// configured propagators into the workflow's propagation context before it runs.
    start_header: PropagationCarrier,
    /// Propagators run against the start header on the way in and against the live
    /// propagation context on every outbound activity/child scheduling (the worker's
    /// `context_propagators` seam).
    context_propagators: Vec<Arc<dyn ContextPropagator>>,
}

/// Fluent configuration for a single mock call, returned by
/// [`WorkflowTestEnv::on_activity_call`] / [`WorkflowTestEnv::on_child_workflow_call`]
/// (and the legacy `on_activity*` helpers) — the Rust analogue of Go's
/// `MockCallWrapper`.
///
/// Calls are matched in registration order; the first call whose matcher accepts the
/// invocation's args (preferring calls whose `.times(n)` budget is not yet exhausted)
/// wins. Register more-specific matchers before a catch-all `Any` mock.
pub struct MockCallBuilder<'a> {
    call: &'a mut MockCall,
    kind: MockKind,
}

impl MockCallBuilder<'_> {
    /// Match this call only when the invocation's args parse as JSON equal to `args`
    /// (`serde_json::Value` equality; `json!(null)` also matches absent args).
    /// Without `with_args*`, the call matches any arguments (Go's `mock.Anything`).
    pub fn with_args(self, args: serde_json::Value) -> Self {
        self.call.matcher = ArgMatcher::Json(args);
        self
    }

    /// Child-workflow mocks only: match this call only when the invocation's
    /// [`ChildWorkflowOptions::workflow_id`](crabdance_core::ChildWorkflowOptions)
    /// equals `workflow_id`.
    ///
    /// Child mocks are keyed by workflow **type**
    /// ([`on_child_workflow_call`](WorkflowTestEnv::on_child_workflow_call), matching
    /// Go's `OnWorkflow`); this matcher narrows a call to one specific child
    /// *instance*, e.g. to give two children of the same type different results.
    ///
    /// # Panics
    /// Panics when chained on an activity mock — activities have no workflow id.
    pub fn with_workflow_id(self, workflow_id: &str) -> Self {
        assert!(
            self.kind == MockKind::ChildWorkflow,
            "with_workflow_id is a child-workflow matcher; activity mocks are keyed \
             by activity type only"
        );
        self.call.child_workflow_id = Some(workflow_id.to_string());
        self
    }

    /// Match this call only on these exact raw input bytes (`None` matches absent args).
    pub fn with_args_bytes(self, args: Option<Vec<u8>>) -> Self {
        self.call.matcher = ArgMatcher::Bytes(args);
        self
    }

    /// Resolve with this successful result (Go's `.Return(result, nil)`).
    pub fn returns(self, result: Vec<u8>) -> Self {
        self.call.behavior = MockBehavior::Value(Ok(result));
        self
    }

    /// Resolve as a failure with this reason (Go's `.Return(nil, err)`).
    pub fn errors(self, reason: impl Into<String>) -> Self {
        self.call.behavior = MockBehavior::Value(Err(reason.into()));
        self
    }

    /// Resolve by running `func` against the invocation's input bytes — it can inspect
    /// the args and compute the result (Go's `.Run(fn)` + returning from the mock).
    ///
    /// With [`after`](Self::after) the closure runs at the *delivery* deadline on the
    /// virtual clock — after the wait, exactly like Go's `.After(d)` + `.Run(fn)` —
    /// not when the operation is scheduled.
    pub fn runs<F>(self, func: F) -> Self
    where
        F: Fn(Option<Vec<u8>>) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    {
        self.call.behavior = MockBehavior::Func(Arc::new(func));
        self
    }

    /// Resolve with successive results on successive invocations of this call (retry
    /// simulation); the last entry repeats once exhausted.
    ///
    /// Panics if `results` is empty (an empty sequence is a harness misconfiguration,
    /// not a valid mock).
    pub fn returns_sequence(self, results: Vec<Result<Vec<u8>, String>>) -> Self {
        assert!(
            !results.is_empty(),
            "returns_sequence requires at least one result"
        );
        self.call.behavior = MockBehavior::Seq(results);
        self
    }

    /// Deliver the result only after `delay` of *virtual* (mock-clock) time — the
    /// completion is scheduled on the environment's virtual clock, exactly like a
    /// timer, so it interleaves deterministically with timers and other delayed
    /// completions in deadline order (Go's `.After(d)`).
    pub fn after(self, delay: Duration) -> Self {
        self.call.delay = Some(delay);
        self
    }

    /// Expect this call to be invoked exactly once (Go's `.Once()`). Verified by
    /// [`TestRunResult::assert_expectations`].
    pub fn once(self) -> Self {
        self.times(1)
    }

    /// Expect this call to be invoked exactly `n` times (Go's `.Times(n)`). Verified
    /// by [`TestRunResult::assert_expectations`].
    pub fn times(self, n: usize) -> Self {
        self.call.expected_calls = Some(n);
        self
    }

    /// Expect this call to never be invoked (Go's `.Never()`).
    pub fn never(self) -> Self {
        self.times(0)
    }
}

impl WorkflowTestEnv {
    pub fn new() -> Self {
        Self {
            workflow_id: "test-workflow".to_string(),
            run_id: "test-run".to_string(),
            ..Default::default()
        }
    }

    /// Register a new mock call for an activity type and return its fluent
    /// configuration (Go's `OnActivity`): chain
    /// [`with_args`](MockCallBuilder::with_args) /
    /// [`returns`](MockCallBuilder::returns) / [`errors`](MockCallBuilder::errors) /
    /// [`runs`](MockCallBuilder::runs) / [`after`](MockCallBuilder::after) /
    /// [`once`](MockCallBuilder::once) / [`times`](MockCallBuilder::times).
    ///
    /// Multiple calls may be registered for the same activity type — e.g. different
    /// args yielding different results. Calls match in registration order (see
    /// [`MockCallBuilder`]).
    pub fn on_activity_call(&mut self, activity_type: &str) -> MockCallBuilder<'_> {
        Self::new_mock_call(&mut self.activity_mocks, activity_type, MockKind::Activity)
    }

    /// Register a new mock call for a child workflow — keyed by workflow **type**,
    /// exactly like Go's `OnWorkflow` — and return its fluent configuration,
    /// mirroring [`on_activity_call`](Self::on_activity_call).
    ///
    /// The keying rule: mocks and [`register_workflow`](Self::register_workflow)
    /// fallthroughs both key by the workflow *type* the parent passes to
    /// `execute_child_workflow`. A mock therefore matches every child instance of
    /// that type; chain [`with_workflow_id`](MockCallBuilder::with_workflow_id) to
    /// restrict a call to one specific child workflow id.
    pub fn on_child_workflow_call(&mut self, workflow_type: &str) -> MockCallBuilder<'_> {
        Self::new_mock_call(
            &mut self.child_mocks,
            workflow_type,
            MockKind::ChildWorkflow,
        )
    }

    fn new_mock_call<'a>(
        mocks: &'a mut HashMap<String, Vec<MockCall>>,
        name: &str,
        kind: MockKind,
    ) -> MockCallBuilder<'a> {
        let calls = mocks.entry(name.to_string()).or_default();
        calls.push(MockCall::default());
        MockCallBuilder {
            call: calls.last_mut().expect("call just pushed"),
            kind,
        }
    }

    /// Register a *real* activity implementation, executed whenever the activity is
    /// invoked and no mock call matches its arguments (Go's `RegisterActivity`
    /// fallthrough). An invocation with neither a matching mock nor a registered
    /// implementation fails the operation with a clear message.
    pub fn register_activity<F>(&mut self, activity_type: &str, func: F) -> &mut Self
    where
        F: Fn(Option<Vec<u8>>) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    {
        self.registered_activities
            .insert(activity_type.to_string(), Arc::new(func));
        self
    }

    /// Register a *real* workflow implementation by workflow **type**, executed as a
    /// nested in-memory run whenever a child workflow of that type is invoked and no
    /// child mock matches (Go's `RegisterWorkflow` fallthrough; mocks are also keyed
    /// by type — see [`on_child_workflow_call`](Self::on_child_workflow_call)).
    ///
    /// The child runs against the same mock tables, registered activities and
    /// listeners as the parent, on its own driver: its start time is the parent's
    /// current virtual time, and any virtual time it consumes (timers, `.after`
    /// delays) advances the parent's clock when its result is delivered. An
    /// invocation with neither a matching mock nor a registered implementation fails
    /// the operation with a clear message.
    ///
    /// A real child that **continues as new** is re-run in place with the
    /// continue-as-new type and input (looked up in this same registry), repeating
    /// until it completes, fails or blocks; the parent observes only the final
    /// result, as against a real server. Signals can be delivered into the running
    /// child with
    /// [`register_delayed_callback_for_child`](Self::register_delayed_callback_for_child).
    pub fn register_workflow<F, Fut>(&mut self, workflow_type: &str, func: F) -> &mut Self
    where
        F: Fn(WorkflowContext, Option<Vec<u8>>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
    {
        self.registered_workflows.insert(
            workflow_type.to_string(),
            Arc::new(move |ctx, args| Box::pin(func(ctx, args))),
        );
        self
    }

    /// Mock an activity to always return `result` (encoded bytes).
    /// Shorthand for `on_activity_call(activity_type).returns(result)`.
    pub fn on_activity(&mut self, activity_type: &str, result: Vec<u8>) -> MockCallBuilder<'_> {
        self.on_activity_call(activity_type).returns(result)
    }

    /// Mock an activity to always fail with `reason`.
    /// Shorthand for `on_activity_call(activity_type).errors(reason)`.
    pub fn on_activity_error(&mut self, activity_type: &str, reason: &str) -> MockCallBuilder<'_> {
        self.on_activity_call(activity_type).errors(reason)
    }

    /// Mock an activity by running `func` against its input bytes.
    /// Shorthand for `on_activity_call(activity_type).runs(func)`.
    pub fn on_activity_fn<F>(&mut self, activity_type: &str, func: F) -> MockCallBuilder<'_>
    where
        F: Fn(Option<Vec<u8>>) -> Result<Vec<u8>, String> + Send + Sync + 'static,
    {
        self.on_activity_call(activity_type).runs(func)
    }

    /// Mock an activity to return successive results on successive invocations — the
    /// building block for retry simulation (e.g. fail once, then succeed). The last
    /// result repeats once the sequence is exhausted.
    /// Shorthand for `on_activity_call(activity_type).returns_sequence(results)`.
    ///
    /// Panics if `results` is empty (an empty sequence is a harness misconfiguration,
    /// not a valid mock).
    pub fn on_activity_attempts(
        &mut self,
        activity_type: &str,
        results: Vec<Result<Vec<u8>, String>>,
    ) -> MockCallBuilder<'_> {
        assert!(
            !results.is_empty(),
            "on_activity_attempts requires at least one result for '{activity_type}'"
        );
        self.on_activity_call(activity_type)
            .returns_sequence(results)
    }

    /// Mock a child workflow (by workflow **type** — see
    /// [`on_child_workflow_call`](Self::on_child_workflow_call) for the keying rule)
    /// to return `result`.
    /// Shorthand for `on_child_workflow_call(workflow_type).returns(result)`.
    pub fn on_child_workflow(
        &mut self,
        workflow_type: &str,
        result: Vec<u8>,
    ) -> MockCallBuilder<'_> {
        self.on_child_workflow_call(workflow_type).returns(result)
    }

    /// Mock a child workflow (by workflow **type** — see
    /// [`on_child_workflow_call`](Self::on_child_workflow_call) for the keying rule)
    /// to fail with `reason`.
    /// Shorthand for `on_child_workflow_call(workflow_type).errors(reason)`.
    pub fn on_child_workflow_error(
        &mut self,
        workflow_type: &str,
        reason: &str,
    ) -> MockCallBuilder<'_> {
        self.on_child_workflow_call(workflow_type).errors(reason)
    }

    /// Queue a signal to be delivered to the workflow before it runs.
    pub fn signal(&mut self, signal_name: &str, payload: Vec<u8>) -> &mut Self {
        self.signals.push((signal_name.to_string(), payload));
        self
    }

    /// Pin a `get_version` result for `change_id` (so version-gated branches are
    /// exercised deterministically).
    pub fn set_version(&mut self, change_id: &str, version: i32) -> &mut Self {
        self.change_versions.insert(change_id.to_string(), version);
        self
    }

    /// Set the deterministic workflow start time (unix-epoch nanoseconds).
    pub fn set_start_time_nanos(&mut self, nanos: i64) -> &mut Self {
        self.start_time_nanos = nanos;
        self
    }

    /// Seed the cron previous-run result returned by `ctx.last_completion_result()`
    /// (Go's `SetLastCompletionResult`).
    pub fn set_last_completion_result(&mut self, result: Vec<u8>) -> &mut Self {
        self.last_completion_result = Some(result);
        self
    }

    /// Set the workflow's start header (Go's `SetHeader`). Before the workflow runs
    /// it is extracted through the configured
    /// [`context propagators`](Self::set_context_propagators) into the workflow's
    /// propagation context — mirroring how the worker seeds the context from the
    /// started event's header. Without propagators nothing is extracted.
    pub fn set_start_header(&mut self, header: PropagationCarrier) -> &mut Self {
        self.start_header = header;
        self
    }

    /// Set a single start-header field (convenience over
    /// [`set_start_header`](Self::set_start_header)).
    pub fn set_start_header_field(
        &mut self,
        key: impl Into<String>,
        value: impl Into<Vec<u8>>,
    ) -> &mut Self {
        self.start_header.insert(key.into(), value.into());
        self
    }

    /// Configure the `ContextPropagator`s the environment runs at the header
    /// boundaries (the worker's `context_propagators` option): extracting the start
    /// header into the workflow's propagation context on the way in, and injecting
    /// the live propagation context into every outbound activity / child-workflow
    /// header — observable via
    /// [`TestRunResult::activity_outbound_header`] /
    /// [`TestRunResult::child_outbound_header`].
    pub fn set_context_propagators(
        &mut self,
        propagators: Vec<Arc<dyn ContextPropagator>>,
    ) -> &mut Self {
        self.context_propagators = propagators;
        self
    }

    /// Register a callback to fire after `delay` of workflow (mock-clock) time, e.g. to
    /// deliver a signal mid-run (Go's `RegisterDelayedCallback`). The callback receives
    /// the live [`WorkflowContext`].
    pub fn register_delayed_callback<F>(&mut self, delay: Duration, callback: F) -> &mut Self
    where
        F: FnOnce(&WorkflowContext) + Send + 'static,
    {
        self.delayed_callbacks
            .lock()
            .unwrap()
            .push((delay, Box::new(callback)));
        self
    }

    /// Request workflow cancellation as early as possible — the testsuite analogue of
    /// Go's `env.CancelWorkflow()` called before the workflow observes anything else.
    /// Shorthand for `cancel_workflow_after(Duration::ZERO)`.
    ///
    /// Delivered to the workflow's root cancellation scope
    /// (`WorkflowContext::deliver_cancellation`) at the workflow's first blocking
    /// point, exactly like any other delayed callback (see
    /// [`cancel_workflow_after`](Self::cancel_workflow_after) for the mechanics and
    /// its "must block at least once" caveat) — for a workflow that immediately
    /// awaits something (a signal, `ctx.cancelled()`, a timer, an activity, ...) this
    /// is indistinguishable from cancelling before the workflow ever runs, since
    /// nothing else can have happened yet. A workflow that returns `Ok` after
    /// observing the cancellation still completes normally — cancellation is
    /// advisory to the workflow's own control flow, not a forced failure.
    pub fn cancel_workflow(&mut self) -> &mut Self {
        self.cancel_workflow_after(Duration::ZERO)
    }

    /// Request workflow cancellation after `delay` of workflow (mock-clock) time,
    /// interleaved with timers and other delayed callbacks/completions — the
    /// testsuite analogue of Go's `env.CancelWorkflow()` invoked from
    /// `env.RegisterDelayedCallback(...)`, folded into one call.
    ///
    /// Delivers a workflow-level cancellation to the root cancellation scope
    /// (`WorkflowContext::deliver_cancellation`, the engine seam `deliver_cancellation`
    /// wires up for a real `WorkflowExecutionCancelRequested`): this synchronously
    /// emits cancel decisions for every in-flight operation in the scope tree, in
    /// creation order, and wakes any `ctx.cancelled()` / `ctx.is_cancelled()`
    /// observers. A workflow that returns `Ok` after observing the cancellation still
    /// completes normally (only an `Err` whose `is_cancelled()` is true surfaces as a
    /// cancelled run).
    ///
    /// Like [`register_delayed_callback`](Self::register_delayed_callback), this
    /// piggybacks on the workflow *blocking* at least once: a workflow that runs to
    /// completion without ever awaiting anything finishes before any pending
    /// callback (including a `Duration::ZERO` one) is drained, so the cancellation
    /// would never be observed. Give the workflow something to block on (a signal,
    /// `ctx.cancelled()`, a timer, an activity, ...) if you need the cancellation to
    /// actually land.
    pub fn cancel_workflow_after(&mut self, delay: Duration) -> &mut Self {
        self.register_delayed_callback(delay, |ctx| ctx.deliver_cancellation())
    }

    /// Register a callback addressed to a **real child** run (identified by its
    /// workflow id), fired after `delay` of workflow (mock-clock) time on the
    /// environment's shared virtual timeline. The callback receives the *child's*
    /// live [`WorkflowContext`] — the seam for delivering a signal into a nested
    /// real child, which [`register_delayed_callback`](Self::register_delayed_callback)
    /// cannot reach (its callbacks run against the parent context, and the parent's
    /// clock is paused while the nested child runs).
    ///
    /// Semantics:
    /// - `delay` is measured from the environment's start time, the same timeline as
    ///   `register_delayed_callback`; if the child starts later than the deadline,
    ///   the callback fires as soon as the child would otherwise block.
    /// - Callbacks survive a child continue-as-new: one left unfired when a run
    ///   continues as new is delivered into the continued run.
    /// - Callbacks address *real* child runs only. If the child is mocked (or never
    ///   invoked), no nested run exists and the callback is never delivered — mock
    ///   the child's final result instead of signaling it.
    pub fn register_delayed_callback_for_child<F>(
        &mut self,
        workflow_id: &str,
        delay: Duration,
        callback: F,
    ) -> &mut Self
    where
        F: FnOnce(&WorkflowContext) + Send + 'static,
    {
        self.delayed_child_callbacks.lock().unwrap().push((
            workflow_id.to_string(),
            delay,
            Box::new(callback),
        ));
        self
    }

    /// Listen for each activity scheduling (Go's activity-start listener).
    pub fn on_activity_scheduled<F: Fn(&str) + Send + Sync + 'static>(
        &mut self,
        listener: F,
    ) -> &mut Self {
        self.listeners.activity_scheduled.push(Arc::new(listener));
        self
    }

    /// Listen for each activity completion, with whether it succeeded.
    pub fn on_activity_completed<F: Fn(&str, bool) + Send + Sync + 'static>(
        &mut self,
        listener: F,
    ) -> &mut Self {
        self.listeners.activity_completed.push(Arc::new(listener));
        self
    }

    /// Listen for each child-workflow scheduling.
    pub fn on_child_scheduled<F: Fn(&str) + Send + Sync + 'static>(
        &mut self,
        listener: F,
    ) -> &mut Self {
        self.listeners.child_scheduled.push(Arc::new(listener));
        self
    }

    /// Listen for each child-workflow completion, with whether it succeeded.
    pub fn on_child_completed<F: Fn(&str, bool) + Send + Sync + 'static>(
        &mut self,
        listener: F,
    ) -> &mut Self {
        self.listeners.child_completed.push(Arc::new(listener));
        self
    }

    /// Listen for each timer scheduling.
    pub fn on_timer_scheduled<F: Fn() + Send + Sync + 'static>(
        &mut self,
        listener: F,
    ) -> &mut Self {
        self.listeners.timer_scheduled.push(Arc::new(listener));
        self
    }

    fn workflow_info(&self) -> WorkflowInfo {
        let start_time = chrono::DateTime::from_timestamp(
            self.start_time_nanos.div_euclid(1_000_000_000),
            self.start_time_nanos.rem_euclid(1_000_000_000) as u32,
        )
        .unwrap_or_default();

        WorkflowInfo {
            workflow_execution: WorkflowExecution {
                workflow_id: self.workflow_id.clone(),
                run_id: self.run_id.clone(),
            },
            workflow_type: WorkflowType {
                name: "TestWorkflow".to_string(),
            },
            task_list: "test".to_string(),
            start_time,
            execution_start_to_close_timeout: std::time::Duration::from_secs(3600),
            task_start_to_close_timeout: std::time::Duration::from_secs(10),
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

    /// Run `build`'s workflow (a closure receiving the real [`WorkflowContext`]) to
    /// completion, resolving activities from the registered mocks and auto-firing timers.
    pub fn execute<F, Fut>(&self, build: F) -> TestRunResult
    where
        F: FnOnce(WorkflowContext) -> Fut,
        Fut: Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send + 'static,
    {
        let executed = Arc::new(Mutex::new(Vec::new()));
        let task_lists = Arc::new(Mutex::new(HashMap::new()));
        let call_counts = Arc::new(Mutex::new(HashMap::new()));
        let outbound_headers = Arc::new(Mutex::new(Vec::new()));
        // Child-addressed callbacks, grouped by workflow id with absolute
        // virtual-clock deadlines (drained: like delayed_callbacks, they are
        // one-shot per environment).
        let child_callbacks: ChildCallbackMap = {
            let mut grouped: ChildCallbackMap = HashMap::new();
            for (workflow_id, delay, cb) in self.delayed_child_callbacks.lock().unwrap().drain(..) {
                grouped
                    .entry(workflow_id)
                    .or_default()
                    .push((self.start_time_nanos + delay.as_nanos() as i64, cb));
            }
            grouped
        };
        let resolver = Arc::new(MockResolver {
            activity_mocks: Arc::new(self.activity_mocks.clone()),
            child_mocks: Arc::new(self.child_mocks.clone()),
            registered_activities: Arc::new(self.registered_activities.clone()),
            registered_workflows: Arc::new(self.registered_workflows.clone()),
            executed_activities: executed.clone(),
            scheduled_task_lists: task_lists.clone(),
            call_counts: call_counts.clone(),
            listeners: self.listeners.clone(),
            driver_context: Mutex::new(None),
            propagators: self.context_propagators.clone(),
            outbound_headers: outbound_headers.clone(),
            child_callbacks: Arc::new(Mutex::new(child_callbacks)),
        });

        let driver = WorkflowDriver::new(self.workflow_info(), resolver.clone());
        // The resolver needs the driving context for real child-workflow execution
        // (current virtual time) and for injecting outbound propagation headers; the
        // driver is constructed with the resolver, so the slot is filled immediately
        // afterwards, before the workflow runs.
        *resolver.driver_context.lock().unwrap() = Some(driver.context());
        let ctx = driver.context();

        // Seed the workflow's propagation context by extracting the start header
        // through the configured propagators — exactly what the worker does with the
        // started event's header (Go's SetHeader + ContextPropagators).
        ctx.set_propagation_context(extract_propagation(
            &self.start_header,
            &self.context_propagators,
        ));

        for (name, payload) in &self.signals {
            ctx.add_signal(name, payload.clone());
        }
        if !self.change_versions.is_empty() {
            ctx.set_change_versions(self.change_versions.clone());
        }
        if let Some(result) = &self.last_completion_result {
            ctx.set_last_completion_result(Some(result.clone()));
        }

        // Convert delayed callbacks (relative delays) to absolute mock-clock deadlines.
        let callbacks: Vec<DelayedCallback> = self
            .delayed_callbacks
            .lock()
            .unwrap()
            .drain(..)
            .map(|(delay, cb)| (self.start_time_nanos + delay.as_nanos() as i64, cb))
            .collect();

        let outcome = driver.run_with_callbacks(build(ctx), callbacks);

        let executed_activities = executed.lock().unwrap().clone();
        let scheduled_task_lists = task_lists.lock().unwrap().clone();
        let commands = driver.recorded_commands();
        // Retain a context clone so queries can be issued after completion: it shares the
        // query-handler registry the workflow populated (Go keeps the workflow state
        // around once the run finishes).
        let query_context = driver.context();
        let observed_call_counts = call_counts.lock().unwrap().clone();
        let observed_outbound_headers = outbound_headers.lock().unwrap().clone();
        TestRunResult {
            outcome,
            executed_activities,
            scheduled_task_lists,
            commands,
            expectations: self.collect_expectations(),
            call_counts: observed_call_counts,
            query_context,
            outbound_headers: observed_outbound_headers,
        }
    }

    /// Snapshot every matcher-scoped cardinality expectation (`.once()` / `.times(n)`).
    fn collect_expectations(&self) -> Vec<Expectation> {
        let collect = |kind: MockKind, mocks: &HashMap<String, Vec<MockCall>>| {
            let mut expectations: Vec<Expectation> = mocks
                .iter()
                .flat_map(|(name, calls)| {
                    calls.iter().enumerate().filter_map(move |(index, call)| {
                        call.expected_calls.map(|expected| Expectation {
                            kind,
                            name: name.clone(),
                            matcher: call.matcher.clone(),
                            child_workflow_id: call.child_workflow_id.clone(),
                            index,
                            expected,
                        })
                    })
                })
                .collect();
            // Deterministic assertion order regardless of HashMap iteration.
            expectations.sort_by(|a, b| (&a.name, a.index).cmp(&(&b.name, b.index)));
            expectations
        };

        let mut all = collect(MockKind::Activity, &self.activity_mocks);
        all.extend(collect(MockKind::ChildWorkflow, &self.child_mocks));
        all
    }
}

struct MockResolver {
    activity_mocks: Arc<HashMap<String, Vec<MockCall>>>,
    child_mocks: Arc<HashMap<String, Vec<MockCall>>>,
    registered_activities: Arc<HashMap<String, ActivityClosure>>,
    /// Real workflow implementations keyed by workflow type (child fallthrough).
    registered_workflows: Arc<HashMap<String, WorkflowClosure>>,
    executed_activities: Arc<Mutex<Vec<String>>>,
    /// The task list each activity type was last scheduled on (for session routing).
    scheduled_task_lists: Arc<Mutex<HashMap<String, String>>>,
    /// Per-mock-call invocation counter — drives `Seq` behavior, `.times(n)` call
    /// selection, and matcher-scoped `assert_expectations`. Shared with nested real
    /// child runs, so child-side mock invocations count toward the same
    /// expectations (Go runs everything in one environment).
    call_counts: Arc<Mutex<HashMap<CallKey, usize>>>,
    listeners: Listeners,
    /// The context of the driver this resolver serves, filled right after driver
    /// construction — the source of current virtual time (and parent identity) for
    /// real child-workflow execution, and of the live propagation context injected
    /// into outbound headers.
    driver_context: Mutex<Option<WorkflowContext>>,
    /// Propagators injecting the live propagation context into every outbound
    /// activity / child-workflow header (the worker's outbound seam).
    propagators: Vec<Arc<dyn ContextPropagator>>,
    /// Every outbound header observation, in scheduling order — shared with nested
    /// real child runs so their outbound invocations are observable too.
    outbound_headers: Arc<Mutex<Vec<OutboundHeaderRecord>>>,
    /// Callbacks addressed to real child runs, keyed by workflow id with absolute
    /// virtual-clock deadlines. Shared with nested child resolvers so callbacks can
    /// target grandchildren too; entries are taken when the addressed child starts.
    child_callbacks: Arc<Mutex<ChildCallbackMap>>,
}

/// One outbound header observation: the mock table, the operation's name (activity
/// type or child-workflow id), and the header the invocation would have been sent
/// with (`None` when nothing is propagated — no propagators, or an empty carrier).
type OutboundHeaderRecord = (MockKind, String, Option<PropagationCarrier>);

/// Extract `header` through `propagators` into a fresh [`PropagationContext`] —
/// the same merge the worker performs on a started event's header (no propagators
/// means nothing is extracted).
fn extract_propagation(
    header: &PropagationCarrier,
    propagators: &[Arc<dyn ContextPropagator>],
) -> PropagationContext {
    let mut merged = PropagationContext::new();
    for propagator in propagators {
        let extracted = propagator.extract(header);
        for (key, value) in extracted.iter() {
            merged.set(key.clone(), value.clone());
        }
    }
    merged
}

/// The evaluation of a matched mock call, deferred so `.runs` closures execute at
/// delivery time when the call carries an `.after` delay.
type MockComputation = Box<dyn FnOnce() -> Result<Vec<u8>, String> + Send>;

/// The outcome of dispatching one invocation against the mock tables.
enum Dispatched {
    /// A mock call matched: `compute` evaluates its behavior (running any `.runs`
    /// closure) and is invoked at delivery time — immediately without a delay,
    /// at the virtual `.after` deadline with one.
    Mock {
        compute: MockComputation,
        delay: Option<Duration>,
    },
    /// No mock call matched; `registered` is how many mock calls exist for the name
    /// (for diagnostics). The caller decides the fallthrough (real implementation)
    /// or the misconfiguration error.
    NoMatch { registered: usize },
    /// A matched call has no configured behavior: a harness misconfiguration.
    Misconfigured(String),
}

/// Upper bound on continue-as-new hops simulated for one real child invocation —
/// a guard against a child that continues as new forever (which would otherwise
/// spin the test instead of failing it with a clear message).
const MAX_CHILD_CONTINUE_AS_NEW_RUNS: usize = 1_000;

/// Build a production-equivalent activity failure (so a workflow that matches on
/// `WorkflowError::ActivityFailed` behaves the same in-test as on a real worker).
fn activity_failure(reason: String) -> DefaultWorkflowError {
    WorkflowError::ActivityFailed(ActivityFailureInfo {
        failure_type: ActivityFailureType::ExecutionFailed,
        message: reason,
        details: None,
        retryable: false,
    })
}

/// Build a production-equivalent child-workflow failure.
fn child_failure(reason: String) -> DefaultWorkflowError {
    WorkflowError::child_workflow_failed(reason)
}

/// Render invocation args for diagnostics.
fn describe_args(args: &Option<Vec<u8>>) -> String {
    match args {
        Some(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        None => "<none>".to_string(),
    }
}

impl MockResolver {
    /// Dispatch one invocation: find the matching mock call (registration order,
    /// preferring calls whose `.times(n)` budget is not yet exhausted) and package
    /// its behavior as a deferred computation. Fallthrough decisions (real
    /// implementations, misconfiguration errors) are the caller's.
    ///
    /// `name` is the mock-table key — the activity type, or the child workflow
    /// **type** (Go keys workflow mocks by type). `instance_id` is the child's
    /// workflow id (`None` for activities), checked against any
    /// `.with_workflow_id(...)` restriction on a call.
    fn dispatch(
        &self,
        kind: MockKind,
        name: &str,
        args: &Option<Vec<u8>>,
        instance_id: Option<&str>,
    ) -> Dispatched {
        let mocks = match kind {
            MockKind::Activity => &self.activity_mocks,
            MockKind::ChildWorkflow => &self.child_mocks,
        };

        let calls = mocks.get(name).map(Vec::as_slice).unwrap_or(&[]);
        let matching: Vec<usize> = calls
            .iter()
            .enumerate()
            .filter(|(_, call)| call.matcher.matches(args) && call.matches_instance(instance_id))
            .map(|(index, _)| index)
            .collect();

        let Some(&first) = matching.first() else {
            return Dispatched::NoMatch {
                registered: calls.len(),
            };
        };

        let (chosen, prior) = {
            let mut counts = self.call_counts.lock().unwrap();
            // Prefer the first matching call that can still absorb an invocation;
            // once all matching budgets are exhausted, reuse the first match (the
            // over-call is then surfaced by `assert_expectations`).
            let chosen = matching
                .iter()
                .copied()
                .find(|&index| {
                    let prior = counts
                        .get(&(kind, name.to_string(), index))
                        .copied()
                        .unwrap_or(0);
                    calls[index].expected_calls.is_none_or(|n| prior < n)
                })
                .unwrap_or(first);
            let prior = counts.entry((kind, name.to_string(), chosen)).or_insert(0);
            let before = *prior;
            *prior += 1;
            (chosen, before)
        };

        let call = &calls[chosen];
        if matches!(call.behavior, MockBehavior::Unset) {
            return Dispatched::Misconfigured(format!(
                "mock call for {} '{name}' (args {}) has no configured result; \
                 use .returns(...), .errors(...) or .runs(...)",
                kind.noun(),
                call.matcher.describe(),
            ));
        }

        // Package the behavior evaluation so it runs at delivery time: immediately
        // for undelayed calls, at the virtual `.after` deadline for delayed ones
        // (Go runs the mock fn after the wait).
        let behavior = call.behavior.clone();
        let args = args.clone();
        let compute: MockComputation = Box::new(move || match behavior {
            MockBehavior::Value(v) => v,
            MockBehavior::Func(func) => func(args),
            MockBehavior::Seq(results) => results[prior.min(results.len() - 1)].clone(),
            MockBehavior::Unset => unreachable!("Unset behavior rejected at dispatch"),
        });
        Dispatched::Mock {
            compute,
            delay: call.delay,
        }
    }

    /// The clear failure for an invocation with neither a matching mock nor a real
    /// implementation to fall back to. For child workflows, `name` is the workflow
    /// **type** (the mock-table key) and `instance_id` the invocation's workflow id.
    fn misconfiguration_message(
        &self,
        kind: MockKind,
        name: &str,
        args: &Option<Vec<u8>>,
        instance_id: Option<&str>,
        registered: usize,
    ) -> String {
        let instance = instance_id
            .map(|id| format!(" (workflow id '{id}')"))
            .unwrap_or_default();
        if registered == 0 {
            match kind {
                MockKind::Activity => format!(
                    "no mock registered and no real implementation registered for \
                     activity '{name}'; mock it with on_activity_call(...) or register \
                     it with register_activity(...)"
                ),
                MockKind::ChildWorkflow => format!(
                    "no mock registered for child workflow type '{name}'{instance} and \
                     no real workflow implementation registered for it; mock the type \
                     with on_child_workflow_call(...) or register it with \
                     register_workflow(...)"
                ),
            }
        } else {
            format!(
                "no mock call for {} '{name}'{instance} matches args {} ({registered} \
                 mock call(s) registered), and no real implementation to fall back to",
                kind.noun(),
                describe_args(args),
            )
        }
    }

    /// Fire the completion listeners for `kind` with the operation's success.
    fn notify_completed(&self, kind: MockKind, name: &str, ok: bool) {
        let listeners = match kind {
            MockKind::Activity => &self.listeners.activity_completed,
            MockKind::ChildWorkflow => &self.listeners.child_completed,
        };
        for listener in listeners {
            listener(name, ok);
        }
    }

    /// Turn a dispatched mock/fallthrough outcome into a [`Resolution`], firing the
    /// completion listeners at *delivery* time: immediately for undelayed results,
    /// at the virtual `.after` deadline for delayed ones (aligning listener timing
    /// with Go, where completion callbacks fire when the result is delivered).
    ///
    /// `map_failure` converts a simulated/real failure reason into the
    /// production-equivalent error; misconfigurations use `WorkflowError::message`.
    fn resolve_dispatched(
        &self,
        kind: MockKind,
        name: &str,
        compute: MockComputation,
        delay: Option<Duration>,
        map_failure: fn(String) -> DefaultWorkflowError,
    ) -> Resolution {
        match delay {
            None => {
                let result = compute();
                self.notify_completed(kind, name, result.is_ok());
                Resolution::Done(result.map_err(map_failure))
            }
            // Defer the whole evaluation — behavior, listeners, mapping — to the
            // call's virtual-clock deadline (`.after(...)`).
            Some(delay) => {
                let listeners = match kind {
                    MockKind::Activity => self.listeners.activity_completed.clone(),
                    MockKind::ChildWorkflow => self.listeners.child_completed.clone(),
                };
                let name = name.to_string();
                Resolution::DelayedFn(
                    delay,
                    Box::new(move || {
                        let result = compute();
                        for listener in &listeners {
                            listener(&name, result.is_ok());
                        }
                        result.map_err(map_failure)
                    }),
                )
            }
        }
    }

    /// Resolve an invocation that matched no mock call and has no real
    /// implementation: fail the operation with a clear message (listeners still
    /// observe the completion, as unsuccessful).
    fn resolve_misconfigured(&self, kind: MockKind, name: &str, message: String) -> Resolution {
        self.notify_completed(kind, name, false);
        Resolution::Done(Err(WorkflowError::message(message)))
    }

    /// A resolver for a nested real child-workflow run, sharing the parent's mock
    /// tables, registrations, observation state and listeners (one environment,
    /// as in Go). The child driver's context is filled in by the caller.
    fn child_resolver(&self) -> MockResolver {
        MockResolver {
            activity_mocks: self.activity_mocks.clone(),
            child_mocks: self.child_mocks.clone(),
            registered_activities: self.registered_activities.clone(),
            registered_workflows: self.registered_workflows.clone(),
            executed_activities: self.executed_activities.clone(),
            scheduled_task_lists: self.scheduled_task_lists.clone(),
            call_counts: self.call_counts.clone(),
            listeners: self.listeners.clone(),
            driver_context: Mutex::new(None),
            propagators: self.propagators.clone(),
            outbound_headers: self.outbound_headers.clone(),
            child_callbacks: self.child_callbacks.clone(),
        }
    }

    /// Build the header carrier for an outbound boundary by injecting the live
    /// propagation context through the configured propagators, and record the
    /// observation. Returns `None` when nothing is propagated (no propagators, or
    /// an empty carrier) — the same semantics as the worker's outbound header.
    fn capture_outbound_header(&self, kind: MockKind, name: &str) -> Option<PropagationCarrier> {
        let header = if self.propagators.is_empty() {
            None
        } else {
            let carrier = self
                .driver_context
                .lock()
                .unwrap()
                .as_ref()
                .expect("driver context is set before the workflow runs")
                .inject_propagation(&self.propagators);
            if carrier.is_empty() {
                None
            } else {
                Some(carrier)
            }
        };
        self.outbound_headers
            .lock()
            .unwrap()
            .push((kind, name.to_string(), header.clone()));
        header
    }

    /// Execute a registered *real* workflow implementation as the child (Go's
    /// real-workflow fallthrough): a nested in-memory driver run against the shared
    /// mock tables. The child starts at the parent's current virtual time; any
    /// virtual time it consumes is replayed onto the parent's clock by delivering
    /// the result through a delayed resolution of the elapsed duration.
    ///
    /// Continue-as-new is simulated by re-running the continued type/input on a
    /// fresh nested driver (same workflow id, chained run ids) until the child
    /// completes, fails or blocks — the parent observes only the final outcome, as
    /// against a real server. Callbacks registered via
    /// `register_delayed_callback_for_child` fire on the child's driver at their
    /// absolute virtual deadlines; unfired ones carry over continue-as-new hops.
    fn execute_real_child(
        &self,
        workflow: WorkflowClosure,
        c: &StartChildWorkflowCommand,
        outbound_header: Option<PropagationCarrier>,
    ) -> Resolution {
        let parent_ctx = self
            .driver_context
            .lock()
            .unwrap()
            .clone()
            .expect("driver context is set before the workflow runs");
        let parent_info = parent_ctx.workflow_info().clone();
        let start_nanos = parent_ctx.now().timestamp_nanos_opt().unwrap_or(0);
        let workflow_id = c.workflow_id.clone();

        // Callbacks addressed to this child instance, each in a take-once slot so
        // a callback left unfired when a run continues as new is re-offered to the
        // continued run (each fires at most once).
        let callback_slots: Vec<(i64, Arc<Mutex<Option<ChildCallback>>>)> = self
            .child_callbacks
            .lock()
            .unwrap()
            .remove(&workflow_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(deadline, cb)| (deadline, Arc::new(Mutex::new(Some(cb)))))
            .collect();

        let mut current_workflow = workflow;
        let mut current_type = c.workflow_type.clone();
        let mut current_args = c.args.clone();
        let mut run_start = start_nanos;
        let mut run_index = 1usize;
        let mut continued_from: Option<String> = None;

        // Error details cross the parent/child boundary as failure reasons here,
        // mirroring the wire (a real child's failure reaches the parent as a
        // ChildWorkflowExecutionFailed reason string).
        let result: Result<Vec<u8>, DefaultWorkflowError> = loop {
            let child_info = child_workflow_info(
                &parent_info,
                c,
                &current_type,
                run_start,
                run_index,
                continued_from.clone(),
            );
            let child_run_id = child_info.workflow_execution.run_id.clone();
            let child_resolver = Arc::new(self.child_resolver());
            let child_driver = WorkflowDriver::new(child_info, child_resolver.clone());
            *child_resolver.driver_context.lock().unwrap() = Some(child_driver.context());
            let child_ctx = child_driver.context();

            // The child receives the parent's outbound header the way a real worker
            // would: extracted through the propagators into its propagation context.
            if let Some(header) = &outbound_header {
                child_ctx.set_propagation_context(extract_propagation(header, &self.propagators));
            }

            let callbacks: Vec<DelayedCallback> = callback_slots
                .iter()
                .filter(|(_, slot)| slot.lock().unwrap().is_some())
                .map(|(deadline, slot)| {
                    let slot = slot.clone();
                    let fire: Box<dyn FnOnce(&WorkflowContext) + Send> =
                        Box::new(move |ctx: &WorkflowContext| {
                            if let Some(cb) = slot.lock().unwrap().take() {
                                cb(ctx);
                            }
                        });
                    (*deadline, fire)
                })
                .collect();

            let outcome = child_driver
                .run_with_callbacks(current_workflow(child_ctx, current_args.clone()), callbacks);
            run_start = child_driver.now_nanos();

            match outcome {
                DriverOutcome::Completed(Ok(bytes)) => break Ok(bytes),
                DriverOutcome::Completed(Err(e)) => {
                    break Err(WorkflowError::child_workflow_failed(e.to_string()))
                }
                DriverOutcome::Blocked => {
                    break Err(WorkflowError::message(format!(
                        "real child workflow '{workflow_id}' blocked on an external \
                         event that this run never delivers (e.g. a signal); deliver \
                         it with register_delayed_callback_for_child(\"{workflow_id}\", \
                         ...) or mock the child with on_child_workflow_call(...)"
                    )))
                }
                DriverOutcome::ContinuedAsNew(can) => {
                    if run_index >= MAX_CHILD_CONTINUE_AS_NEW_RUNS {
                        break Err(WorkflowError::message(format!(
                            "real child workflow '{workflow_id}' continued as new \
                             {MAX_CHILD_CONTINUE_AS_NEW_RUNS} times without \
                             completing; the child may continue-as-new forever — \
                             bound the chain or mock the child with \
                             on_child_workflow_call(...)"
                        )));
                    }
                    let Some(next) = self.registered_workflows.get(&can.workflow_type) else {
                        break Err(WorkflowError::message(format!(
                            "real child workflow '{workflow_id}' continued as new as \
                             workflow type '{}', which has no registered \
                             implementation; register it with register_workflow(...) \
                             or mock the child with on_child_workflow_call(...)",
                            can.workflow_type
                        )));
                    };
                    current_workflow = next.clone();
                    current_type = can.workflow_type;
                    current_args = can.input;
                    run_index += 1;
                    continued_from = Some(child_run_id);
                }
            }
        };
        let elapsed_nanos = run_start.saturating_sub(start_nanos);

        // Deliver at the child's elapsed virtual duration so the parent's clock
        // advances by the time the child consumed; listeners fire at delivery.
        if elapsed_nanos > 0 {
            let listeners = self.listeners.child_completed.clone();
            Resolution::DelayedFn(
                Duration::from_nanos(elapsed_nanos as u64),
                Box::new(move || {
                    for listener in &listeners {
                        listener(&workflow_id, result.is_ok());
                    }
                    result
                }),
            )
        } else {
            self.notify_completed(MockKind::ChildWorkflow, &workflow_id, result.is_ok());
            Resolution::Done(result)
        }
    }
}

/// Derive the nested child run's [`WorkflowInfo`] from the parent's, the start
/// command, and the run's start time (the parent's current virtual time for the
/// first run, the previous run's end time for continue-as-new hops).
///
/// `workflow_type` is the run's own type (a continue-as-new may switch types);
/// `run_index`/`continued_from` chain the run ids across continue-as-new hops.
fn child_workflow_info(
    parent: &WorkflowInfo,
    c: &StartChildWorkflowCommand,
    workflow_type: &str,
    start_nanos: i64,
    run_index: usize,
    continued_from: Option<String>,
) -> WorkflowInfo {
    let start_time = chrono::DateTime::from_timestamp(
        start_nanos.div_euclid(1_000_000_000),
        start_nanos.rem_euclid(1_000_000_000) as u32,
    )
    .unwrap_or_default();
    let zero = Duration::from_secs(0);

    let base_run_id = format!(
        "{}-child-{}",
        parent.workflow_execution.run_id, c.workflow_id
    );
    WorkflowInfo {
        workflow_execution: WorkflowExecution {
            workflow_id: c.workflow_id.clone(),
            run_id: if run_index == 1 {
                base_run_id.clone()
            } else {
                format!("{base_run_id}-can-{run_index}")
            },
        },
        workflow_type: WorkflowType {
            name: workflow_type.to_string(),
        },
        task_list: c
            .options
            .task_list
            .clone()
            .unwrap_or_else(|| parent.task_list.clone()),
        start_time,
        execution_start_to_close_timeout: if c.options.execution_start_to_close_timeout > zero {
            c.options.execution_start_to_close_timeout
        } else {
            parent.execution_start_to_close_timeout
        },
        task_start_to_close_timeout: if c.options.task_start_to_close_timeout > zero {
            c.options.task_start_to_close_timeout
        } else {
            parent.task_start_to_close_timeout
        },
        attempt: 1,
        continued_execution_run_id: continued_from,
        parent_workflow_execution: Some(parent.workflow_execution.clone()),
        cron_schedule: None,
        memo: None,
        search_attributes: None,
        domain: c
            .options
            .domain
            .clone()
            .unwrap_or_else(|| parent.domain.clone()),
        original_run_id: None,
        parent_workflow_domain: Some(parent.domain.clone()),
        retry_policy: c.options.retry_policy.clone(),
        first_execution_run_id: if run_index == 1 {
            None
        } else {
            Some(base_run_id.clone())
        },
        binary_checksum: None,
        decision_started_event_id: 0,
        history_bytes_server: 0,
        history_count: 0,
        total_history_bytes: 0,
        last_completion_result: None,
    }
}

impl CommandResolver for MockResolver {
    fn resolve(&self, command: &WorkflowCommand) -> Resolution {
        match command {
            WorkflowCommand::ScheduleActivity(c) => {
                self.executed_activities
                    .lock()
                    .unwrap()
                    .push(c.activity_type.clone());
                self.scheduled_task_lists
                    .lock()
                    .unwrap()
                    .insert(c.activity_type.clone(), c.options.task_list.clone());
                for listener in &self.listeners.activity_scheduled {
                    listener(&c.activity_type);
                }
                // Snapshot the outbound propagation header at schedule time — the
                // header this invocation would have been sent with on a real worker
                // (observable via TestRunResult::activity_outbound_header).
                self.capture_outbound_header(MockKind::Activity, &c.activity_type);

                match self.dispatch(MockKind::Activity, &c.activity_type, &c.args, None) {
                    Dispatched::Mock { compute, delay } => self.resolve_dispatched(
                        MockKind::Activity,
                        &c.activity_type,
                        compute,
                        delay,
                        activity_failure,
                    ),
                    Dispatched::NoMatch { registered } => {
                        // Fall through to the registered real implementation.
                        if let Some(real) = self.registered_activities.get(&c.activity_type) {
                            let result = real(c.args.clone());
                            self.notify_completed(
                                MockKind::Activity,
                                &c.activity_type,
                                result.is_ok(),
                            );
                            Resolution::Done(result.map_err(activity_failure))
                        } else {
                            let message = self.misconfiguration_message(
                                MockKind::Activity,
                                &c.activity_type,
                                &c.args,
                                None,
                                registered,
                            );
                            self.resolve_misconfigured(
                                MockKind::Activity,
                                &c.activity_type,
                                message,
                            )
                        }
                    }
                    Dispatched::Misconfigured(message) => {
                        self.resolve_misconfigured(MockKind::Activity, &c.activity_type, message)
                    }
                }
            }
            WorkflowCommand::StartChildWorkflow(c) => {
                for listener in &self.listeners.child_scheduled {
                    listener(&c.workflow_id);
                }
                // Snapshot the outbound propagation header at schedule time (the
                // worker injects it when emitting the schedule decision).
                let outbound_header =
                    self.capture_outbound_header(MockKind::ChildWorkflow, &c.workflow_id);

                // Mocks are keyed by workflow *type* (Go's OnWorkflow keying); the
                // invocation's workflow id is checked against any per-call
                // .with_workflow_id(...) restriction. Listeners and observations
                // stay keyed by the instance's workflow id.
                match self.dispatch(
                    MockKind::ChildWorkflow,
                    &c.workflow_type,
                    &c.args,
                    Some(&c.workflow_id),
                ) {
                    Dispatched::Mock { compute, delay } => self.resolve_dispatched(
                        MockKind::ChildWorkflow,
                        &c.workflow_id,
                        compute,
                        delay,
                        child_failure,
                    ),
                    Dispatched::NoMatch { registered } => {
                        // Fall through to the registered real workflow implementation
                        // (also keyed by workflow *type*).
                        if let Some(workflow) = self.registered_workflows.get(&c.workflow_type) {
                            self.execute_real_child(workflow.clone(), c, outbound_header)
                        } else {
                            let message = self.misconfiguration_message(
                                MockKind::ChildWorkflow,
                                &c.workflow_type,
                                &c.args,
                                Some(&c.workflow_id),
                                registered,
                            );
                            self.resolve_misconfigured(
                                MockKind::ChildWorkflow,
                                &c.workflow_id,
                                message,
                            )
                        }
                    }
                    Dispatched::Misconfigured(message) => {
                        self.resolve_misconfigured(MockKind::ChildWorkflow, &c.workflow_id, message)
                    }
                }
            }
            WorkflowCommand::StartTimer(_) => {
                for listener in &self.listeners.timer_scheduled {
                    listener();
                }
                // Timers are resolved by the driver's mock clock, not here.
                Resolution::Blocked
            }
            WorkflowCommand::SignalExternalWorkflow(_)
            | WorkflowCommand::RequestCancelExternalWorkflow(_)
            | WorkflowCommand::ContinueAsNewWorkflow(_) => Resolution::Done(Ok(Vec::new())),
            _ => Resolution::Blocked,
        }
    }
}

/// The outcome of a [`WorkflowTestEnv::execute`] run.
pub struct TestRunResult {
    outcome: DriverOutcome,
    executed_activities: Vec<String>,
    scheduled_task_lists: HashMap<String, String>,
    commands: Vec<CommandRecord>,
    /// Matcher-scoped cardinality expectations captured at `execute` time.
    expectations: Vec<Expectation>,
    /// Actual per-mock-call invocation counts observed during the run.
    call_counts: HashMap<CallKey, usize>,
    /// A context clone sharing the query-handler registry the workflow populated, so
    /// queries remain answerable after the run completes.
    query_context: WorkflowContext,
    /// Every outbound header observation (activity and child scheduling), in order.
    outbound_headers: Vec<OutboundHeaderRecord>,
}

impl TestRunResult {
    /// The workflow's result, or `None` if it continued-as-new or blocked on an
    /// undelivered external event.
    pub fn output_result(&self) -> Option<Result<&Vec<u8>, &DefaultWorkflowError>> {
        match &self.outcome {
            DriverOutcome::Completed(Ok(bytes)) => Some(Ok(bytes)),
            DriverOutcome::Completed(Err(e)) => Some(Err(e)),
            DriverOutcome::ContinuedAsNew(_) | DriverOutcome::Blocked => None,
        }
    }

    /// The successful output bytes; panics if the workflow failed, continued-as-new, or blocked.
    pub fn unwrap_output(self) -> Vec<u8> {
        match self.outcome {
            DriverOutcome::Completed(Ok(bytes)) => bytes,
            DriverOutcome::Completed(Err(e)) => panic!("workflow failed: {e}"),
            DriverOutcome::ContinuedAsNew(_) => panic!("workflow continued as new"),
            DriverOutcome::Blocked => panic!("workflow blocked on an external event"),
        }
    }

    /// Whether the workflow completed successfully.
    pub fn is_ok(&self) -> bool {
        matches!(self.outcome, DriverOutcome::Completed(Ok(_)))
    }

    /// Whether the workflow blocked waiting on an external event (e.g. a missing signal).
    pub fn is_blocked(&self) -> bool {
        self.outcome.is_blocked()
    }

    /// The continue-as-new details if the workflow terminated by continuing as new.
    pub fn continued_as_new(&self) -> Option<&crabdance_workflow::ContinuedAsNew> {
        self.outcome.continued_as_new()
    }

    /// The activity types the workflow scheduled, in order.
    pub fn executed_activities(&self) -> &[String] {
        &self.executed_activities
    }

    /// Whether the workflow scheduled an activity of the given type.
    pub fn was_activity_executed(&self, activity_type: &str) -> bool {
        self.executed_activities.iter().any(|a| a == activity_type)
    }

    /// The task list an activity type was scheduled on (e.g. to verify a session
    /// pinned its activities to the resource-specific task list). Empty string means
    /// the workflow's default task list.
    pub fn activity_task_list(&self, activity_type: &str) -> Option<String> {
        self.scheduled_task_lists.get(activity_type).cloned()
    }

    /// The propagation header the *last* invocation of `activity_type` would have
    /// been sent with — the live propagation context injected through the
    /// environment's configured propagators at schedule time, exactly as the worker
    /// attaches it to the schedule decision. `None` when the activity was never
    /// invoked or nothing was propagated (no propagators, or an empty carrier).
    pub fn activity_outbound_header(&self, activity_type: &str) -> Option<PropagationCarrier> {
        self.last_outbound_header(MockKind::Activity, activity_type)
    }

    /// The propagation header the *last* invocation of child workflow `workflow_id`
    /// would have been sent with (see
    /// [`activity_outbound_header`](Self::activity_outbound_header)).
    pub fn child_outbound_header(&self, workflow_id: &str) -> Option<PropagationCarrier> {
        self.last_outbound_header(MockKind::ChildWorkflow, workflow_id)
    }

    /// The outbound propagation headers of every invocation of `activity_type`, in
    /// scheduling order (`None` entries mean that invocation propagated nothing).
    pub fn activity_outbound_headers(
        &self,
        activity_type: &str,
    ) -> Vec<Option<PropagationCarrier>> {
        self.outbound_headers
            .iter()
            .filter(|(kind, name, _)| *kind == MockKind::Activity && name == activity_type)
            .map(|(_, _, header)| header.clone())
            .collect()
    }

    fn last_outbound_header(&self, kind: MockKind, name: &str) -> Option<PropagationCarrier> {
        self.outbound_headers
            .iter()
            .rev()
            .find(|(k, n, _)| *k == kind && n == name)
            .and_then(|(_, _, header)| header.clone())
    }

    /// How many times the workflow scheduled an activity of the given type.
    pub fn activity_call_count(&self, activity_type: &str) -> usize {
        self.executed_activities
            .iter()
            .filter(|a| a.as_str() == activity_type)
            .count()
    }

    /// The full sequence of commands the workflow emitted.
    pub fn commands(&self) -> &[CommandRecord] {
        &self.commands
    }

    /// Invoke a registered query handler against the workflow's final state, returning
    /// the handler's raw encoded result (Go's `TestWorkflowEnvironment.QueryWorkflow`).
    ///
    /// The handler registry is retained after the run, so this is callable once the
    /// workflow has completed and reflects the final state. `args` are the raw encoded
    /// query arguments (or `None` for a no-argument query). An unknown query type
    /// returns [`QueryError::UnknownQueryType`]; a handler that errors returns
    /// [`QueryError::HandlerFailed`]. To query *mid-execution* at a chosen virtual time,
    /// call [`WorkflowContext::query`] from within a
    /// [`register_delayed_callback`](WorkflowTestEnv::register_delayed_callback).
    pub fn query_workflow_raw(
        &self,
        query_type: &str,
        args: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, QueryError> {
        self.query_context
            .query(query_type, args.unwrap_or_default())
    }

    /// Like [`query_workflow_raw`](Self::query_workflow_raw), but JSON-deserializes the
    /// handler's result into `T` for typed assertions.
    ///
    /// # Panics
    /// Panics if the handler's result is not valid JSON for `T` (a test-authoring bug).
    pub fn query_workflow<T: DeserializeOwned>(
        &self,
        query_type: &str,
        args: Option<Vec<u8>>,
    ) -> Result<T, QueryError> {
        let bytes = self.query_workflow_raw(query_type, args)?;
        Ok(serde_json::from_slice(&bytes).expect("query result should deserialize into T"))
    }

    /// Verify every cardinality expectation (`.once()` / `.times(n)`); panics on a
    /// mismatch (Go's `AssertExpectations`).
    ///
    /// Expectations are matcher-scoped: each configured mock call is checked against
    /// the number of invocations *it* absorbed, so two `.with_args(...)` mocks of the
    /// same activity each carry their own expectation.
    pub fn assert_expectations(&self) {
        for expectation in &self.expectations {
            let actual = self
                .call_counts
                .get(&(
                    expectation.kind,
                    expectation.name.clone(),
                    expectation.index,
                ))
                .copied()
                .unwrap_or(0);
            let noun = expectation.kind.noun();
            let name = &expectation.name;
            let expected = expectation.expected;
            let instance = expectation
                .child_workflow_id
                .as_deref()
                .map(|id| format!(" (workflow id '{id}')"))
                .unwrap_or_default();
            match &expectation.matcher {
                ArgMatcher::Any => assert_eq!(
                    actual, expected,
                    "{noun} '{name}'{instance} expected {expected} call(s), got {actual}"
                ),
                matcher => {
                    let args = matcher.describe();
                    assert_eq!(
                        actual, expected,
                        "{noun} '{name}'{instance} with args {args} expected {expected} \
                         call(s), got {actual}"
                    )
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crabdance_workflow::context::DEFAULT_VERSION;

    use super::*;

    #[test]
    fn runs_real_workflow_with_mocked_activity_by_fn() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_fn("double", |args| {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            Ok(serde_json::to_vec(&(n * 2)).unwrap())
        });

        let run = env.execute(|ctx| async move {
            let out = ctx
                .execute_activity(
                    "double",
                    Some(serde_json::to_vec(&21).unwrap()),
                    Default::default(),
                )
                .await?;
            Ok(out)
        });

        assert!(run.was_activity_executed("double"));
        let n: i32 = serde_json::from_slice(&run.unwrap_output()).unwrap();
        assert_eq!(n, 42);
    }

    #[test]
    fn mocks_activity_by_value() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("greet", b"hi".to_vec());

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("greet", None, Default::default())
                .await
        });
        assert_eq!(run.unwrap_output(), b"hi".to_vec());
    }

    #[test]
    fn auto_fires_timers() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);

        let run = env.execute(|ctx| async move {
            ctx.sleep(Duration::from_secs(30)).await;
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(secs, 30);
    }

    #[test]
    fn delivers_seeded_signal() {
        let mut env = WorkflowTestEnv::new();
        env.signal("go", b"payload".to_vec());

        let run = env.execute(|ctx| async move {
            let mut channel = ctx.get_signal_channel("go");
            let payload = channel.recv().await.unwrap_or_default();
            Ok(payload)
        });

        assert_eq!(run.unwrap_output(), b"payload".to_vec());
    }

    #[test]
    fn blocks_on_undelivered_signal() {
        let env = WorkflowTestEnv::new();
        let run = env.execute(|ctx| async move {
            let mut channel = ctx.get_signal_channel("never");
            let _ = channel.recv().await;
            Ok(Vec::new())
        });
        assert!(run.is_blocked());
    }

    #[test]
    fn exercises_version_gate_and_side_effects() {
        let mut env = WorkflowTestEnv::new();
        env.set_version("step", 1);
        env.on_activity("new_path", b"v1".to_vec());
        env.on_activity("old_path", b"v0".to_vec());

        let run = env.execute(|ctx| async move {
            // side effect runs for real in execution mode
            let n = ctx.side_effect(|| 7u32).await;
            assert_eq!(n, 7);
            let version = ctx.get_version("step", DEFAULT_VERSION, 1);
            if version >= 1 {
                ctx.execute_activity("new_path", None, Default::default())
                    .await
            } else {
                ctx.execute_activity("old_path", None, Default::default())
                    .await
            }
        });

        assert_eq!(run.unwrap_output(), b"v1".to_vec());
    }

    #[test]
    fn reports_continue_as_new() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("work", b"ok".to_vec());

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("work", None, Default::default())
                .await?;
            ctx.continue_as_new("again", None, Default::default()).await
        });

        let continued = run.continued_as_new().expect("should continue as new");
        assert_eq!(continued.workflow_type, "again");
        assert!(run.was_activity_executed("work"));
        assert!(!run.is_blocked());
    }

    #[test]
    fn failed_activity_propagates() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_error("charge", "card declined");

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("charge", None, Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.to_string().contains("card declined")),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn cardinality_once_is_satisfied() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("ping", b"pong".to_vec()).once();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("ping", None, Default::default()).await
        });
        run.assert_expectations();
        assert_eq!(run.activity_call_count("ping"), 1);
    }

    #[test]
    #[should_panic(expected = "expected 2 call(s), got 1")]
    fn cardinality_mismatch_panics() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("ping", b"pong".to_vec()).times(2);

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("ping", None, Default::default()).await
        });
        run.assert_expectations();
    }

    #[test]
    fn lifecycle_listeners_fire() {
        let scheduled = Arc::new(Mutex::new(Vec::new()));
        let completed = Arc::new(Mutex::new(Vec::new()));
        let s = scheduled.clone();
        let c = completed.clone();

        let mut env = WorkflowTestEnv::new();
        env.on_activity("a", b"ok".to_vec());
        env.on_activity_scheduled(move |name| s.lock().unwrap().push(name.to_string()));
        env.on_activity_completed(move |name, ok| c.lock().unwrap().push((name.to_string(), ok)));

        let _ =
            env.execute(
                |ctx| async move { ctx.execute_activity("a", None, Default::default()).await },
            );

        assert_eq!(*scheduled.lock().unwrap(), vec!["a".to_string()]);
        assert_eq!(*completed.lock().unwrap(), vec![("a".to_string(), true)]);
    }

    #[test]
    fn delayed_callback_delivers_signal_at_workflow_time() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        // At t=10s, deliver the signal the workflow is waiting on.
        env.register_delayed_callback(Duration::from_secs(10), |ctx| {
            ctx.add_signal("go", b"late".to_vec());
        });

        let run = env.execute(|ctx| async move {
            let mut channel = ctx.get_signal_channel("go");
            // Race a long timer against the signal; the delayed callback fires first.
            let payload = channel.recv().await.unwrap_or_default();
            Ok(payload)
        });

        assert_eq!(run.unwrap_output(), b"late".to_vec());
    }

    #[test]
    fn activity_attempts_returns_successive_results() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_attempts(
            "flaky",
            vec![Err("boom".to_string()), Ok(b"recovered".to_vec())],
        );

        let run = env.execute(|ctx| async move {
            // First attempt fails; the workflow retries and the second succeeds.
            if ctx
                .execute_activity("flaky", None, Default::default())
                .await
                .is_err()
            {
                ctx.execute_activity("flaky", None, Default::default())
                    .await
            } else {
                Ok(Vec::new())
            }
        });

        assert_eq!(run.activity_call_count("flaky"), 2);
        assert_eq!(run.unwrap_output(), b"recovered".to_vec());
    }

    #[test]
    fn session_pins_activities_to_resource_tasklist() {
        let response = serde_json::to_vec(&crabdance_workflow::session::SessionCreationResponse {
            tasklist: "res-7@host-a".to_string(),
            host_name: "host-a".to_string(),
            resource_id: "res-7".to_string(),
        })
        .unwrap();

        let mut env = WorkflowTestEnv::new();
        env.on_activity(crabdance_workflow::SESSION_CREATION_ACTIVITY, response);
        env.on_activity("doWork", b"done".to_vec());
        env.on_activity(crabdance_workflow::SESSION_COMPLETION_ACTIVITY, vec![]);

        let run = env.execute(|ctx| async move {
            let session = ctx.create_session("default-tl", Default::default()).await?;
            assert_eq!(session.tasklist, "res-7@host-a");
            assert!(ctx.get_session_info().is_some());

            let out = ctx
                .execute_activity_in_session(&session, "doWork", None, Default::default())
                .await?;
            ctx.complete_session(&session).await;
            assert!(ctx.get_session_info().is_none());
            Ok(out)
        });

        // The session's activity was pinned to the resource-specific task list.
        assert_eq!(
            run.activity_task_list("doWork").as_deref(),
            Some("res-7@host-a")
        );
        // The creation activity used the derived creation task list.
        assert_eq!(
            run.activity_task_list(crabdance_workflow::SESSION_CREATION_ACTIVITY)
                .as_deref(),
            Some("default-tl__internal_session_creation")
        );
        assert_eq!(run.unwrap_output(), b"done".to_vec());
    }

    #[test]
    fn seeds_last_completion_result() {
        let mut env = WorkflowTestEnv::new();
        env.set_last_completion_result(b"prev-run".to_vec());

        let run = env
            .execute(|ctx| async move { Ok(ctx.get_last_completion_result().unwrap_or_default()) });

        assert_eq!(run.unwrap_output(), b"prev-run".to_vec());
    }

    // Ported from the removed `TestWorkflowContext` mimic tests (issue #40): a workflow
    // that only transforms its input and returns output, with no activities/signals.
    #[test]
    fn runs_pure_workflow_returning_output() {
        let env = WorkflowTestEnv::new();

        let run = env.execute(|_ctx| async move {
            let input = "World";
            Ok(format!("Hello, {input}!").into_bytes())
        });

        assert_eq!(run.unwrap_output(), b"Hello, World!".to_vec());
    }

    #[test]
    fn query_after_completion_returns_typed_result() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("work", b"done".to_vec());

        let run = env.execute(|ctx| async move {
            let counter = Arc::new(Mutex::new(0i32));
            let handler_counter = counter.clone();
            ctx.set_query_handler("count", move |_args| {
                Ok(serde_json::to_vec(&*handler_counter.lock().unwrap()).unwrap())
            });

            *counter.lock().unwrap() += 1;
            ctx.execute_activity("work", None, Default::default())
                .await?;
            *counter.lock().unwrap() += 1;
            Ok(Vec::new())
        });

        assert!(run.is_ok());
        // The query reflects the final state (counter incremented twice).
        let count: i32 = run.query_workflow("count", None).unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn query_from_delayed_callback_reflects_midexecution_state() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);

        // Capture the query result observed mid-execution at t=15s.
        let observed = Arc::new(Mutex::new(None::<i32>));
        let observed_cb = observed.clone();
        env.register_delayed_callback(Duration::from_secs(15), move |ctx| {
            let bytes = ctx.query("elapsed_ticks", Vec::new()).unwrap();
            *observed_cb.lock().unwrap() = Some(serde_json::from_slice(&bytes).unwrap());
        });

        let run = env.execute(|ctx| async move {
            let ticks = Arc::new(Mutex::new(0i32));
            let handler_ticks = ticks.clone();
            ctx.set_query_handler("elapsed_ticks", move |_args| {
                Ok(serde_json::to_vec(&*handler_ticks.lock().unwrap()).unwrap())
            });

            // Advance one tick per 10s sleep. The callback fires at t=15s, after the
            // first sleep (t=10s) resolves but before the second (t=20s), so it observes
            // exactly one tick.
            for _ in 0..3 {
                ctx.sleep(Duration::from_secs(10)).await;
                *ticks.lock().unwrap() += 1;
            }
            Ok(Vec::new())
        });

        assert!(run.is_ok());
        // At t=15s the workflow has completed exactly one 10s sleep, so one tick.
        assert_eq!(*observed.lock().unwrap(), Some(1));
        // And the final state has all three ticks.
        let final_ticks: i32 = run.query_workflow("elapsed_ticks", None).unwrap();
        assert_eq!(final_ticks, 3);
    }

    #[test]
    fn query_unknown_type_returns_clear_error() {
        let env = WorkflowTestEnv::new();
        let run = env.execute(|ctx| async move {
            ctx.set_query_handler("known", |_| Ok(b"ok".to_vec()));
            Ok(Vec::new())
        });

        let err = run.query_workflow_raw("mystery", None).unwrap_err();
        match &err {
            QueryError::UnknownQueryType {
                query_type,
                known_types,
            } => {
                assert_eq!(query_type, "mystery");
                assert!(known_types.contains("known"));
            }
            other => panic!("expected UnknownQueryType, got {other:?}"),
        }
        // The message lists the known types, mirroring Go.
        assert!(err.to_string().contains("known"));
    }

    #[test]
    fn query_handler_error_propagates_as_failure() {
        let env = WorkflowTestEnv::new();
        let run = env.execute(|ctx| async move {
            ctx.set_query_handler("boom", |_| Err("handler exploded".to_string()));
            Ok(Vec::new())
        });

        let err = run.query_workflow_raw("boom", None).unwrap_err();
        match &err {
            QueryError::HandlerFailed { query_type, reason } => {
                assert_eq!(query_type, "boom");
                assert_eq!(reason, "handler exploded");
            }
            other => panic!("expected HandlerFailed, got {other:?}"),
        }
    }

    // Ported from the mimic's `test_workflow_not_registered`: a harness
    // misconfiguration (an activity with no registered mock) surfaces as a workflow
    // failure rather than a panic or silent success.
    #[test]
    fn unmocked_activity_surfaces_as_error() {
        let env = WorkflowTestEnv::new();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("nonexistent", None, Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.to_string().contains("no mock registered")),
            other => panic!("expected a failure for the unmocked activity, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------------
    // Issue #68: mock ergonomics parity (matchers, returns/runs/after, real-activity
    // fallback).
    // -------------------------------------------------------------------------------

    fn json_args<T: serde::Serialize>(value: &T) -> Option<Vec<u8>> {
        Some(serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn argument_specific_mocks_yield_different_results() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("lookup")
            .with_args(serde_json::json!("alice"))
            .returns(b"admin".to_vec());
        env.on_activity_call("lookup")
            .with_args(serde_json::json!("bob"))
            .returns(b"viewer".to_vec());

        let run = env.execute(|ctx| async move {
            let alice = ctx
                .execute_activity("lookup", json_args(&"alice"), Default::default())
                .await?;
            let bob = ctx
                .execute_activity("lookup", json_args(&"bob"), Default::default())
                .await?;
            Ok([alice, b",".to_vec(), bob].concat())
        });

        assert_eq!(run.unwrap_output(), b"admin,viewer".to_vec());
    }

    #[test]
    fn specific_matcher_registered_before_any_fallback_wins() {
        let mut env = WorkflowTestEnv::new();
        // Registration order matters: the specific matcher must come first, the
        // catch-all Any mock last.
        env.on_activity_call("lookup")
            .with_args(serde_json::json!("alice"))
            .returns(b"admin".to_vec());
        env.on_activity_call("lookup").returns(b"default".to_vec());

        let run = env.execute(|ctx| async move {
            let alice = ctx
                .execute_activity("lookup", json_args(&"alice"), Default::default())
                .await?;
            let other = ctx
                .execute_activity("lookup", json_args(&"zed"), Default::default())
                .await?;
            Ok([alice, b",".to_vec(), other].concat())
        });

        assert_eq!(run.unwrap_output(), b"admin,default".to_vec());
    }

    #[test]
    fn with_args_bytes_matches_exact_raw_input() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("op")
            .with_args_bytes(Some(b"raw-input".to_vec()))
            .returns(b"matched".to_vec());
        env.on_activity_call("op").returns(b"fallback".to_vec());

        let run = env.execute(|ctx| async move {
            let matched = ctx
                .execute_activity("op", Some(b"raw-input".to_vec()), Default::default())
                .await?;
            let fallback = ctx
                .execute_activity("op", Some(b"other".to_vec()), Default::default())
                .await?;
            Ok([matched, b",".to_vec(), fallback].concat())
        });

        assert_eq!(run.unwrap_output(), b"matched,fallback".to_vec());
    }

    #[test]
    fn errors_with_matcher_propagates_as_activity_failure() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("charge")
            .with_args(serde_json::json!("visa"))
            .errors("card declined");
        env.on_activity_call("charge").returns(b"ok".to_vec());

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("charge", json_args(&"visa"), Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.to_string().contains("card declined")),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn runs_fn_inspects_args_and_computes_result() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("double").runs(|args| {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            Ok(serde_json::to_vec(&(n * 2)).unwrap())
        });

        let run = env.execute(|ctx| async move {
            let a = ctx
                .execute_activity("double", json_args(&21), Default::default())
                .await?;
            let b = ctx
                .execute_activity("double", json_args(&100), Default::default())
                .await?;
            Ok([a, b].concat())
        });

        let out = String::from_utf8(run.unwrap_output()).unwrap();
        assert_eq!(out, "42200"); // 42 then 200, concatenated JSON numbers
    }

    #[test]
    fn after_delay_advances_virtual_clock() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_activity_call("slow")
            .returns(Vec::new())
            .after(Duration::from_secs(30));

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("slow", None, Default::default())
                .await?;
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 30,
            "the .after(30s) completion must advance the virtual clock by 30s"
        );
    }

    #[test]
    fn after_delays_complete_in_delay_order_not_call_order() {
        let mut env = WorkflowTestEnv::new();
        // Scheduled first, completes last.
        env.on_activity_call("slow")
            .returns(b"s".to_vec())
            .after(Duration::from_secs(100));
        // Scheduled second, completes first.
        env.on_activity_call("fast")
            .returns(b"f".to_vec())
            .after(Duration::from_secs(10));

        let run = env.execute(|ctx| async move {
            let slow = ctx.execute_activity("slow", None, Default::default());
            let fast = ctx.execute_activity("fast", None, Default::default());
            futures::pin_mut!(slow, fast);
            // select polls `slow` first, so a win by `fast` proves delay ordering.
            let winner = match futures::future::select(slow, fast).await {
                futures::future::Either::Left(_) => "slow",
                futures::future::Either::Right(_) => "fast",
            };
            Ok(winner.as_bytes().to_vec())
        });

        assert_eq!(
            run.unwrap_output(),
            b"fast".to_vec(),
            "completion must follow the .after delays, not the scheduling order"
        );
    }

    #[test]
    fn after_delay_interleaves_with_workflow_timers_on_virtual_clock() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_activity_call("op")
            .returns(Vec::new())
            .after(Duration::from_secs(5));

        let run = env.execute(|ctx| async move {
            let activity = ctx.execute_activity("op", None, Default::default());
            let timer = ctx.sleep(Duration::from_secs(2));
            futures::pin_mut!(activity, timer);
            // The 2s timer beats the 5s-delayed activity even though the activity was
            // scheduled first...
            let activity = match futures::future::select(activity, timer).await {
                futures::future::Either::Left(_) => panic!("activity must not beat the 2s timer"),
                futures::future::Either::Right((_, activity)) => activity,
            };
            assert_eq!(ctx.now().timestamp(), 2);
            // ...and the activity still completes at its own virtual deadline (t=5s).
            activity.await?;
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(secs, 5);
    }

    #[test]
    fn unmocked_registered_activity_executes_real_implementation() {
        let mut env = WorkflowTestEnv::new();
        env.register_activity("double", |args| {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            Ok(serde_json::to_vec(&(n * 2)).unwrap())
        });

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("double", json_args(&21), Default::default())
                .await
        });

        let n: i32 = serde_json::from_slice(&run.unwrap_output()).unwrap();
        assert_eq!(n, 42, "the real registered implementation must run");
    }

    #[test]
    fn mock_arg_mismatch_falls_through_to_real_implementation() {
        let mut env = WorkflowTestEnv::new();
        // Mock only pins the n=1 case; everything else runs the real activity.
        env.on_activity_call("double")
            .with_args(serde_json::json!(1))
            .returns(serde_json::to_vec(&100).unwrap());
        env.register_activity("double", |args| {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            Ok(serde_json::to_vec(&(n * 2)).unwrap())
        });

        let run = env.execute(|ctx| async move {
            let mocked = ctx
                .execute_activity("double", json_args(&1), Default::default())
                .await?;
            let real = ctx
                .execute_activity("double", json_args(&21), Default::default())
                .await?;
            Ok([mocked, real].concat())
        });

        let out = String::from_utf8(run.unwrap_output()).unwrap();
        assert_eq!(out, "10042", "mocked 100 for n=1, real 42 for n=21");
    }

    #[test]
    fn real_implementation_failure_propagates_as_activity_failure() {
        let mut env = WorkflowTestEnv::new();
        env.register_activity("flaky", |_| Err("disk on fire".to_string()));

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("flaky", None, Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.to_string().contains("disk on fire")),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn unmocked_unregistered_activity_fails_with_clear_message() {
        let env = WorkflowTestEnv::new();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("ghost", None, Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(message.contains("no mock registered"), "got: {message}");
                assert!(
                    message.contains("no real implementation registered"),
                    "got: {message}"
                );
                assert!(message.contains("'ghost'"), "got: {message}");
            }
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn unconfigured_mock_call_fails_with_clear_message() {
        let mut env = WorkflowTestEnv::new();
        // Registered but never given .returns/.errors/.runs.
        env.on_activity_call("op");

        let run =
            env.execute(
                |ctx| async move { ctx.execute_activity("op", None, Default::default()).await },
            );

        match run.output_result() {
            Some(Err(e)) => assert!(
                e.to_string().contains("has no configured result"),
                "got: {e}"
            ),
            other => panic!("expected a failure, got {other:?}"),
        }
    }

    #[test]
    fn matcher_scoped_expectations_are_satisfied_per_call() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("op")
            .with_args(serde_json::json!(1))
            .returns(b"a".to_vec())
            .once();
        env.on_activity_call("op")
            .with_args(serde_json::json!(2))
            .returns(b"b".to_vec())
            .times(2);
        env.on_activity_call("op")
            .with_args(serde_json::json!(9))
            .returns(b"c".to_vec())
            .never();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("op", json_args(&1), Default::default())
                .await?;
            ctx.execute_activity("op", json_args(&2), Default::default())
                .await?;
            ctx.execute_activity("op", json_args(&2), Default::default())
                .await?;
            Ok(Vec::new())
        });

        run.assert_expectations();
        // Name-level count still reflects all three invocations.
        assert_eq!(run.activity_call_count("op"), 3);
    }

    #[test]
    #[should_panic(expected = "activity 'op' with args 5 expected 1 call(s), got 0")]
    fn unmet_matcher_scoped_expectation_panics() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("op")
            .with_args(serde_json::json!(1))
            .returns(b"a".to_vec());
        // This matcher-scoped expectation is never satisfied.
        env.on_activity_call("op")
            .with_args(serde_json::json!(5))
            .returns(b"b".to_vec())
            .once();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("op", json_args(&1), Default::default())
                .await
        });
        run.assert_expectations();
    }

    #[test]
    #[should_panic(expected = "expected 1 call(s), got 2")]
    fn overrun_matcher_scoped_expectation_panics() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("op").returns(b"a".to_vec()).once();

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("op", None, Default::default()).await?;
            ctx.execute_activity("op", None, Default::default()).await
        });
        run.assert_expectations();
    }

    #[test]
    fn exhausted_call_budget_moves_to_next_matching_call() {
        let mut env = WorkflowTestEnv::new();
        // testify-style consecutive returns: first invocation gets "first" (budget 1),
        // the second falls through to the next matching call.
        env.on_activity_call("step")
            .returns(b"first".to_vec())
            .once();
        env.on_activity_call("step")
            .returns(b"second".to_vec())
            .once();

        let run = env.execute(|ctx| async move {
            let a = ctx
                .execute_activity("step", None, Default::default())
                .await?;
            let b = ctx
                .execute_activity("step", None, Default::default())
                .await?;
            Ok([a, b",".to_vec(), b].concat())
        });

        run.assert_expectations();
        assert_eq!(run.unwrap_output(), b"first,second".to_vec());
    }

    #[test]
    fn child_workflow_argument_matching_and_cardinality() {
        let mut env = WorkflowTestEnv::new();
        // Mocks are keyed by workflow *type* (Go's OnWorkflow), not workflow id.
        env.on_child_workflow_call("Child")
            .with_args(serde_json::json!("a"))
            .returns(b"ra".to_vec())
            .once();
        env.on_child_workflow_call("Child")
            .with_args(serde_json::json!("b"))
            .returns(b"rb".to_vec())
            .once();

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            let first = ctx
                .execute_child_workflow("Child", json_args(&"a"), options.clone())
                .await?;
            let second = ctx
                .execute_child_workflow("Child", json_args(&"b"), options)
                .await?;
            Ok([first, b",".to_vec(), second].concat())
        });

        run.assert_expectations();
        assert_eq!(run.unwrap_output(), b"ra,rb".to_vec());
    }

    #[test]
    #[should_panic(expected = "child workflow 'Child' with args \"b\" expected 1 call(s), got 0")]
    fn unmet_child_workflow_expectation_panics() {
        let mut env = WorkflowTestEnv::new();
        env.on_child_workflow_call("Child")
            .with_args(serde_json::json!("a"))
            .returns(b"ra".to_vec());
        env.on_child_workflow_call("Child")
            .with_args(serde_json::json!("b"))
            .returns(b"rb".to_vec())
            .once();

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", json_args(&"a"), options)
                .await
        });
        run.assert_expectations();
    }

    #[test]
    fn child_workflow_after_delay_advances_virtual_clock() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_child_workflow_call("Child")
            .returns(Vec::new())
            .after(Duration::from_secs(20));

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await?;
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(secs, 20);
    }

    // -------------------------------------------------------------------------------
    // Issue #149: mock parity remainders — `.runs` and completion listeners at
    // delayed *delivery* time, and real child-workflow fallthrough.
    // -------------------------------------------------------------------------------

    #[test]
    fn runs_closure_under_after_executes_at_delivery_time() {
        // Go runs the mock fn *after* the wait: a 5s timer must observe virtual time
        // before the 10s-delayed `.runs` closure executes.
        let log: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let log_mock = log.clone();

        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_activity_call("slow")
            .runs(move |_| {
                log_mock.lock().unwrap().push("runs");
                Ok(Vec::new())
            })
            .after(Duration::from_secs(10));

        let log_wf = log.clone();
        let run = env.execute(|ctx| async move {
            let activity = ctx.execute_activity("slow", None, Default::default());
            let timer = ctx.sleep(Duration::from_secs(5));
            futures::pin_mut!(activity, timer);
            let activity = match futures::future::select(timer, activity).await {
                futures::future::Either::Left((_, activity)) => {
                    log_wf.lock().unwrap().push("timer");
                    activity
                }
                futures::future::Either::Right(_) => {
                    panic!("the 10s-delayed activity must not beat the 5s timer")
                }
            };
            activity.await?;
            Ok(Vec::new())
        });

        assert!(run.is_ok());
        assert_eq!(
            *log.lock().unwrap(),
            vec!["timer", "runs"],
            "the .runs closure must execute at the delayed virtual delivery time, \
             not when the activity is scheduled"
        );
    }

    #[test]
    fn completion_listener_under_after_fires_at_delivery_time() {
        let completed = Arc::new(Mutex::new(false));
        let observed_at_5s: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));

        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_activity_call("slow")
            .returns(Vec::new())
            .after(Duration::from_secs(10));
        let completed_listener = completed.clone();
        env.on_activity_completed(move |_, _| *completed_listener.lock().unwrap() = true);
        // Probe at t=5s: the activity was scheduled at t=0 but delivers at t=10s,
        // so the completion listener must not have fired yet.
        let completed_probe = completed.clone();
        let observed_probe = observed_at_5s.clone();
        env.register_delayed_callback(Duration::from_secs(5), move |_ctx| {
            *observed_probe.lock().unwrap() = Some(*completed_probe.lock().unwrap());
        });

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("slow", None, Default::default())
                .await?;
            Ok(Vec::new())
        });

        assert!(run.is_ok());
        assert_eq!(
            *observed_at_5s.lock().unwrap(),
            Some(false),
            "the completion listener must not fire at schedule time"
        );
        assert!(
            *completed.lock().unwrap(),
            "the completion listener fires once the result is delivered"
        );
    }

    #[test]
    fn real_child_workflow_executes_when_registered() {
        let mut env = WorkflowTestEnv::new();
        // The real child implementation doubles its input via a mocked activity —
        // proving the nested run shares the parent's mock tables.
        env.register_workflow("Child", |ctx, args| async move {
            ctx.execute_activity("double", args, Default::default())
                .await
        });
        env.on_activity_call("double").runs(|args| {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            Ok(serde_json::to_vec(&(n * 2)).unwrap())
        });

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", json_args(&21), options)
                .await
        });

        assert!(
            run.was_activity_executed("double"),
            "the real child's activity runs against the shared mock tables"
        );
        let n: i32 = serde_json::from_slice(&run.unwrap_output()).unwrap();
        assert_eq!(n, 42, "the real child implementation must run");
    }

    #[test]
    fn real_child_workflow_virtual_time_advances_parent_clock() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.register_workflow("Child", |ctx, _args| async move {
            ctx.sleep(Duration::from_secs(30)).await;
            Ok(b"done".to_vec())
        });

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            let out = ctx.execute_child_workflow("Child", None, options).await?;
            assert_eq!(out, b"done".to_vec());
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 30,
            "the child's 30s of virtual time must advance the parent's clock"
        );
    }

    #[test]
    fn child_mock_wins_over_registered_real_workflow() {
        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Child", |ctx, _args| async move {
            ctx.execute_activity("real_marker", None, Default::default())
                .await
        });
        env.on_child_workflow("Child", b"mocked".to_vec());

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await
        });

        assert!(
            !run.was_activity_executed("real_marker"),
            "a matching mock must preempt the registered real implementation"
        );
        assert_eq!(run.unwrap_output(), b"mocked".to_vec());
    }

    #[test]
    fn real_child_workflow_failure_propagates_to_parent() {
        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Child", |_ctx, _args| async move {
            Err(WorkflowError::message("child exploded"))
        });

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.to_string().contains("child exploded"), "got: {e}"),
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn real_child_workflow_blocked_surfaces_clear_error() {
        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Child", |ctx, _args| async move {
            let mut channel = ctx.get_signal_channel("never");
            let _ = channel.recv().await;
            Ok(Vec::new())
        });

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(
                    message.contains("blocked on an external event"),
                    "got: {message}"
                );
                assert!(message.contains("'child-1'"), "got: {message}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn unmocked_unregistered_child_fails_with_clear_message() {
        let env = WorkflowTestEnv::new();

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "ghost-child".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Ghost", None, options).await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(
                    message.contains("no mock registered for child workflow type 'Ghost'"),
                    "got: {message}"
                );
                assert!(
                    message.contains("(workflow id 'ghost-child')"),
                    "got: {message}"
                );
                assert!(message.contains("register_workflow"), "got: {message}");
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn real_child_completion_listener_fires_with_child_result() {
        let completed = Arc::new(Mutex::new(Vec::new()));
        let completed_listener = completed.clone();

        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Child", |_ctx, _args| async move { Ok(b"ok".to_vec()) });
        env.on_child_completed(move |id, ok| {
            completed_listener
                .lock()
                .unwrap()
                .push((id.to_string(), ok))
        });

        let run = env.execute(|ctx| async move {
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await
        });

        assert!(run.is_ok());
        assert_eq!(
            *completed.lock().unwrap(),
            vec![("child-1".to_string(), true)]
        );
    }

    // -------------------------------------------------------------------------------
    // Issue #156: type-keyed child mocks (Go's OnWorkflow keying), real-child
    // continue-as-new simulation, and signal delivery into real children.
    // -------------------------------------------------------------------------------

    fn child_options(workflow_id: &str) -> crabdance_core::ChildWorkflowOptions {
        crabdance_core::ChildWorkflowOptions {
            workflow_id: workflow_id.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn child_mock_keyed_by_type_matches_every_instance() {
        let mut env = WorkflowTestEnv::new();
        // One type-keyed mock serves every instance of the type (Go's OnWorkflow).
        env.on_child_workflow("Child", b"mocked".to_vec()).times(2);

        let run = env.execute(|ctx| async move {
            let first = ctx
                .execute_child_workflow("Child", None, child_options("child-1"))
                .await?;
            let second = ctx
                .execute_child_workflow("Child", None, child_options("child-2"))
                .await?;
            Ok([first, b",".to_vec(), second].concat())
        });

        run.assert_expectations();
        assert_eq!(run.unwrap_output(), b"mocked,mocked".to_vec());
    }

    #[test]
    fn with_workflow_id_restricts_child_mock_to_instance() {
        let mut env = WorkflowTestEnv::new();
        // Instance-specific call first, catch-all for the type after.
        env.on_child_workflow_call("Child")
            .with_workflow_id("child-1")
            .returns(b"special".to_vec())
            .once();
        env.on_child_workflow_call("Child")
            .returns(b"generic".to_vec());

        let run = env.execute(|ctx| async move {
            let first = ctx
                .execute_child_workflow("Child", None, child_options("child-1"))
                .await?;
            let second = ctx
                .execute_child_workflow("Child", None, child_options("child-2"))
                .await?;
            Ok([first, b",".to_vec(), second].concat())
        });

        run.assert_expectations();
        assert_eq!(run.unwrap_output(), b"special,generic".to_vec());
    }

    #[test]
    #[should_panic(expected = "with_workflow_id is a child-workflow matcher")]
    fn with_workflow_id_on_activity_mock_panics() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity_call("op").with_workflow_id("child-1");
    }

    #[test]
    #[should_panic(
        expected = "child workflow 'Child' (workflow id 'child-1') expected 1 call(s), got 0"
    )]
    fn unmet_id_restricted_expectation_names_the_instance() {
        let mut env = WorkflowTestEnv::new();
        env.on_child_workflow_call("Child")
            .with_workflow_id("child-1")
            .returns(b"never".to_vec())
            .once();

        let run = env.execute(|_ctx| async move { Ok(Vec::new()) });
        run.assert_expectations();
    }

    #[test]
    fn id_restricted_mock_without_fallback_fails_clearly() {
        let mut env = WorkflowTestEnv::new();
        env.on_child_workflow_call("Child")
            .with_workflow_id("child-1")
            .returns(b"special".to_vec());

        // A different instance of the same type has no matching call and no real
        // implementation registered for the type.
        let run = env.execute(|ctx| async move {
            ctx.execute_child_workflow("Child", None, child_options("child-2"))
                .await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(
                    message.contains("no mock call for child workflow 'Child'"),
                    "got: {message}"
                );
                assert!(
                    message.contains("(workflow id 'child-2')"),
                    "got: {message}"
                );
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn real_child_continue_as_new_reruns_until_completion() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        // Each run consumes 10s of virtual time, then continues as new with n-1
        // until n reaches zero — the parent must observe only the final result.
        env.register_workflow("Countdown", |ctx, args| async move {
            let n: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            ctx.sleep(Duration::from_secs(10)).await;
            if n > 0 {
                ctx.continue_as_new(
                    "Countdown",
                    Some(serde_json::to_vec(&(n - 1)).unwrap()),
                    Default::default(),
                )
                .await
            } else {
                Ok(b"done".to_vec())
            }
        });

        let run = env.execute(|ctx| async move {
            let out = ctx
                .execute_child_workflow(
                    "Countdown",
                    Some(serde_json::to_vec(&2).unwrap()),
                    child_options("countdown-1"),
                )
                .await?;
            assert_eq!(
                out,
                b"done".to_vec(),
                "the parent sees the final run's result"
            );
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 30,
            "all three runs' virtual time (3 x 10s) must advance the parent's clock"
        );
    }

    #[test]
    fn real_child_continue_as_new_to_unregistered_type_fails_clearly() {
        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Child", |ctx, _args| async move {
            ctx.continue_as_new("OtherType", None, Default::default())
                .await
        });

        let run = env.execute(|ctx| async move {
            ctx.execute_child_workflow("Child", None, child_options("child-1"))
                .await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(
                    message.contains("continued as new as workflow type 'OtherType'"),
                    "got: {message}"
                );
                assert!(
                    message.contains("no registered implementation"),
                    "got: {message}"
                );
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    #[test]
    fn delayed_child_callback_delivers_signal_into_real_child() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.register_workflow("Waiter", |ctx, _args| async move {
            let mut channel = ctx.get_signal_channel("go");
            let payload = channel.recv().await.unwrap_or_default();
            Ok(payload)
        });
        // The callback receives the *child's* context, so the signal lands in the
        // nested run — the seam register_delayed_callback (parent context) lacks.
        env.register_delayed_callback_for_child("waiter-1", Duration::from_secs(5), |ctx| {
            ctx.add_signal("go", b"into-child".to_vec());
        });

        let run = env.execute(|ctx| async move {
            let out = ctx
                .execute_child_workflow("Waiter", None, child_options("waiter-1"))
                .await?;
            assert_eq!(out, b"into-child".to_vec());
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 5,
            "the child's wait until the t=5s signal must advance the parent's clock"
        );
    }

    #[test]
    fn child_callback_survives_continue_as_new_hop() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        // Run 1 (phase 0) sleeps 2s and continues as new; run 2 (phase 1) blocks on
        // the signal. The t=7s callback is unfired when run 1 ends, so it must be
        // carried into the continued run and delivered there.
        env.register_workflow("TwoPhase", |ctx, args| async move {
            let phase: i32 = serde_json::from_slice(&args.unwrap()).unwrap();
            if phase == 0 {
                ctx.sleep(Duration::from_secs(2)).await;
                ctx.continue_as_new(
                    "TwoPhase",
                    Some(serde_json::to_vec(&1).unwrap()),
                    Default::default(),
                )
                .await
            } else {
                let mut channel = ctx.get_signal_channel("go");
                Ok(channel.recv().await.unwrap_or_default())
            }
        });
        env.register_delayed_callback_for_child("tp-1", Duration::from_secs(7), |ctx| {
            ctx.add_signal("go", b"late".to_vec());
        });

        let run = env.execute(|ctx| async move {
            let out = ctx
                .execute_child_workflow(
                    "TwoPhase",
                    Some(serde_json::to_vec(&0).unwrap()),
                    child_options("tp-1"),
                )
                .await?;
            assert_eq!(
                out,
                b"late".to_vec(),
                "the continued run received the signal"
            );
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 7,
            "delivery happened at the callback's virtual deadline"
        );
    }

    #[test]
    fn real_child_blocked_error_points_at_child_callback_seam() {
        let mut env = WorkflowTestEnv::new();
        env.register_workflow("Waiter", |ctx, _args| async move {
            let mut channel = ctx.get_signal_channel("never");
            let _ = channel.recv().await;
            Ok(Vec::new())
        });

        let run = env.execute(|ctx| async move {
            ctx.execute_child_workflow("Waiter", None, child_options("waiter-1"))
                .await
        });

        match run.output_result() {
            Some(Err(e)) => {
                let message = e.to_string();
                assert!(
                    message.contains("register_delayed_callback_for_child"),
                    "got: {message}"
                );
            }
            other => panic!("expected failure, got {other:?}"),
        }
    }

    // -------------------------------------------------------------------------------
    // Issue #151: header/propagation seam (Go's SetHeader + ContextPropagators).
    // -------------------------------------------------------------------------------

    use crabdance_core::{W3CTraceContextPropagator, TRACEPARENT_HEADER};

    #[test]
    fn start_header_reaches_workflow_propagation_context() {
        let mut env = WorkflowTestEnv::new();
        env.set_context_propagators(vec![Arc::new(W3CTraceContextPropagator)]);
        env.set_start_header_field(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());

        let run = env.execute(|ctx| async move {
            // The worker seeds the propagation context from the started event's
            // header; the env must do the same with the configured start header.
            let value = ctx
                .propagation_context()
                .get(TRACEPARENT_HEADER)
                .map(|v| v.to_vec())
                .unwrap_or_default();
            Ok(value)
        });

        assert_eq!(run.unwrap_output(), b"00-abc-def-01".to_vec());
    }

    #[test]
    fn start_header_without_propagators_extracts_nothing() {
        let mut env = WorkflowTestEnv::new();
        // A header alone does nothing: extraction runs through propagators, and
        // none are configured (worker parity).
        env.set_start_header_field(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());

        let run =
            env.execute(|ctx| async move { Ok(vec![ctx.propagation_context().is_empty() as u8]) });

        assert_eq!(run.unwrap_output(), vec![1]);
    }

    #[test]
    fn workflow_injected_context_reaches_mocked_activity_outbound_header() {
        let mut env = WorkflowTestEnv::new();
        env.set_context_propagators(vec![Arc::new(W3CTraceContextPropagator)]);
        env.on_activity("op", b"ok".to_vec());

        let run = env.execute(|ctx| async move {
            let mut pc = crabdance_core::PropagationContext::new();
            pc.set(TRACEPARENT_HEADER, b"00-11-22-01".to_vec());
            ctx.set_propagation_context(pc);
            ctx.execute_activity("op", None, Default::default()).await
        });

        let header = run
            .activity_outbound_header("op")
            .expect("the mocked activity's outbound header must be observable");
        assert_eq!(
            header.get(TRACEPARENT_HEADER).map(|v| v.as_slice()),
            Some(&b"00-11-22-01"[..]),
            "the header carries the context the workflow injected"
        );
    }

    #[test]
    fn outbound_header_absent_without_propagators() {
        let mut env = WorkflowTestEnv::new();
        env.on_activity("op", b"ok".to_vec());

        let run = env.execute(|ctx| async move {
            let mut pc = crabdance_core::PropagationContext::new();
            pc.set(TRACEPARENT_HEADER, b"00-11-22-01".to_vec());
            ctx.set_propagation_context(pc);
            ctx.execute_activity("op", None, Default::default()).await
        });

        assert!(
            run.activity_outbound_header("op").is_none(),
            "with no propagators nothing is injected, so the header stays unset \
             (the worker's outbound-header semantics)"
        );
    }

    #[test]
    fn w3c_start_header_round_trips_to_outbound_headers_and_real_child() {
        let mut env = WorkflowTestEnv::new();
        env.set_context_propagators(vec![Arc::new(W3CTraceContextPropagator)]);
        env.set_start_header_field(TRACEPARENT_HEADER, b"00-abc-def-01".to_vec());
        env.on_activity("op", b"ok".to_vec());
        // The real child reports what reached *its* propagation context.
        env.register_workflow("Child", |ctx, _args| async move {
            Ok(ctx
                .propagation_context()
                .get(TRACEPARENT_HEADER)
                .map(|v| v.to_vec())
                .unwrap_or_default())
        });

        let run = env.execute(|ctx| async move {
            // The workflow never touches the propagation context: the start header
            // must flow through to every outbound boundary unchanged.
            ctx.execute_activity("op", None, Default::default()).await?;
            let options = crabdance_core::ChildWorkflowOptions {
                workflow_id: "child-1".to_string(),
                ..Default::default()
            };
            ctx.execute_child_workflow("Child", None, options).await
        });

        // Outbound activity header carries the start header's trace context...
        let activity_header = run
            .activity_outbound_header("op")
            .expect("activity outbound header captured");
        assert_eq!(
            activity_header
                .get(TRACEPARENT_HEADER)
                .map(|v| v.as_slice()),
            Some(&b"00-abc-def-01"[..])
        );
        // ...as does the child scheduling...
        let child_header = run
            .child_outbound_header("child-1")
            .expect("child outbound header captured");
        assert_eq!(
            child_header.get(TRACEPARENT_HEADER).map(|v| v.as_slice()),
            Some(&b"00-abc-def-01"[..])
        );
        // ...and the real child extracted it into its own propagation context,
        // completing the round trip through the W3C scaffold.
        assert_eq!(run.unwrap_output(), b"00-abc-def-01".to_vec());
    }

    #[test]
    fn activity_outbound_headers_lists_every_invocation_in_order() {
        let mut env = WorkflowTestEnv::new();
        env.set_context_propagators(vec![Arc::new(W3CTraceContextPropagator)]);
        env.on_activity("op", b"ok".to_vec());

        let run = env.execute(|ctx| async move {
            // First invocation: nothing propagated yet.
            ctx.execute_activity("op", None, Default::default()).await?;
            // Second invocation: after the workflow injects a trace context.
            let mut pc = crabdance_core::PropagationContext::new();
            pc.set(TRACEPARENT_HEADER, b"00-late-ctx-01".to_vec());
            ctx.set_propagation_context(pc);
            ctx.execute_activity("op", None, Default::default()).await
        });

        let headers = run.activity_outbound_headers("op");
        assert_eq!(headers.len(), 2);
        assert!(
            headers[0].is_none(),
            "the first invocation propagated nothing"
        );
        assert_eq!(
            headers[1]
                .as_ref()
                .and_then(|h| h.get(TRACEPARENT_HEADER))
                .map(|v| v.as_slice()),
            Some(&b"00-late-ctx-01"[..]),
            "the second invocation carries the injected context"
        );
    }

    // -------------------------------------------------------------------------------
    // ADR 0004 (issue #64): the `cancel_workflow`/`cancel_workflow_after` testsuite
    // trigger, the Rust analogue of Go's `env.CancelWorkflow()`.
    // -------------------------------------------------------------------------------

    #[test]
    fn cancel_workflow_after_unblocks_cancelled_future_and_completes_normally() {
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.cancel_workflow_after(Duration::from_secs(5));

        let run = env.execute(|ctx| async move {
            ctx.cancelled().await;
            // An Ok-returning workflow still completes normally after observing a
            // cancellation (ADR 0004): the terminal decision follows the error type,
            // not the advisory cancel request.
            Ok(ctx.now().timestamp().to_string().into_bytes())
        });

        assert!(
            run.is_ok(),
            "an Ok-returning workflow completes normally after a cancel request"
        );
        let secs: i64 = String::from_utf8(run.unwrap_output())
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(
            secs, 5,
            "ctx.cancelled() must resolve exactly at the delivered cancel deadline"
        );
    }

    #[test]
    fn cancel_workflow_after_resolves_inflight_timer_early_and_is_observed() {
        // A workflow looping on 10s timers; cancelling mid-timer at t=15s must
        // resolve the in-flight (t=20s-deadline) timer early rather than waiting out
        // its full duration, with the workflow observing `is_cancelled() == true`.
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.cancel_workflow_after(Duration::from_secs(15));

        let run = env.execute(|ctx| async move {
            let mut ticks = 0u32;
            loop {
                ctx.sleep(Duration::from_secs(10)).await;
                ticks += 1;
                if ctx.is_cancelled() {
                    break;
                }
            }
            Ok(format!("{ticks}:{}", ctx.now().timestamp()).into_bytes())
        });

        assert!(run.is_ok());
        let out = String::from_utf8(run.unwrap_output()).unwrap();
        assert_eq!(
            out, "2:15",
            "the second sleep must resolve early at the t=15s cancel deadline (not \
             wait out its t=20s natural deadline), with is_cancelled() observed true"
        );
    }

    #[test]
    fn cancel_workflow_after_resolves_blocked_activity_await_as_cancelled() {
        // An activity mocked to never deliver on its own (a huge `.after` delay);
        // only the cancellation resolves the plain `.await`, with a cancelled error
        // (default `wait_for_cancellation: false` resolves immediately rather than
        // waiting out the activity).
        let mut env = WorkflowTestEnv::new();
        env.set_start_time_nanos(0);
        env.on_activity_call("block_forever")
            .returns(Vec::new())
            .after(Duration::from_secs(3600 * 24 * 365));
        env.cancel_workflow_after(Duration::from_secs(5));

        let run = env.execute(|ctx| async move {
            ctx.execute_activity("block_forever", None, Default::default())
                .await
        });

        match run.output_result() {
            Some(Err(e)) => assert!(e.is_cancelled(), "expected a cancelled error, got: {e}"),
            other => panic!("expected a cancelled failure, got {other:?}"),
        }
    }

    #[test]
    fn cancel_workflow_delivers_at_the_workflows_first_blocking_point() {
        // `cancel_workflow()` (no delay) delivers as soon as the workflow blocks on
        // anything; a workflow that blocks immediately (here, on its own
        // `ctx.cancelled()`) sees it before doing anything else.
        let mut env = WorkflowTestEnv::new();
        env.cancel_workflow();

        let run = env.execute(|ctx| async move {
            ctx.cancelled().await;
            Ok(vec![ctx.is_cancelled() as u8])
        });

        assert!(run.is_ok());
        assert_eq!(run.unwrap_output(), vec![1]);
    }
}
