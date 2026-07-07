use crate::executor::cache::{CachedWorkflow, WorkflowCache, WorkflowExecutionKey};
use crate::executor::live_local_activities::LiveLocalActivities;
use crate::executor::replay::ReplayEngine;
use crate::local_activity_queue::{
    LocalActivityCancellation, LocalActivityQueue, LocalActivityResult,
};
use crate::registry::Registry;
use crate::replay_verifier::{extra_decision_error, mismatch_error, missing_decision_error};
use crate::{NonDeterministicWorkflowPolicy, WorkerOptions};
use crabdance_core::{
    CadenceError, DataConverter, InterceptorChain, InterceptorContext, JsonDataConverter,
    Operation, Outcome, ReplayContext, TransportError, WorkflowInfo,
};
use crabdance_proto::shared::{
    ActivityType, ContinueAsNewWorkflowExecutionDecisionAttributes, Decision, Memo,
    RequestCancelExternalWorkflowExecutionDecisionAttributes,
    ScheduleActivityTaskDecisionAttributes, SearchAttributes,
    SignalExternalWorkflowExecutionDecisionAttributes,
    StartChildWorkflowExecutionDecisionAttributes, StartTimerDecisionAttributes, TaskList,
    TaskListKind, WorkflowType,
};
use crabdance_proto::workflow_service::{
    GetWorkflowExecutionHistoryRequest, PollForDecisionTaskResponse, WorkflowService,
};
use crabdance_proto::{QueryResultType, WorkflowQueryResult};
use crabdance_workflow::commands::{
    ContinueAsNewWorkflowCommand, StartChildWorkflowCommand, WorkflowCommand,
};
use crabdance_workflow::context::{ActivityWatchState, CommandSink, WorkflowContext};
use crabdance_workflow::dispatcher::{WorkflowDispatcher, WorkflowTask};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use crabdance_workflow::future::{
    ActivityFailureInfo, ActivityFailureType, DefaultWorkflowError, WorkflowError,
};
use crabdance_workflow::state_machine::{
    ActivityDecisionStateMachine, ChildWorkflowDecisionStateMachine, DecisionId,
    RequestCancelExternalWorkflowDecisionStateMachine, SignalExternalWorkflowDecisionStateMachine,
    StateMachineDecisionType, TimerDecisionStateMachine,
};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::task::Poll;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

/// Reserved query-id under which a direct (legacy) query task's single answer is
/// returned from [`WorkflowExecutor::execute_decision_task`].
///
/// A direct query arrives on the singular `query` field of the poll response and
/// has no server-assigned query id (unlike the consistent-query `queries` map),
/// so its result is keyed under this sentinel for
/// [`WorkflowExecutor::execute_query_task`] to unwrap.
const DIRECT_QUERY_RESULT_KEY: &str = "__direct_query__";

/// Evaluate a single query against the workflow's registered query handlers,
/// producing the [`WorkflowQueryResult`] to report to the server. A missing
/// handler or a handler error both yield a `Failed` result carrying the error
/// message, mirroring Go's query evaluation.
fn evaluate_query(
    handlers: &HashMap<String, crabdance_workflow::context::QueryHandler>,
    query: &crabdance_proto::workflow_service::WorkflowQuery,
) -> WorkflowQueryResult {
    match handlers.get(&query.query_type) {
        Some(handler) => match handler(query.query_args.clone().unwrap_or_default()) {
            Ok(result_data) => WorkflowQueryResult {
                query_type: Some(query.query_type.clone()),
                answer: Some(result_data),
                error_message: None,
                query_result_type: QueryResultType::Answered,
            },
            Err(reason) => WorkflowQueryResult {
                query_type: Some(query.query_type.clone()),
                answer: None,
                error_message: Some(reason),
                query_result_type: QueryResultType::Failed,
            },
        },
        None => WorkflowQueryResult {
            query_type: Some(query.query_type.clone()),
            answer: None,
            error_message: Some(format!("Unknown query type: {}", query.query_type)),
            query_result_type: QueryResultType::Failed,
        },
    }
}

/// Fraction of a decision task's start-to-close timeout after which, if local
/// activities are still running, the worker force-completes the current decision
/// task carrying the markers recorded so far and continues on a heartbeated
/// follow-up decision task. Matches Go's `ratioToForceCompleteDecisionTaskComplete`
/// (internal_task_pollers.go).
const RATIO_TO_FORCE_COMPLETE_DECISION_TASK: f64 = 0.8;

/// Convert ActivityError to ActivityFailureInfo
fn activity_error_to_failure_info(error: &crate::registry::ActivityError) -> ActivityFailureInfo {
    use crate::registry::ActivityError;

    match error {
        ActivityError::ExecutionFailed(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::ExecutionFailed,
            message: err.to_string(),
            details: None,
            retryable: false,
        },
        ActivityError::Panic { error, .. } => ActivityFailureInfo {
            failure_type: ActivityFailureType::Panic,
            message: error.to_string(),
            details: None,
            retryable: false,
        },
        ActivityError::Retryable(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Retryable,
            message: err.to_string(),
            details: None,
            retryable: true,
        },
        ActivityError::NonRetryable(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::NonRetryable,
            message: err.to_string(),
            details: None,
            retryable: false,
        },
        ActivityError::Application(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Application,
            message: err.to_string(),
            details: None,
            retryable: false,
        },
        ActivityError::Custom { reason, details } => ActivityFailureInfo {
            failure_type: ActivityFailureType::Application,
            message: reason.clone(),
            details: (!details.is_empty()).then(|| details.clone()),
            retryable: false,
        },
        ActivityError::RetryableWithDelay(err, _delay) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Retryable,
            message: err.to_string(),
            details: None,
            retryable: true,
        },
        ActivityError::Cancelled { details } => ActivityFailureInfo {
            failure_type: ActivityFailureType::Cancelled,
            message: "Activity cancelled".to_string(),
            details: details.clone(),
            retryable: false,
        },
        // Result-pending is an async-completion signal handled at the activity-task
        // boundary, not in workflow decisions; surface defensively as a failure here.
        ActivityError::ResultPending => ActivityFailureInfo {
            failure_type: ActivityFailureType::ExecutionFailed,
            message: "Activity result pending".to_string(),
            details: None,
            retryable: false,
        },
        ActivityError::Timeout(timeout_type) => {
            let failure_type = match timeout_type {
                crabdance_proto::shared::TimeoutType::StartToClose => ActivityFailureType::Timeout(
                    crabdance_workflow::future::TimeoutType::StartToClose,
                ),
                crabdance_proto::shared::TimeoutType::ScheduleToStart => {
                    ActivityFailureType::Timeout(
                        crabdance_workflow::future::TimeoutType::ScheduleToStart,
                    )
                }
                crabdance_proto::shared::TimeoutType::ScheduleToClose => {
                    ActivityFailureType::Timeout(
                        crabdance_workflow::future::TimeoutType::ScheduleToClose,
                    )
                }
                crabdance_proto::shared::TimeoutType::Heartbeat => {
                    ActivityFailureType::Timeout(crabdance_workflow::future::TimeoutType::Heartbeat)
                }
            };
            ActivityFailureInfo {
                failure_type,
                message: format!("Activity timed out: {:?}", timeout_type),
                details: None,
                retryable: false,
            }
        }
    }
}

// Type alias to reduce complexity
type LocalActivityWakers = Arc<
    Mutex<HashMap<String, tokio::sync::oneshot::Sender<Result<Vec<u8>, DefaultWorkflowError>>>>,
>;

/// Activity ids whose cancellation was requested this decision task (via
/// `RequestCancelLocalActivity`). A pending submission carrying one of these is
/// completed as cancelled through the marker path instead of being dispatched.
type LocalActivityCancelRequests = Arc<Mutex<HashSet<String>>>;

/// Cancellation latches for local activities already dispatched to the executor
/// this decision task, keyed by activity id, so a `RequestCancelLocalActivity`
/// arriving after dispatch can interrupt the running attempt (Go's
/// `task.cancel()`).
type LocalActivityCancelTokens = Arc<Mutex<HashMap<String, LocalActivityCancellation>>>;

struct ReplayCommandSink {
    engine: Arc<Mutex<ReplayEngine>>,
    default_task_list: String,
    #[expect(dead_code)]
    local_activity_queue: LocalActivityQueue,
    workflow_info: WorkflowInfo,
    // Track pending local activity submissions
    pending_local_activity_submissions: Arc<Mutex<Vec<PendingLocalActivitySubmission>>>,
    // Map of activity_id to waker for unblocking workflow when local activity completes
    local_activity_wakers: LocalActivityWakers,
    // Activity ids whose cancellation the workflow requested this task, and the
    // per-attempt cancellation latches for already-dispatched local activities.
    // Shared with the decision loop so a `RequestCancelLocalActivity` (submitted
    // synchronously when the workflow's scope is cancelled) can either mark a
    // still-pending submission for cancelled completion or interrupt a running
    // attempt.
    local_activity_cancel_requests: LocalActivityCancelRequests,
    local_activity_cancel_tokens: LocalActivityCancelTokens,
    // Deterministic per-decision-task counter for generating stable marker IDs. Using
    // wall-clock time here would produce a different ID on replay than on the original
    // execution, corrupting replay matching.
    marker_sequence: Arc<AtomicU64>,
    // Live propagation context (shared with the WorkflowContext) and the configured
    // propagators, used to inject trace context / baggage into outbound activity and
    // child-workflow headers (Go's ContextPropagators on the wire).
    propagation: Arc<Mutex<crabdance_core::PropagationContext>>,
    propagators: Vec<Arc<dyn crabdance_core::ContextPropagator>>,
}

impl ReplayCommandSink {
    /// Build the header carrier for an outbound boundary by injecting the live
    /// propagation context through the configured propagators. Returns `None` when
    /// nothing is propagated (no propagators, or an empty carrier), so the common
    /// path leaves the header unset.
    fn outbound_header(&self) -> Option<crabdance_proto::shared::Header> {
        if self.propagators.is_empty() {
            return None;
        }
        let context = self.propagation.lock().unwrap();
        let mut carrier = crabdance_core::PropagationCarrier::new();
        for propagator in &self.propagators {
            propagator.inject(&context, &mut carrier);
        }
        if carrier.is_empty() {
            None
        } else {
            Some(crabdance_proto::shared::Header { fields: carrier })
        }
    }
}

// Represents a local activity that needs to be executed
struct PendingLocalActivitySubmission {
    activity_id: String,
    activity_type: String,
    args: Option<Vec<u8>>,
    options: crabdance_workflow::LocalActivityOptions,
    /// Outbound propagation header snapshotted when the workflow scheduled the
    /// local activity (Go keeps the workflow header on `localActivityTask.header`),
    /// so the local activity's `ActivityContext` observes the same trace context /
    /// baggage a regular activity would.
    header: Option<crabdance_proto::shared::Header>,
}

/// If a genuinely new decision (`added`) was emitted while execution was still
/// replaying recorded history, capture its proto form as a divergence: a
/// deterministic re-execution can only re-emit decisions history already
/// contains, and those are absorbed by pre-initiated state machines.
fn note_divergence_if_replaying(
    engine: &mut ReplayEngine,
    added: bool,
    decision_type: StateMachineDecisionType,
    id: &str,
) {
    if !added || !engine.is_replaying_now() {
        return;
    }
    let decision_id = DecisionId::new(decision_type, id);
    let divergent = engine
        .decisions_helper
        .get_decision(&decision_id)
        .and_then(|machine| machine.get_decision());
    if let Some(decision) = divergent {
        engine.note_replay_divergence(decision);
    }
}

/// Map the authoring-crate workflow-ID-reuse policy onto its wire enum.
fn convert_workflow_id_reuse_policy(
    policy: crabdance_core::WorkflowIdReusePolicy,
) -> crabdance_proto::shared::WorkflowIdReusePolicy {
    use crabdance_core::WorkflowIdReusePolicy as Core;
    use crabdance_proto::shared::WorkflowIdReusePolicy as Wire;
    match policy {
        Core::AllowDuplicateFailedOnly => Wire::AllowDuplicateFailedOnly,
        Core::AllowDuplicate => Wire::AllowDuplicate,
        Core::RejectDuplicate => Wire::RejectDuplicate,
        Core::TerminateIfRunning => Wire::TerminateIfRunning,
    }
}

/// Map the authoring-crate parent-close policy onto its wire enum.
fn convert_parent_close_policy(
    policy: crabdance_core::ParentClosePolicy,
) -> crabdance_proto::shared::ParentClosePolicy {
    use crabdance_core::ParentClosePolicy as Core;
    use crabdance_proto::shared::ParentClosePolicy as Wire;
    match policy {
        Core::Terminate => Wire::Terminate,
        Core::RequestCancel => Wire::RequestCancel,
        Core::Abandon => Wire::Abandon,
    }
}

/// Build a wire `Memo` from an iterator of key/value payload pairs, returning
/// `None` when there are no fields so the common path leaves the memo unset.
fn memo_from_pairs<I>(pairs: Option<I>) -> Option<Memo>
where
    I: IntoIterator<Item = (String, Vec<u8>)>,
{
    let fields: HashMap<String, Vec<u8>> = pairs?.into_iter().collect();
    if fields.is_empty() {
        None
    } else {
        Some(Memo { fields })
    }
}

/// Build wire `SearchAttributes` from an iterator of key/value payload pairs,
/// returning `None` when there are no fields.
fn search_attributes_from_pairs<I>(pairs: Option<I>) -> Option<SearchAttributes>
where
    I: IntoIterator<Item = (String, Vec<u8>)>,
{
    let indexed_fields: HashMap<String, Vec<u8>> = pairs?.into_iter().collect();
    if indexed_fields.is_empty() {
        None
    } else {
        Some(SearchAttributes { indexed_fields })
    }
}

/// Map the authoring-crate retry policy onto its wire representation.
fn convert_retry_policy(
    policy: crabdance_core::RetryPolicy,
) -> crabdance_proto::shared::RetryPolicy {
    crabdance_proto::shared::RetryPolicy {
        initial_interval_in_seconds: policy.initial_interval.as_secs() as i32,
        backoff_coefficient: policy.backoff_coefficient,
        maximum_interval_in_seconds: policy.maximum_interval.as_secs() as i32,
        maximum_attempts: policy.maximum_attempts,
        non_retryable_error_types: policy.non_retryable_error_types,
        expiration_interval_in_seconds: policy.expiration_interval.as_secs() as i32,
    }
}

/// Map a wire retry policy back onto the authoring-crate representation. Inverse
/// of [`convert_retry_policy`]; used to surface the started event's retry policy
/// on `WorkflowInfo` (Go reads `attributes.RetryPolicy` directly).
fn convert_retry_policy_from_wire(
    policy: &crabdance_proto::shared::RetryPolicy,
) -> crabdance_core::RetryPolicy {
    crabdance_core::RetryPolicy {
        initial_interval: Duration::from_secs(policy.initial_interval_in_seconds.max(0) as u64),
        backoff_coefficient: policy.backoff_coefficient,
        maximum_interval: Duration::from_secs(policy.maximum_interval_in_seconds.max(0) as u64),
        maximum_attempts: policy.maximum_attempts,
        non_retryable_error_types: policy.non_retryable_error_types.clone(),
        expiration_interval: Duration::from_secs(
            policy.expiration_interval_in_seconds.max(0) as u64
        ),
    }
}

/// Build the wire attributes for a `StartChildWorkflowExecution` decision,
/// threading every option the authoring API accepts (parent-close and
/// workflow-ID-reuse policies, memo, search attributes) plus the outbound
/// propagation `header` onto the decision.
fn build_start_child_workflow_attrs(
    cmd: &StartChildWorkflowCommand,
    header: Option<crabdance_proto::shared::Header>,
) -> StartChildWorkflowExecutionDecisionAttributes {
    StartChildWorkflowExecutionDecisionAttributes {
        domain: cmd.options.domain.clone().unwrap_or_default(),
        workflow_id: cmd.workflow_id.clone(),
        workflow_type: Some(WorkflowType {
            name: cmd.workflow_type.clone(),
        }),
        task_list: Some(TaskList {
            name: cmd.options.task_list.clone().unwrap_or_default(),
            kind: TaskListKind::Normal,
        }),
        input: cmd.args.clone(),
        execution_start_to_close_timeout_seconds: Some(
            cmd.options.execution_start_to_close_timeout.as_secs() as i32,
        ),
        task_start_to_close_timeout_seconds: Some(
            cmd.options.task_start_to_close_timeout.as_secs() as i32,
        ),
        retry_policy: cmd.options.retry_policy.clone().map(convert_retry_policy),
        cron_schedule: cmd.options.cron_schedule.clone(),
        header,
        memo: memo_from_pairs(cmd.options.memo.clone()),
        search_attributes: search_attributes_from_pairs(cmd.options.search_attributes.clone()),
        workflow_id_reuse_policy: Some(convert_workflow_id_reuse_policy(
            cmd.options.workflow_id_reuse_policy,
        )),
        parent_close_policy: Some(convert_parent_close_policy(cmd.options.parent_close_policy)),
        control: None,
        decision_task_completed_event_id: 0,
    }
}

/// Build the wire attributes for a `ContinueAsNewWorkflowExecution` decision.
///
/// Memo and search attributes follow Go's semantics: when the continue-as-new
/// options specify them they win, otherwise the current run's values
/// (`inherited_memo` / `inherited_search_attributes`, sourced from the
/// `WorkflowInfo`) are carried forward. The outbound propagation `header` is
/// threaded on unconditionally.
fn build_continue_as_new_attrs(
    cmd: ContinueAsNewWorkflowCommand,
    header: Option<crabdance_proto::shared::Header>,
    inherited_memo: Option<HashMap<String, Vec<u8>>>,
    inherited_search_attributes: Option<HashMap<String, Vec<u8>>>,
) -> ContinueAsNewWorkflowExecutionDecisionAttributes {
    let memo =
        memo_from_pairs(cmd.options.memo).or_else(|| inherited_memo.map(|fields| Memo { fields }));
    let search_attributes =
        search_attributes_from_pairs(cmd.options.search_attributes).or_else(|| {
            inherited_search_attributes.map(|indexed_fields| SearchAttributes { indexed_fields })
        });

    ContinueAsNewWorkflowExecutionDecisionAttributes {
        workflow_type: Some(WorkflowType {
            name: cmd.workflow_type,
        }),
        task_list: Some(TaskList {
            name: cmd.options.task_list,
            kind: TaskListKind::Normal,
        }),
        input: cmd.input,
        execution_start_to_close_timeout_seconds: Some(
            cmd.options.execution_start_to_close_timeout.as_secs() as i32,
        ),
        task_start_to_close_timeout_seconds: Some(
            cmd.options.task_start_to_close_timeout.as_secs() as i32,
        ),
        backoff_start_interval_in_seconds: None,
        retry_policy: cmd.options.retry_policy.map(convert_retry_policy),
        initiator: None,
        failure_details: None,
        last_completion_result: None,
        cron_schedule: cmd.options.cron_schedule,
        header,
        memo,
        search_attributes,
    }
}

impl CommandSink for ReplayCommandSink {
    /// Out-of-band, clock-gated view of an activity's recorded outcome, used by
    /// `SessionInfo::state()` to watch the long-running session-creation
    /// activity for worker death. The outcome only becomes `Ready` once the
    /// workflow's deterministic clock has reached the history boundary where it
    /// was observed, so a re-execution's probe sees it at the same virtual time
    /// as the original run (see `consume_activity_result_if_reached`).
    fn watch_activity(&self, activity_id: &str) -> ActivityWatchState {
        let engine = self.engine.lock().unwrap();
        match engine.consume_activity_result_if_reached(activity_id) {
            Some(Ok(data)) => ActivityWatchState::Ready(Ok(data)),
            Some(Err(crate::registry::ActivityError::Cancelled { details })) => {
                ActivityWatchState::Ready(Err(WorkflowError::Cancelled { details }))
            }
            Some(Err(e)) => ActivityWatchState::Ready(Err(WorkflowError::ActivityFailed(
                activity_error_to_failure_info(&e),
            ))),
            None => ActivityWatchState::Pending,
        }
    }

    fn submit(
        &self,
        command: WorkflowCommand,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, DefaultWorkflowError>> + Send>> {
        let engine = self.engine.clone();
        let default_task_list = self.default_task_list.clone();
        let pending_local_activity_submissions = self.pending_local_activity_submissions.clone();
        let local_activity_wakers = self.local_activity_wakers.clone();
        let local_activity_cancel_requests = self.local_activity_cancel_requests.clone();
        let local_activity_cancel_tokens = self.local_activity_cancel_tokens.clone();
        let marker_sequence = self.marker_sequence.clone();
        // Snapshot the current run's memo / search attributes so continue-as-new can
        // inherit them when its options omit them (Go parity).
        let inherited_memo = self.workflow_info.memo.clone();
        let inherited_search_attributes = self.workflow_info.search_attributes.clone();
        // Snapshot the outbound propagation header now (reads the live propagation
        // context), so the returned future does not borrow `self`.
        let outbound_header = self.outbound_header();

        Box::pin(async move {
            debug!(?command, "submitting workflow command");
            match command {
                WorkflowCommand::ScheduleActivity(cmd) => {
                    debug!(activity_id = %cmd.activity_id, "scheduling activity");

                    let task_list_name = if cmd.options.task_list.is_empty() {
                        default_task_list.clone()
                    } else {
                        cmd.options.task_list.clone()
                    };

                    debug!(
                        activity_id = %cmd.activity_id,
                        task_list = %task_list_name,
                        "scheduling activity on task list"
                    );

                    let attrs = ScheduleActivityTaskDecisionAttributes {
                        activity_id: cmd.activity_id.clone(),
                        activity_type: Some(ActivityType {
                            name: cmd.activity_type,
                        }),
                        task_list: Some(TaskList {
                            name: task_list_name,
                            kind: TaskListKind::Normal,
                        }),
                        input: cmd.args,
                        schedule_to_close_timeout_seconds: Some(
                            cmd.options.schedule_to_close_timeout.as_secs() as i32,
                        ),
                        start_to_close_timeout_seconds: Some(
                            cmd.options.start_to_close_timeout.as_secs() as i32,
                        ),
                        schedule_to_start_timeout_seconds: Some(
                            cmd.options.schedule_to_start_timeout.as_secs() as i32,
                        ),
                        heartbeat_timeout_seconds: Some(
                            cmd.options.heartbeat_timeout.as_secs() as i32
                        ),
                        retry_policy: cmd.options.retry_policy.map(|p| {
                            crabdance_proto::shared::RetryPolicy {
                                initial_interval_in_seconds: p.initial_interval.as_secs() as i32,
                                backoff_coefficient: p.backoff_coefficient,
                                maximum_interval_in_seconds: p.maximum_interval.as_secs() as i32,
                                maximum_attempts: p.maximum_attempts,
                                non_retryable_error_types: p.non_retryable_error_types,
                                expiration_interval_in_seconds: p.expiration_interval.as_secs()
                                    as i32,
                            }
                        }),
                        header: outbound_header.clone(),
                    };

                    let decision_proto = Decision {
                        decision_type: crabdance_proto::shared::DecisionType::ScheduleActivityTask,
                        attributes: Some(
                            crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(
                                Box::new(attrs.clone()),
                            ),
                        ),
                    };

                    // Claim the pre-initiated state machine for this id (if history
                    // recorded one) and compare attributes, whether the result is
                    // served from the cache below or the duplicate is suppressed.
                    let has_recorded_result = {
                        let mut engine_lock = engine.lock().unwrap();
                        engine_lock.claim_replay_decision(
                            &DecisionId::new(StateMachineDecisionType::Activity, &cmd.activity_id),
                            &decision_proto,
                        );
                        engine_lock.has_consumable_result(
                            StateMachineDecisionType::Activity,
                            &cmd.activity_id,
                        )
                    };

                    // A recorded result is consumed on the poll *after* the claim,
                    // never the same one: in the original execution no outcome can
                    // precede its own schedule decision, so sibling branches racing
                    // in the same pass (`workflow_select!` arms) were polled — and
                    // submitted their schedule decisions — before any result
                    // resolved the race. The yield reproduces that interleaving on
                    // a from-scratch re-execution; only the winning branch is
                    // re-polled, so only its consumption advances the replay clock,
                    // exactly like the original (issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_activity_result(&cmd.activity_id)
                        };
                        if let Some(result) = consumed {
                            debug!(activity_id = %cmd.activity_id, "activity completed from history");
                            return match result {
                                Ok(data) => Ok(data),
                                // A cancelled activity (recorded ActivityTaskCanceled) resolves
                                // as WorkflowError::Cancelled, so a CancellableActivity future
                                // observes cancellation rather than a generic failure.
                                Err(crate::registry::ActivityError::Cancelled { details }) => {
                                    Err(WorkflowError::Cancelled { details })
                                }
                                Err(e) => Err(WorkflowError::ActivityFailed(
                                    activity_error_to_failure_info(&e),
                                )),
                            };
                        }
                        // Consumable at claim time but not now — the cancel gate
                        // only shifts across pumps, so this is unexpected; fall
                        // through to the blocked path, which re-checks every poll.
                    }

                    // Try to add decision - if it already exists (from replay), add_decision returns false
                    let decision = Box::new(ActivityDecisionStateMachine::new(
                        cmd.activity_id.clone(),
                        attrs,
                    ));

                    let added = {
                        let mut engine_lock = engine.lock().unwrap();
                        let added = engine_lock.decisions_helper.add_decision(decision);
                        note_divergence_if_replaying(
                            &mut engine_lock,
                            added,
                            StateMachineDecisionType::Activity,
                            &cmd.activity_id,
                        );
                        added
                    };

                    if !added {
                        // Decision already exists (pre-created during replay or
                        // claimed above). Block, but re-check the recorded result
                        // on every poll rather than parking forever: a future
                        // whose first poll lands *before* its completion event is
                        // folded — the retained session-creation future probed by
                        // `SessionInfo::state()` — must still observe the result
                        // once the engine folds the event (issue #150; a plain
                        // `pending()` here latched such futures unresolved even
                        // after an `ActivityTaskTimedOut` landed in history).
                        debug!(activity_id = %cmd.activity_id, "activity already scheduled, blocking until completion");
                        let engine = engine.clone();
                        let activity_id = cmd.activity_id.clone();
                        return futures::future::poll_fn(move |_cx| {
                            let engine_lock = engine.lock().unwrap();
                            // Clock-gated: the result only becomes visible once
                            // execution has reached the boundary where it was
                            // observed, so an out-of-band probe cannot see it
                            // earlier in virtual time than the original
                            // execution did (which would diverge on replay).
                            match engine_lock.consume_activity_result_if_reached(&activity_id) {
                                Some(Ok(data)) => std::task::Poll::Ready(Ok(data)),
                                Some(Err(crate::registry::ActivityError::Cancelled {
                                    details,
                                })) => std::task::Poll::Ready(Err(WorkflowError::Cancelled {
                                    details,
                                })),
                                Some(Err(e)) => {
                                    std::task::Poll::Ready(Err(WorkflowError::ActivityFailed(
                                        activity_error_to_failure_info(&e),
                                    )))
                                }
                                None => std::task::Poll::Pending,
                            }
                        })
                        .await;
                    }

                    // New activity, will be included in pending decisions
                }
                WorkflowCommand::StartTimer(cmd) => {
                    let attrs = StartTimerDecisionAttributes {
                        timer_id: cmd.timer_id.clone(),
                        start_to_fire_timeout_seconds: cmd.duration.as_secs() as i64,
                    };

                    let decision_proto = Decision {
                        decision_type: crabdance_proto::shared::DecisionType::StartTimer,
                        attributes: Some(
                            crabdance_proto::shared::DecisionAttributes::StartTimerDecisionAttributes(
                                Box::new(attrs.clone()),
                            ),
                        ),
                    };

                    // Claim the pre-initiated state machine (see the activity arm),
                    // then check whether the timer already resolved in history.
                    let has_recorded_result = {
                        let mut engine_lock = engine.lock().unwrap();
                        engine_lock.claim_replay_decision(
                            &DecisionId::new(StateMachineDecisionType::Timer, &cmd.timer_id),
                            &decision_proto,
                        );
                        engine_lock
                            .has_consumable_result(StateMachineDecisionType::Timer, &cmd.timer_id)
                    };

                    // Claim on the first poll, consume on the next — see the
                    // activity arm (racing-combinator interleaving, issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_timer_result(&cmd.timer_id)
                        };
                        if let Some(result) = consumed {
                            // A recorded `TimerFired` resolves the timer as fired; a recorded
                            // `TimerCanceled` (stored as an error) resolves it as cancelled so
                            // the `CancellableTimer` future observes the cancellation.
                            return match result {
                                Ok(_) => Ok(Vec::new()),
                                Err(_) => Err(WorkflowError::cancelled()),
                            };
                        }
                        // Unexpectedly held back between polls — fall through to
                        // the blocked path, which re-checks every poll.
                    }

                    // Try to add decision - if it already exists (from replay), add_decision returns false
                    let decision =
                        Box::new(TimerDecisionStateMachine::new(cmd.timer_id.clone(), attrs));

                    let added = {
                        let mut engine_lock = engine.lock().unwrap();
                        let added = engine_lock.decisions_helper.add_decision(decision);
                        note_divergence_if_replaying(
                            &mut engine_lock,
                            added,
                            StateMachineDecisionType::Timer,
                            &cmd.timer_id,
                        );
                        added
                    };

                    if !added {
                        // Decision already exists (pre-created during replay). Block,
                        // but re-check the recorded result on every poll rather than
                        // parking forever: a timer result held back behind the cancel
                        // gate (e.g. a disconnected-scope timer that fired after the
                        // cancel event) is `None` until the cancellation is delivered,
                        // and must resolve once delivery + rearm re-drive this poll.
                        // With no recorded result the timer stays pending as before.
                        debug!(timer_id = %cmd.timer_id, "timer already scheduled, blocking until fired");
                        let engine = engine.clone();
                        let timer_id = cmd.timer_id.clone();
                        return futures::future::poll_fn(move |_cx| {
                            let engine_lock = engine.lock().unwrap();
                            match engine_lock.consume_timer_result(&timer_id) {
                                Some(Ok(_)) => std::task::Poll::Ready(Ok(Vec::new())),
                                Some(Err(_)) => {
                                    std::task::Poll::Ready(Err(WorkflowError::cancelled()))
                                }
                                None => std::task::Poll::Pending,
                            }
                        })
                        .await;
                    }
                }
                WorkflowCommand::CancelTimer(cmd) => {
                    let mut engine_lock = engine.lock().unwrap();
                    let id = DecisionId::new(StateMachineDecisionType::Timer, cmd.timer_id);
                    if let Some(decision) = engine_lock.decisions_helper.get_decision(&id) {
                        decision.cancel();
                    }
                    return Ok(Vec::new());
                }
                WorkflowCommand::RequestCancelActivity(cmd) => {
                    // Mirror the CancelTimer arm: drive the activity decision state
                    // machine's cancel transition. From `Initiated` this reaches
                    // `CanceledAfterInitiated`, whose `get_decision` emits
                    // `RequestCancelActivityTask`. Cancelling a machine that already
                    // reached a terminal state during replay (its `ActivityTaskCanceled`
                    // is in history) is a no-op, so a cancel already recorded in history is
                    // never re-emitted.
                    let mut engine_lock = engine.lock().unwrap();
                    let id = DecisionId::new(StateMachineDecisionType::Activity, cmd.activity_id);
                    if let Some(decision) = engine_lock.decisions_helper.get_decision(&id) {
                        decision.cancel();
                    }
                    return Ok(Vec::new());
                }
                WorkflowCommand::RequestCancelChildWorkflow(cmd) => {
                    // Mirror the RequestCancelActivity arm: drive the child-workflow
                    // decision state machine's cancel transition. From `Started` this
                    // reaches `CanceledAfterStarted`, whose `get_decision` emits a
                    // child-only `RequestCancelExternalWorkflowExecution`. A machine
                    // already terminal from replay (its `ChildWorkflowExecutionCanceled`
                    // is in history) is a no-op, so a cancel already recorded is never
                    // re-emitted.
                    let mut engine_lock = engine.lock().unwrap();
                    let id =
                        DecisionId::new(StateMachineDecisionType::ChildWorkflow, cmd.workflow_id);
                    if let Some(decision) = engine_lock.decisions_helper.get_decision(&id) {
                        decision.cancel();
                    }
                    return Ok(Vec::new());
                }
                WorkflowCommand::StartChildWorkflow(cmd) => {
                    let attrs = build_start_child_workflow_attrs(&cmd, outbound_header.clone());

                    let decision_proto = Decision {
                        decision_type:
                            crabdance_proto::shared::DecisionType::StartChildWorkflowExecution,
                        attributes: Some(
                            crabdance_proto::shared::DecisionAttributes::StartChildWorkflowExecutionDecisionAttributes(
                                Box::new(attrs.clone()),
                            ),
                        ),
                    };

                    // Claim the pre-initiated state machine (see the activity arm),
                    // then check if the child workflow already completed.
                    let has_recorded_result = {
                        let mut engine_lock = engine.lock().unwrap();
                        engine_lock.claim_replay_decision(
                            &DecisionId::new(
                                StateMachineDecisionType::ChildWorkflow,
                                &cmd.workflow_id,
                            ),
                            &decision_proto,
                        );
                        engine_lock.has_consumable_result(
                            StateMachineDecisionType::ChildWorkflow,
                            &cmd.workflow_id,
                        )
                    };

                    // Claim on the first poll, consume on the next — see the
                    // activity arm (racing-combinator interleaving, issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_child_workflow_result(&cmd.workflow_id)
                        };
                        if let Some(result) = consumed {
                            return match result {
                                Ok(data) => Ok(data),
                                // A cancelled child workflow (recorded
                                // ChildWorkflowExecutionCanceled) resolves as
                                // WorkflowError::Cancelled with its details, mirroring
                                // the activity arm, rather than a generic failure.
                                Err(crate::registry::ActivityError::Cancelled { details }) => {
                                    Err(WorkflowError::Cancelled { details })
                                }
                                Err(e) => Err(WorkflowError::child_workflow_failed(e.to_string())),
                            };
                        }
                        // Unexpectedly held back between polls — fall through to
                        // the blocked path, which re-checks every poll.
                    }

                    // Try to add decision - if it already exists (from replay), add_decision returns false
                    let decision = Box::new(ChildWorkflowDecisionStateMachine::new(
                        cmd.workflow_id.clone(),
                        attrs,
                    ));

                    let added = {
                        let mut engine_lock = engine.lock().unwrap();
                        let added = engine_lock.decisions_helper.add_decision(decision);
                        note_divergence_if_replaying(
                            &mut engine_lock,
                            added,
                            StateMachineDecisionType::ChildWorkflow,
                            &cmd.workflow_id,
                        );
                        added
                    };

                    if !added {
                        // Decision already exists (pre-created during replay). Block,
                        // but re-check the recorded result on every poll rather than
                        // parking forever (see the timer/activity arms): a child result
                        // held back behind the cancel gate is `None` until the
                        // cancellation is delivered and must resolve after delivery +
                        // rearm. With no recorded result the child stays pending.
                        debug!(workflow_id = %cmd.workflow_id, "child workflow already initiated, blocking until completion");
                        let engine = engine.clone();
                        let workflow_id = cmd.workflow_id.clone();
                        return futures::future::poll_fn(move |_cx| {
                            let engine_lock = engine.lock().unwrap();
                            match engine_lock.consume_child_workflow_result(&workflow_id) {
                                Some(Ok(data)) => std::task::Poll::Ready(Ok(data)),
                                Some(Err(crate::registry::ActivityError::Cancelled {
                                    details,
                                })) => std::task::Poll::Ready(Err(WorkflowError::Cancelled {
                                    details,
                                })),
                                Some(Err(e)) => std::task::Poll::Ready(Err(
                                    WorkflowError::child_workflow_failed(e.to_string()),
                                )),
                                None => std::task::Poll::Pending,
                            }
                        })
                        .await;
                    }
                }
                WorkflowCommand::ContinueAsNewWorkflow(cmd) => {
                    let mut engine_lock = engine.lock().unwrap();

                    let attrs = build_continue_as_new_attrs(
                        cmd,
                        outbound_header,
                        inherited_memo,
                        inherited_search_attributes,
                    );

                    engine_lock
                        .decisions_helper
                        .continue_as_new_workflow_execution(attrs);
                    drop(engine_lock);
                    return Ok(Vec::new());
                }
                WorkflowCommand::SignalExternalWorkflow(cmd) => {
                    let attrs = SignalExternalWorkflowExecutionDecisionAttributes {
                        domain: cmd.domain.unwrap_or_default(),
                        workflow_execution: Some(crabdance_proto::shared::WorkflowExecution {
                            workflow_id: cmd.workflow_id.clone(),
                            run_id: cmd.run_id.unwrap_or_default(),
                        }),
                        signal_name: cmd.signal_name,
                        input: cmd.args,
                        control: Some(cmd.signal_id.clone()),
                        child_workflow_only: cmd.child_workflow_only,
                    };

                    let decision_proto = Decision {
                        decision_type:
                            crabdance_proto::shared::DecisionType::SignalExternalWorkflowExecution,
                        attributes: Some(
                            crabdance_proto::shared::DecisionAttributes::SignalExternalWorkflowExecutionDecisionAttributes(
                                Box::new(attrs.clone()),
                            ),
                        ),
                    };

                    // Claim the pre-initiated state machine (see the activity arm),
                    // then check if the signal already completed in history.
                    let has_recorded_result = {
                        let mut engine_lock = engine.lock().unwrap();
                        engine_lock.claim_replay_decision(
                            &DecisionId::new(
                                StateMachineDecisionType::ExternalWorkflowSignal,
                                &cmd.signal_id,
                            ),
                            &decision_proto,
                        );
                        engine_lock.has_consumable_result(
                            StateMachineDecisionType::ExternalWorkflowSignal,
                            &cmd.signal_id,
                        )
                    };

                    // Claim on the first poll, consume on the next — see the
                    // activity arm (racing-combinator interleaving, issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_signal_external_workflow_result(&cmd.signal_id)
                        };
                        if let Some(result) = consumed {
                            return match result {
                                Ok(_) => Ok(Vec::new()),
                                Err(e) => Err(WorkflowError::ActivityFailed(
                                    activity_error_to_failure_info(&e),
                                )),
                            };
                        }
                        // Unexpectedly held back between polls — fall through and
                        // park with the pending decision below.
                    }

                    // Try to add decision - if it already exists (from replay), add_decision returns false
                    let decision = Box::new(SignalExternalWorkflowDecisionStateMachine::new(
                        cmd.signal_id.clone(),
                        attrs,
                    ));

                    {
                        let mut engine_lock = engine.lock().unwrap();
                        let added = engine_lock.decisions_helper.add_decision(decision);
                        note_divergence_if_replaying(
                            &mut engine_lock,
                            added,
                            StateMachineDecisionType::ExternalWorkflowSignal,
                            &cmd.signal_id,
                        );
                    }
                    // Cadence semantics: signal returns a Future that completes when the
                    // signal is accepted by the external workflow, observed on a later
                    // decision task. Block until then (fall through to pending below).
                }
                WorkflowCommand::RequestCancelExternalWorkflow(cmd) => {
                    let attrs = RequestCancelExternalWorkflowExecutionDecisionAttributes {
                        domain: cmd.domain.unwrap_or_default(),
                        workflow_execution: Some(crabdance_proto::shared::WorkflowExecution {
                            workflow_id: cmd.workflow_id.clone(),
                            run_id: cmd.run_id.unwrap_or_default(),
                        }),
                        control: Some(cmd.cancellation_id.clone()),
                        child_workflow_only: cmd.child_workflow_only,
                    };

                    let decision_proto = Decision {
                        decision_type:
                            crabdance_proto::shared::DecisionType::RequestCancelExternalWorkflowExecution,
                        attributes: Some(
                            crabdance_proto::shared::DecisionAttributes::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                                Box::new(attrs.clone()),
                            ),
                        ),
                    };

                    // Claim the pre-initiated state machine (see the activity arm),
                    // then check if the cancel request already completed in history.
                    let has_recorded_result = {
                        let mut engine_lock = engine.lock().unwrap();
                        engine_lock.claim_replay_decision(
                            &DecisionId::new(
                                StateMachineDecisionType::ExternalWorkflowCancellation,
                                &cmd.cancellation_id,
                            ),
                            &decision_proto,
                        );
                        engine_lock.has_consumable_result(
                            StateMachineDecisionType::ExternalWorkflowCancellation,
                            &cmd.cancellation_id,
                        )
                    };

                    // Claim on the first poll, consume on the next — see the
                    // activity arm (racing-combinator interleaving, issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_request_cancel_external_workflow_result(
                                &cmd.cancellation_id,
                            )
                        };
                        if let Some(result) = consumed {
                            return match result {
                                Ok(_) => Ok(Vec::new()),
                                Err(e) => Err(WorkflowError::ActivityFailed(
                                    activity_error_to_failure_info(&e),
                                )),
                            };
                        }
                        // Unexpectedly held back between polls — fall through and
                        // park with the pending decision below.
                    }

                    // Try to add decision - if it already exists (from replay), add_decision returns false
                    let decision =
                        Box::new(RequestCancelExternalWorkflowDecisionStateMachine::new(
                            cmd.cancellation_id.clone(),
                            attrs,
                        ));

                    {
                        let mut engine_lock = engine.lock().unwrap();
                        let added = engine_lock.decisions_helper.add_decision(decision);
                        note_divergence_if_replaying(
                            &mut engine_lock,
                            added,
                            StateMachineDecisionType::ExternalWorkflowCancellation,
                            &cmd.cancellation_id,
                        );
                    }
                    // Fall through to pending below until the cancel is observed on a
                    // later decision task.
                }
                WorkflowCommand::ScheduleLocalActivity(cmd) => {
                    debug!(activity_id = %cmd.activity_id, "scheduling local activity");

                    // Check if local activity result already exists in replay cache
                    let has_recorded_result = {
                        let engine_lock = engine.lock().unwrap();
                        engine_lock
                            .get_local_activity_result(&cmd.activity_id)
                            .is_some()
                    };

                    // Claim on the first poll, consume on the next — see the
                    // activity arm (racing-combinator interleaving, issue #65).
                    if has_recorded_result {
                        crabdance_workflow::future::yield_once().await;
                        let consumed = {
                            let engine_lock = engine.lock().unwrap();
                            engine_lock.consume_local_activity_result(&cmd.activity_id)
                        };
                        if let Some(marker_data) = consumed {
                            debug!(activity_id = %cmd.activity_id, "local activity completed from replay cache");
                            // Return the cached result from replay. Failed markers carry
                            // the Go-scheme (errReason, errJson) pair, from which the
                            // typed error is reconstructed (Go's `constructError`) so the
                            // failure round-trips to the same `ActivityFailureInfo` the
                            // live execution produced (issue #126).
                            return crabdance_workflow::local_activity::marker_data_to_result(
                                marker_data,
                            );
                        }
                    }

                    // Not in replay cache - record this as a pending submission
                    debug!(activity_id = %cmd.activity_id, "local activity not in cache, recording as pending");

                    // Create a channel to receive the result when local activity completes
                    let (result_tx, result_rx) = tokio::sync::oneshot::channel();

                    {
                        let mut pending = pending_local_activity_submissions.lock().unwrap();
                        pending.push(PendingLocalActivitySubmission {
                            activity_id: cmd.activity_id.clone(),
                            activity_type: cmd.activity_type.clone(),
                            args: cmd.args.clone(),
                            options: cmd.options.clone(),
                            // Snapshot of the live propagation context at schedule
                            // time, carried to the in-process executor the same way
                            // a regular activity's schedule decision carries it.
                            header: outbound_header.clone(),
                        });

                        // Store the result sender so we can signal when complete
                        let mut wakers = local_activity_wakers.lock().unwrap();
                        wakers.insert(cmd.activity_id.clone(), result_tx);
                    }

                    // Wait for the result to be sent by the executor
                    debug!(activity_id = %cmd.activity_id, "local activity recorded as pending, awaiting result");
                    match result_rx.await {
                        Ok(result) => return result,
                        Err(_) => {
                            return Err(WorkflowError::ActivityFailed(ActivityFailureInfo {
                                failure_type: ActivityFailureType::ExecutionFailed,
                                message: "Channel closed before result received".to_string(),
                                details: None,
                                retryable: false,
                            }))
                        }
                    }
                }
                WorkflowCommand::RequestCancelLocalActivity(cmd) => {
                    // Worker-local cancel of a local activity (Go's
                    // `RequestCancelLocalActivity` → `task.cancel()`). This is
                    // submitted synchronously via `submit_now` when the owning
                    // scope is cancelled, so it must complete on its first poll: it
                    // does only synchronous work below and returns `Ok`.
                    debug!(activity_id = %cmd.activity_id, "requesting local activity cancellation");
                    // Record the request so a still-pending submission (not yet
                    // handed to the executor) is completed as cancelled through the
                    // marker path when the decision loop drains it.
                    local_activity_cancel_requests
                        .lock()
                        .unwrap()
                        .insert(cmd.activity_id.clone());
                    // If the activity is already running, interrupt the attempt;
                    // its cancelled result then flows back through the normal
                    // oneshot → marker path. A sibling local activity cancelled by
                    // a scope cancel that fires between two completions hits this
                    // branch. (A cancel racing a cross-heartbeat carry-over instead
                    // falls to the pending path above, recording a cancelled marker
                    // and abandoning the prior task's running attempt.)
                    if let Some(token) = local_activity_cancel_tokens
                        .lock()
                        .unwrap()
                        .get(&cmd.activity_id)
                    {
                        token.cancel();
                    }
                    return Ok(Vec::new());
                }
                WorkflowCommand::RecordMarker(cmd) => {
                    debug!(marker_name = %cmd.marker_name, "recording marker");

                    let attrs = crabdance_proto::shared::RecordMarkerDecisionAttributes {
                        marker_name: cmd.marker_name.clone(),
                        details: Some(cmd.details),
                        header: cmd.header,
                    };

                    // Generate a deterministic marker ID from the marker name and a
                    // per-decision-task sequence counter. This is stable across replay,
                    // unlike a wall-clock timestamp.
                    let marker_id = format!(
                        "{}_{}",
                        cmd.marker_name,
                        marker_sequence.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    );

                    let decision = Box::new(
                        crabdance_workflow::state_machine::MarkerDecisionStateMachine::new(
                            marker_id.clone(),
                            attrs,
                        ),
                    );

                    let mut engine_lock = engine.lock().unwrap();
                    engine_lock.decisions_helper.add_decision(decision);
                    drop(engine_lock);

                    debug!(marker_id = %marker_id, "recorded marker");

                    // Return immediately since markers are synchronous
                    return Ok(Vec::new());
                }
                WorkflowCommand::UpsertSearchAttributes(cmd) => {
                    debug!("recording upsert search attributes");

                    let indexed_fields = cmd.search_attributes.into_iter().collect();

                    let attrs =
                        crabdance_proto::shared::UpsertWorkflowSearchAttributesDecisionAttributes {
                            search_attributes: Some(crabdance_proto::shared::SearchAttributes {
                                indexed_fields,
                            }),
                        };

                    let decision_id = format!(
                        "upsert_search_attributes_{}",
                        marker_sequence.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    );

                    let decision = Box::new(
                        crabdance_workflow::state_machine::UpsertSearchAttributesDecisionStateMachine::new(
                            decision_id,
                            attrs,
                        ),
                    );

                    let mut engine_lock = engine.lock().unwrap();
                    engine_lock.decisions_helper.add_decision(decision);
                    drop(engine_lock);

                    // Return immediately since this decision is synchronous.
                    return Ok(Vec::new());
                }
                _ => unimplemented!("Command not supported"),
            }
            std::future::pending().await
        })
    }
}

/// Workflow executor
pub struct WorkflowExecutor {
    registry: Arc<dyn Registry>,
    cache: Arc<WorkflowCache>,
    options: WorkerOptions,
    task_list: String,
    local_activity_queue: LocalActivityQueue,
    resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    data_converter: Arc<dyn DataConverter>,
    /// The domain this worker is registered under. Mirrors Go's `wth.domain`,
    /// which `createWorkflowContext` copies into `WorkflowInfo.Domain`.
    domain: String,
    /// Strict replay matching (Go's `isDecisionMatchEvent` `strictMode` flag):
    /// when set, engines built by this executor also compare payload-level
    /// decision/event fields at claim time. Defaults to `false` so live-worker
    /// behavior is unchanged; the offline replayer threads its strict-mode
    /// option through [`with_replay_strict_mode`].
    ///
    /// [`with_replay_strict_mode`]: WorkflowExecutor::with_replay_strict_mode
    replay_strict_mode: bool,
    /// In-flight local-activity result receivers carried across a heartbeated
    /// decision task, keyed by execution then by activity id (Go's laResultCh
    /// continuation via the worker-global laTunnel).
    ///
    /// When a decision task's deadline is reached with local activities still
    /// running (see [`RATIO_TO_FORCE_COMPLETE_DECISION_TASK`]), the task is
    /// force-completed with the markers recorded so far and the still-running
    /// activities' result receivers are stashed here. The follow-up (heartbeated)
    /// decision task re-attaches them instead of re-submitting the activities, so
    /// a single local activity may span several decision tasks without duplicate
    /// execution or a duplicate marker.
    ///
    /// The store is idle-TTL bounded and evicted alongside the sticky-cache entry,
    /// so a permanently-abandoned heartbeat (dropped follow-up task, workflow
    /// terminated elsewhere) cannot leak the entry or the local-activity tokio
    /// tasks its receivers keep alive (issue #135).
    live_local_activities: LiveLocalActivities,
    /// Workflow service handle used to fetch the full history when a sticky
    /// decision task arrives with only incremental history that the sticky cache
    /// cannot resume (a cache miss, issue #127, or a stale cache entry, issue
    /// #139). Mirrors Go's `resetHistory` fetching through the poller's
    /// `GetWorkflowExecutionHistory`. `None` in offline contexts (the replayer,
    /// most unit tests) where every task already carries full history, so no
    /// fetch is ever required.
    service: Option<Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>>,
}

/// Workflow execution state
pub struct WorkflowExecution {
    pub engine: Arc<Mutex<ReplayEngine>>,
    pub workflow_info: WorkflowInfo,
    /// The workflow's input, decoded once from the `WorkflowExecutionStarted`
    /// event when the execution was first built from full history. Cached so a
    /// later sticky decision task — whose incremental history slice has no
    /// started event — re-executes the workflow function with the same input
    /// instead of falling back to `None` (Go keeps the input on the cached
    /// `workflowExecutionContextImpl`).
    pub args: Option<Vec<u8>>,
    /// The propagation context extracted from the started event's `header`
    /// through the worker's configured `ContextPropagator`s when the execution
    /// was first built from full history. Cached so a later sticky decision
    /// task — whose incremental slice has no started event — re-seeds the
    /// workflow's propagation context identically (Go keeps the header on the
    /// cached `workflowExecutionContextImpl`).
    pub propagation_seed: crabdance_core::PropagationContext,
}

/// A decision that closes or restarts the workflow execution: after emitting
/// one, the cached engine must not be resumed by a later decision task. Mirrors
/// Go's terminal decision types (complete / fail / cancel / continue-as-new).
/// Whether `events` is a full history (begins at `WorkflowExecutionStarted`)
/// rather than an incremental sticky slice. Mirrors Go's `isFullHistory`
/// (`internal_task_handlers.go`), which inspects the first event's type. A full
/// history can be replayed against a fresh engine; an incremental slice can only
/// resume a cached engine (or must be replaced by a full-history fetch).
fn is_full_history(events: &[crabdance_proto::shared::HistoryEvent]) -> bool {
    matches!(
        events.first().map(|event| event.event_type),
        Some(crabdance_proto::shared::EventType::WorkflowExecutionStarted)
    )
}

/// Verify a decision task's history is well-formed before it is replayed,
/// mirroring the sanity checks in Go's `history` event handler
/// (`internal_task_handlers.go`):
///
/// * **Gap** — Cadence assigns gapless `event_id`s, so adjacent events must be
///   consecutive. A skip is Go's `missing history events`.
/// * **Missing started event** — a full (re)build from scratch (`require_started`)
///   must begin at `WorkflowExecutionStarted`; a sticky incremental slice
///   resuming a cached engine legitimately starts mid-history, so the check is
///   skipped there.
/// * **Truncation** — the stream must reach the decision task's
///   `started_event_id` target; ending early is Go's `premature end of stream`.
///   The caller passes `started_event_id <= 0` to disable this (query tasks, and
///   full-history refetches whose ids no longer relate to the task target).
///
/// An empty history has nothing to validate (a sticky query answered from cached
/// state), so it passes.
fn validate_history_integrity(
    events: &[crabdance_proto::shared::HistoryEvent],
    require_started: bool,
    started_event_id: i64,
) -> Result<(), crabdance_core::HistoryIntegrityError> {
    use crabdance_core::HistoryIntegrityError;
    use crabdance_proto::shared::EventType;

    let Some(first) = events.first() else {
        return Ok(());
    };

    if require_started && first.event_type != EventType::WorkflowExecutionStarted {
        return Err(HistoryIntegrityError::MissingStartedEvent);
    }

    // Events must be strictly consecutive by id (Go's per-event `nextEventID`
    // increment; a mismatch is a gap).
    let mut expected = first.event_id;
    for event in events {
        if event.event_id != expected {
            return Err(HistoryIntegrityError::MissingEvents {
                expected,
                received: event.event_id,
            });
        }
        expected += 1;
    }

    // `expected` is now one past the last processed id (Go's post-loop
    // `nextEventID`). A stream that never reached the started-event target was
    // truncated (Go's `verifyAllEventsProcessed`).
    if started_event_id > 0 && expected <= started_event_id {
        return Err(HistoryIntegrityError::Truncated {
            expected_last: started_event_id,
            last_seen: expected - 1,
        });
    }

    Ok(())
}

fn is_terminal_workflow_decision(decision: &Decision) -> bool {
    use crabdance_proto::shared::DecisionType;
    matches!(
        decision.decision_type,
        DecisionType::CompleteWorkflowExecution
            | DecisionType::FailWorkflowExecution
            | DecisionType::CancelWorkflowExecution
            | DecisionType::ContinueAsNewWorkflowExecution
    )
}

impl WorkflowExecutor {
    pub fn new(
        registry: Arc<dyn Registry>,
        cache: Arc<WorkflowCache>,
        options: WorkerOptions,
        task_list: String,
        local_activity_queue: LocalActivityQueue,
        resources: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Self {
        Self {
            registry,
            cache,
            options,
            task_list,
            local_activity_queue,
            resources,
            data_converter: Arc::new(JsonDataConverter),
            domain: String::new(),
            replay_strict_mode: false,
            live_local_activities: LiveLocalActivities::new(),
            service: None,
        }
    }

    /// Enable/disable strict replay matching (Go's `isDecisionMatchEvent`
    /// `strictMode` flag) on the engines this executor builds. Defaults to
    /// non-strict, matching the live worker; the offline replayer sets it from
    /// [`WorkflowReplayer::with_strict_mode`].
    ///
    /// [`WorkflowReplayer::with_strict_mode`]: crate::replayer::WorkflowReplayer::with_strict_mode
    pub fn with_replay_strict_mode(mut self, strict: bool) -> Self {
        self.replay_strict_mode = strict;
        self
    }

    /// Inject the workflow service used to fetch full history on a sticky cache
    /// miss / stale-cache rebuild (issues #127, #139). Without it, a task that
    /// arrives with only incremental history and no usable cached state cannot be
    /// rebuilt and the decision task fails rather than executing partial history.
    pub fn with_service(
        mut self,
        service: Arc<dyn WorkflowService<Error = TransportError> + Send + Sync>,
    ) -> Self {
        self.service = Some(service);
        self
    }

    /// Set the worker's configured domain. Threaded into every `WorkflowInfo`
    /// this executor builds so workflow code sees `workflow_info().domain`
    /// (Go's `wth.domain` copied into `WorkflowInfo.Domain`).
    pub fn with_domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = domain.into();
        self
    }

    /// Inject the worker's configured payload converter. Threaded into every
    /// `WorkflowContext` this executor builds so workflow code encodes/decodes
    /// through the seam rather than hardcoded JSON.
    pub fn with_data_converter(mut self, converter: Arc<dyn DataConverter>) -> Self {
        self.data_converter = converter;
        self
    }

    /// Build a fresh replay engine seeded with the configured converter, ready to
    /// fold a full history. The converter is retained across sticky decision
    /// tasks once the engine is cached, keeping replay decode symmetric with the
    /// encode side (#99/#105).
    fn new_engine(&self) -> Arc<Mutex<ReplayEngine>> {
        let mut engine = ReplayEngine::new();
        engine.set_converter(self.data_converter.clone());
        engine.set_replay_strict_mode(self.replay_strict_mode);
        Arc::new(Mutex::new(engine))
    }

    /// Fetch the complete workflow history from the server, paging through every
    /// `next_page_token`, and return the concatenated events. Mirrors Go's
    /// `resetHistory` + `historyIterator` machinery (`internal_task_handlers.go` /
    /// `internal_task_pollers.go`): when a sticky decision task carries only
    /// incremental history that the sticky cache cannot resume, the worker rebuilds
    /// from the beginning of history rather than executing the partial slice.
    async fn fetch_full_history(
        &self,
        workflow_id: &str,
        run_id: &str,
    ) -> Result<Vec<crabdance_proto::shared::HistoryEvent>, CadenceError> {
        let service = self.service.as_ref().ok_or_else(|| {
            CadenceError::Other(
                "sticky decision task requires a full-history fetch but no workflow service is \
                 configured on the executor"
                    .to_string(),
            )
        })?;

        let mut events = Vec::new();
        let mut next_page_token: Option<Vec<u8>> = None;
        loop {
            let response = service
                .get_workflow_execution_history(GetWorkflowExecutionHistoryRequest {
                    domain: self.domain.clone(),
                    execution: Some(crabdance_proto::shared::WorkflowExecution {
                        workflow_id: workflow_id.to_string(),
                        run_id: run_id.to_string(),
                    }),
                    // Let the server pick its default page size (Go leaves it unset).
                    page_size: 0,
                    next_page_token: next_page_token.take(),
                    wait_for_new_event: false,
                    history_event_filter_type: None,
                    skip_archival: false,
                    query_consistency_level: None,
                })
                .await
                .map_err(CadenceError::from)?;

            if let Some(history) = response.history {
                events.extend(history.events);
            }

            match response.next_page_token {
                Some(token) if !token.is_empty() => next_page_token = Some(token),
                _ => break,
            }
        }

        Ok(events)
    }

    /// Drive the workflow dispatcher to its all-blocked (or completed) state,
    /// enforcing the configured deadlock-detection timeout (Go's
    /// `deadlockDetector` raising `PotentialDeadlock`).
    ///
    /// The dispatcher pump is synchronous: it polls the workflow coroutines with
    /// a no-op waker and only returns once every task has either completed or
    /// yielded `Pending` on a workflow primitive (activity, timer, signal, …).
    /// Workflow code that busy-loops, or that blocks the pump thread on a
    /// non-workflow operation (a real blocking call / parked thread), never lets
    /// the pump return, so a same-task `tokio::time::timeout` around the poll
    /// loop could never fire. Running the pump on a dedicated detached OS thread
    /// lets the timeout observe the stall; on expiry the stuck thread is
    /// abandoned (it cannot be aborted, mirroring Go leaking the deadlocked
    /// goroutine) and the decision task is failed with
    /// [`CadenceError::PotentialDeadlock`]. A detached `std::thread` — not
    /// `tokio::task::spawn_blocking` — is essential: an abandoned blocking-pool
    /// task parked forever would block tokio runtime shutdown.
    ///
    /// Normally-blocking workflows are unaffected: yielding `Pending` on a
    /// workflow primitive settles the pump well within the budget.
    async fn drive_until_blocked(
        &self,
        dispatcher: &Arc<Mutex<WorkflowDispatcher>>,
        workflow_type: &str,
        workflow_id: &str,
        run_id: &str,
    ) -> Result<bool, CadenceError> {
        let timeout = self.options.deadlock_detection_timeout;

        // Detection disabled: drive the pump inline on the current task,
        // preserving the original behavior with no thread hop.
        if timeout.is_zero() {
            let mut disp = dispatcher.lock().unwrap();
            return disp
                .execute_until_all_blocked()
                .map_err(|e| CadenceError::Other(format!("Dispatcher error: {}", e)));
        }

        // Run the synchronous pump on a detached OS thread so the timeout below
        // can fire even when the pump never returns. Enter the current runtime
        // on that thread so any tokio primitive polled by workflow code still
        // finds its reactor. Panics are captured and re-raised on the caller so
        // the decision-task handler's catch_unwind sees them exactly as it did
        // when the pump ran inline.
        let disp = dispatcher.clone();
        let handle = tokio::runtime::Handle::current();
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name(format!("wf-pump-{}", workflow_id))
            .spawn(move || {
                let _guard = handle.enter();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut disp = disp.lock().unwrap();
                    disp.execute_until_all_blocked()
                }));
                // Receiver dropped (deadlock already reported): discard.
                let _ = tx.send(outcome);
            })
            .map_err(|e| {
                CadenceError::Other(format!("failed to spawn workflow pump thread: {}", e))
            })?;

        match tokio::time::timeout(timeout, rx).await {
            // Pump finished within the budget (completed or all-blocked).
            Ok(Ok(Ok(pump_result))) => {
                pump_result.map_err(|e| CadenceError::Other(format!("Dispatcher error: {}", e)))
            }
            // Pump panicked: re-raise on this task so the handler's
            // catch_unwind converts it exactly as before.
            Ok(Ok(Err(panic_payload))) => std::panic::resume_unwind(panic_payload),
            // Sender dropped without sending — should be unreachable.
            Ok(Err(_recv_error)) => Err(CadenceError::Other(
                "workflow pump thread terminated without reporting a result".to_string(),
            )),
            // Budget elapsed: the pump is stuck. Abandon the detached thread and
            // fail the decision task with a Go-style deadlock error.
            Err(_elapsed) => Err(CadenceError::PotentialDeadlock(format!(
                "potential deadlock detected: workflow task did not reach an all-blocked \
                 state within {:?} (workflow_type={}, workflow_id={}, run_id={})",
                timeout, workflow_type, workflow_id, run_id
            ))),
        }
    }

    /// Record a completed local activity on the engine and wake the workflow
    /// coroutine blocked on it: emit the local-activity marker decision (Go's
    /// `localActivityMarkerData`), cache the result so replay resolves it, and
    /// deliver the result to the waiting coroutine. Shared by the initial and
    /// heartbeated decision-task processing so markers are recorded identically
    /// regardless of which task an activity completes on.
    fn record_local_activity_result(
        &self,
        engine_arc: &Arc<Mutex<ReplayEngine>>,
        local_activity_wakers: &LocalActivityWakers,
        activity_id: &str,
        activity_type: &str,
        outcome: LocalActivityResult,
    ) -> Result<(), CadenceError> {
        use crabdance_workflow::local_activity::{
            encode_local_activity_marker, LocalActivityMarkerData,
        };

        // The real (zero-based) attempt the activity finished on and any
        // outstanding retry backoff, threaded from the retry executor so the
        // marker records the actual retry state (Go's `lar.task.attempt` /
        // `lar.backoff`), not hardcoded 0.
        let attempt = outcome.attempt;
        let backoff = outcome.backoff;
        let result = outcome.result;
        debug!(
            activity_id,
            attempt,
            result_size = result.as_ref().map(|r| r.len()).ok(),
            "local activity completed"
        );

        // Timestamp the marker from the workflow's deterministic clock (Go derives
        // `ReplayTime` from the workflow's replay time, not the wall clock), so a
        // recorded marker and its replay observe the same completion time.
        let replay_time = {
            let engine_lock = engine_arc.lock().unwrap();
            chrono::DateTime::from_timestamp_nanos(engine_lock.clock().now_nanos())
        };

        let marker_data = match &result {
            Ok(result_bytes) => LocalActivityMarkerData::success(
                activity_id.to_string(),
                activity_type.to_string(),
                result_bytes.clone(),
                replay_time,
                attempt,
            ),
            Err(err) => {
                // Encode the failure into the Go-scheme (errReason, errJson) pair so
                // the marker carries structured error details, mirroring Go's
                // `getErrorDetails` into `localActivityMarkerData.ErrReason`/`ErrJSON`
                // (issue #126). Replay reconstructs the typed error from this pair.
                let cadence_error = crate::error_encoding_bridge::activity_error_to_cadence(err);
                let (err_reason, err_details) =
                    crabdance_core::encode_error_details(&cadence_error).map_err(|e| {
                        CadenceError::Other(format!(
                            "failed to encode local activity error details: {e}"
                        ))
                    })?;
                // Go omits `ErrJSON` when empty (`omitempty`); keep parity by storing
                // `None` rather than an empty blob.
                let err_json = (!err_details.is_empty()).then_some(err_details);
                LocalActivityMarkerData::failure(
                    activity_id.to_string(),
                    activity_type.to_string(),
                    err_reason,
                    err_json,
                    replay_time,
                    attempt,
                    backoff,
                )
            }
        };

        // Encode and record the marker through the configured data converter
        // (Go-compatible framing from #51).
        let marker_details =
            encode_local_activity_marker(self.data_converter.as_ref(), &marker_data).map_err(
                |e| CadenceError::Other(format!("failed to encode local activity marker: {e}")),
            )?;
        let attrs = crabdance_proto::shared::RecordMarkerDecisionAttributes {
            marker_name: crabdance_workflow::local_activity::LOCAL_ACTIVITY_MARKER_NAME.to_string(),
            details: Some(marker_details),
            header: None,
        };

        // The activity_id is already deterministic and unique, so it alone yields a
        // stable, replay-safe marker ID (no wall-clock).
        let marker_id = format!("local_activity_{}", activity_id);
        let decision = Box::new(
            crabdance_workflow::state_machine::MarkerDecisionStateMachine::new(
                marker_id.clone(),
                attrs,
            ),
        );

        {
            let mut engine_lock = engine_arc.lock().unwrap();
            engine_lock.decisions_helper.add_decision(decision);
            // Store result in engine's local activity cache for the workflow to
            // retrieve on replay.
            engine_lock
                .local_activity_results
                .lock()
                .unwrap()
                .insert(activity_id.to_string(), marker_data);
        }
        debug!(marker_id = %marker_id, "recorded marker and cached result for local activity");

        // Signal the workflow coroutine that this local activity is complete.
        let waker = local_activity_wakers.lock().unwrap().remove(activity_id);
        if let Some(tx) = waker {
            let result_to_send = match result {
                Ok(bytes) => Ok(bytes),
                // A cancelled local activity resolves the workflow future to
                // `WorkflowError::Cancelled` (not a generic `ActivityFailed`): only
                // that satisfies `is_cancelled()`, so the workflow's `?` closes the
                // execution with `CancelWorkflowExecution`. This mirrors the replay
                // path (`marker_data_to_result` maps a `CanceledError` marker the
                // same way), keeping live and replay identical.
                Err(crate::registry::ActivityError::Cancelled { details }) => {
                    Err(WorkflowError::cancelled_with_details(details))
                }
                Err(err) => Err(WorkflowError::ActivityFailed(
                    activity_error_to_failure_info(&err),
                )),
            };
            let _ = tx.send(result_to_send);
            debug!(activity_id, "sent result to workflow");
        } else {
            warn!(activity_id, "no waker found for activity");
        }

        Ok(())
    }

    /// Execute a decision task, returning the decisions to send, the query
    /// results, and whether the worker is force-completing this task to
    /// heartbeat while local activities are still running
    /// (`force_create_new_decision_task`, Go's decision heartbeat). When that
    /// flag is set the decisions carry only the markers recorded so far; the
    /// still-running local activities continue on the follow-up decision task.
    pub async fn execute_decision_task(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<(Vec<Decision>, HashMap<String, WorkflowQueryResult>, bool), CadenceError> {
        let started_at = std::time::Instant::now();

        // A direct (legacy) query task arrives on the singular `query` field and is
        // processed here for convenience, but it is not a decision task: it emits no
        // decisions and never touches the sticky cache. Attribute it to its own
        // `cadence_query_task_*` series so it does not inflate decision-task
        // counters/latency (Go accounts for query-task processing separately). A
        // *consistent* query (the `queries` map) rides on a genuine decision task and
        // stays under the decision-task metrics.
        let is_query = task.query.is_some();
        let (started_metric, completed_metric, failed_metric, latency_metric) = if is_query {
            (
                crate::metrics::QUERY_TASK_STARTED,
                crate::metrics::QUERY_TASK_COMPLETED,
                crate::metrics::QUERY_TASK_FAILED,
                crate::metrics::QUERY_TASK_LATENCY,
            )
        } else {
            (
                crate::metrics::DECISION_TASK_STARTED,
                crate::metrics::DECISION_TASK_COMPLETED,
                crate::metrics::DECISION_TASK_FAILED,
                crate::metrics::DECISION_TASK_LATENCY,
            )
        };
        crate::metrics::incr(
            started_metric,
            crate::metrics::TAG_TASK_LIST,
            &self.task_list,
        );

        // Apply around-execution interceptors at the workflow (decision-task)
        // boundary. A veto in `before` fails the decision task without executing it;
        // `after` reports the wall-clock outcome. The chain wraps the worker-side
        // decision-task processing (not replayed user code), so wall-clock timing is
        // fine; a vetoing interceptor must not depend on workflow state.
        let interceptors = InterceptorChain::new(self.options.interceptors.clone());
        let result = if interceptors.is_empty() {
            self.execute_decision_task_inner(task).await
        } else {
            let workflow_type = task
                .workflow_type
                .as_ref()
                .map(|wt| wt.name.clone())
                .unwrap_or_default();
            let (workflow_id, run_id) = task
                .workflow_execution
                .as_ref()
                .map(|we| (we.workflow_id.clone(), we.run_id.clone()))
                .unwrap_or_default();
            let ictx = InterceptorContext {
                operation: Operation::Workflow,
                name: workflow_type,
                workflow_id,
                run_id,
                // The task starts by replaying whenever a previous decision task
                // exists; the fresh segment beyond it executes live.
                is_replaying: task.previous_started_event_id > 0,
                propagation: crabdance_core::PropagationContext::new(),
            };
            match interceptors.before(&ictx) {
                Ok(()) => {
                    let r = self.execute_decision_task_inner(task).await;
                    interceptors.after(
                        &ictx,
                        &Outcome {
                            duration: started_at.elapsed(),
                            success: r.is_ok(),
                        },
                    );
                    r
                }
                Err(veto) => Err(veto),
            }
        };

        // Emit a terminal metric + latency on every exit path — success or any of the
        // early `?` error returns (missing history/type, unknown workflow, replay or
        // dispatcher failures) — so the started/completed/failed series stays balanced.
        let terminal = if result.is_ok() {
            completed_metric
        } else {
            failed_metric
        };
        crate::metrics::incr(terminal, crate::metrics::TAG_TASK_LIST, &self.task_list);
        crate::metrics::record_latency(
            latency_metric,
            crate::metrics::TAG_TASK_LIST,
            &self.task_list,
            started_at.elapsed(),
        );

        result
    }

    /// Execute a direct (legacy) query task: rebuild workflow state from history
    /// (or the sticky cache) and evaluate the singular `query` on the task,
    /// returning the answer without emitting any decisions or mutating the sticky
    /// cache. Mirrors Go's query path in `internal_task_handlers.go`.
    ///
    /// The caller is expected to pass a task with `query` set; the direct-query
    /// short-circuit in [`Self::execute_decision_task`] guarantees the reserved
    /// `DIRECT_QUERY_RESULT_KEY` entry is present in the result map.
    pub async fn execute_query_task(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<WorkflowQueryResult, CadenceError> {
        let (_decisions, mut query_results, _force_new_task) =
            self.execute_decision_task(task).await?;
        query_results
            .remove(DIRECT_QUERY_RESULT_KEY)
            .ok_or_else(|| CadenceError::Other("query task produced no query result".to_string()))
    }

    async fn execute_decision_task_inner(
        &self,
        task: PollForDecisionTaskResponse,
    ) -> Result<(Vec<Decision>, HashMap<String, WorkflowQueryResult>, bool), CadenceError> {
        let history = task
            .history
            .ok_or_else(|| CadenceError::Other("No history in task".into()))?;
        let mut events = history.events;
        let workflow_type = task
            .workflow_type
            .ok_or_else(|| CadenceError::Other("No workflow type".into()))?
            .name;

        let workflow_id = task
            .workflow_execution
            .as_ref()
            .map(|x| x.workflow_id.clone())
            .unwrap_or_default();
        let run_id = task
            .workflow_execution
            .as_ref()
            .map(|x| x.run_id.clone())
            .unwrap_or_default();

        info!(
            workflow_id = %workflow_id,
            run_id = %run_id,
            "executing decision task"
        );

        let key = WorkflowExecutionKey {
            workflow_id: workflow_id.clone(),
            run_id: run_id.clone(),
        };

        // Whether this task carries a full history (starts at
        // WorkflowExecutionStarted) or only an incremental sticky slice, plus the
        // id of its first event — the inputs to Go's getOrCreateWorkflowContext /
        // ResetIfStale sticky-cache disposition below.
        let full_history = is_full_history(&events);
        let is_query = task.query.is_some();
        let first_event_id = events.first().map(|event| event.event_id).unwrap_or(0);

        // Decide how to obtain the engine that folds this task, mirroring Go's
        // getOrCreateWorkflowContext:
        // - a usable cached engine resumes the incremental slice (sticky hit);
        // - a stale cached entry (#139) — the slice does not resume at the cached
        //   boundary — is evicted and rebuilt from full history (Go's ResetIfStale);
        // - a cache miss on an incremental slice (#127) fetches full history and
        //   rebuilds against a fresh engine, instead of replaying partial history
        //   (which misexecutes and self-heals via a bogus nondeterminism failure).
        // On a sticky cache hit the incremental slice carries no
        // `WorkflowExecutionStarted` event, so `WorkflowInfo` and the workflow
        // args cannot be rebuilt from it. Capture the cached execution's info and
        // args here and reuse them below (Go reuses the cached
        // `workflowExecutionContextImpl.workflowInfo` across decision tasks);
        // `None` on the miss/stale/full-history rebuild paths, which reconstruct
        // both from the started event.
        let mut cached_state: Option<(
            WorkflowInfo,
            Option<Vec<u8>>,
            crabdance_core::PropagationContext,
        )> = None;
        // Whether we replaced the task's delivered history with a full-history
        // fetch (stale-cache rebuild / sticky miss). The truncation check applies
        // only to the *delivered* stream, not to a server-authoritative refetch,
        // whose event ids no longer relate to this task's `started_event_id`.
        let mut refetched = false;
        let (engine_arc, from_cache) = match self.cache.get(&key) {
            Some(cached) => {
                // A cached engine can only fold an incremental slice, and only when
                // that slice resumes exactly at the cached boundary (Go's
                // `history.Events[0].EventId == previousStartedEventID + 1`). Query
                // tasks never advance the boundary and use the cache as-is when it
                // exists (Go treats query + partial history as a hit without the
                // staleness check).
                let use_cache =
                    !full_history && (is_query || first_event_id == cached.last_event_id + 1);
                if use_cache {
                    let execution = cached.execution.lock().unwrap();
                    cached_state = Some((
                        execution.workflow_info.clone(),
                        execution.args.clone(),
                        execution.propagation_seed.clone(),
                    ));
                    (execution.engine.clone(), true)
                } else {
                    // Stale / unusable cached state (Go's ResetIfStale.clearState):
                    // discard the entry and any carried local-activity state — Go
                    // clears context state wholesale — and rebuild from full history.
                    warn!(
                        workflow_id = %workflow_id,
                        run_id = %run_id,
                        cached_boundary = cached.last_event_id,
                        task_first_event_id = first_event_id,
                        "sticky cache entry cannot resume this task; evicting and rebuilding \
                         from full history"
                    );
                    self.cache.remove(&key);
                    self.live_local_activities.remove(&key);
                    if !full_history {
                        events = self.fetch_full_history(&workflow_id, &run_id).await?;
                        refetched = true;
                    }
                    (self.new_engine(), false)
                }
            }
            None => {
                if !full_history {
                    // Sticky cache miss on an incremental slice: fetch full history
                    // and rebuild (Go's StickyCacheMiss -> resetHistory).
                    info!(
                        workflow_id = %workflow_id,
                        run_id = %run_id,
                        first_event_id,
                        "sticky cache miss on incremental history; fetching full history to rebuild"
                    );
                    events = self.fetch_full_history(&workflow_id, &run_id).await?;
                    refetched = true;
                }
                (self.new_engine(), false)
            }
        };

        debug!(
            from_cache,
            last_processed_event_id = engine_arc.lock().unwrap().last_processed_event_id,
            "engine state"
        );

        // Fail the decision task cleanly if the history is malformed, rather than
        // feeding a gapped/truncated stream into the replayer (Go's `history`
        // event-handler sanity checks). A fresh (re)build must begin at
        // `WorkflowExecutionStarted`; a sticky incremental slice legitimately
        // starts mid-history, so the started-event check is skipped when resuming
        // a cached engine. Match Go's sticky-cache asymmetry: a gap or missing
        // started event evicts the cached workflow (its state is now suspect),
        // while a premature end of stream keeps it (the state built so far is
        // valid, the stream was merely truncated).
        // Truncation is meaningful only for the stream the server delivered in
        // this task; a full-history refetch is authoritative and complete, and
        // its event ids no longer relate to this task's `started_event_id`.
        let truncation_target = if is_query || refetched {
            0
        } else {
            task.started_event_id
        };
        if let Err(integrity) = validate_history_integrity(&events, !from_cache, truncation_target)
        {
            match integrity {
                crabdance_core::HistoryIntegrityError::Truncated { .. } => {}
                crabdance_core::HistoryIntegrityError::MissingEvents { .. }
                | crabdance_core::HistoryIntegrityError::MissingStartedEvent => {
                    self.cache.remove(&key);
                    self.live_local_activities.remove(&key);
                }
            }
            warn!(
                workflow_id = %workflow_id,
                run_id = %run_id,
                error = %integrity,
                "history integrity check failed; failing the decision task"
            );
            return Err(integrity.into());
        }

        {
            let mut engine = engine_arc.lock().unwrap();
            engine.replay_history(&events)?;
            debug!(
                last_processed_event_id = engine.last_processed_event_id,
                "after replay"
            );
        }

        // Position the engine's deterministic clock at the start of this decision
        // task: the replay boundary comes from `previous_started_event_id` (events at
        // or before it are replay, later ones are the live segment — Go's
        // `IsReplayEvent`), and workflow time starts at the first
        // `DecisionTaskStarted` boundary, advancing as execution consumes history.
        let (workflow_start_time_nanos, current_time_nanos) = {
            let mut engine = engine_arc.lock().unwrap();
            let workflow_start_time_nanos = engine.get_workflow_start_time_nanos();
            let fallback_time_nanos = workflow_start_time_nanos
                .or(task.started_timestamp)
                .unwrap_or(0);
            engine.prepare_decision_task(task.previous_started_event_id, fallback_time_nanos);
            (workflow_start_time_nanos, engine.clock().now_nanos())
        };

        // Convert start time to DateTime for WorkflowInfo
        let start_time = if let Some(start_nanos) = workflow_start_time_nanos {
            chrono::DateTime::from_timestamp(
                start_nanos / 1_000_000_000,
                (start_nanos % 1_000_000_000) as u32,
            )
            .unwrap_or_else(chrono::Utc::now)
        } else {
            // Fallback to current time if no start time found
            chrono::DateTime::from_timestamp(
                current_time_nanos / 1_000_000_000,
                (current_time_nanos % 1_000_000_000) as u32,
            )
            .unwrap_or_else(chrono::Utc::now)
        };

        // Carry the run's identity forward from the `WorkflowExecutionStarted`
        // event so the workflow info mirrors Go's `workflowInfo` (populated in
        // `createWorkflowContext`). The worker replays the full history against a
        // fresh engine every decision task, so `events.first()` is the started
        // event; when it is somehow absent we retain conservative defaults.
        // Empty memo / search-attribute maps normalize to `None` so nothing
        // spurious is emitted; continue-as-new inherits memo/search-attributes
        // when its options omit them.
        let started_attrs = match events.first().and_then(|event| event.attributes.as_ref()) {
            Some(
                crabdance_proto::shared::EventAttributes::WorkflowExecutionStartedEventAttributes(
                    attrs,
                ),
            ) => Some(attrs.as_ref()),
            _ => None,
        };

        let started_memo = started_attrs.and_then(|attrs| {
            attrs
                .memo
                .as_ref()
                .map(|memo| memo.fields.clone())
                .filter(|fields| !fields.is_empty())
        });
        let started_search_attributes = started_attrs.and_then(|attrs| {
            attrs
                .search_attributes
                .as_ref()
                .map(|sa| sa.indexed_fields.clone())
                .filter(|fields| !fields.is_empty())
        });

        // Go takes these straight from the started event's getters, which yield
        // 0 / "" / nil when the field is unset; a non-positive timeout maps to a
        // zero `Duration`. When the started event is missing entirely we keep the
        // historical fallback values.
        let execution_start_to_close_timeout = started_attrs
            .map(|attrs| {
                Duration::from_secs(attrs.execution_start_to_close_timeout_seconds.max(0) as u64)
            })
            .unwrap_or_else(|| Duration::from_secs(3600));
        let task_start_to_close_timeout = started_attrs
            .map(|attrs| {
                Duration::from_secs(attrs.task_start_to_close_timeout_seconds.max(0) as u64)
            })
            .unwrap_or_else(|| Duration::from_secs(10));
        let attempt = started_attrs.map(|attrs| attrs.attempt).unwrap_or(1);
        let continued_execution_run_id =
            started_attrs.and_then(|attrs| attrs.continued_execution_run_id.clone());
        // Mirror Go's `createWorkflowContext`, which sets `CronSchedule` from
        // `attributes.CronSchedule`. The started-event mirror already exposes it as
        // `Option<String>`, so a cron workflow reading `workflow_info().cron_schedule`
        // sees the configured schedule instead of a hardcoded `None`.
        let cron_schedule = started_attrs.and_then(|attrs| attrs.cron_schedule.clone());
        // Mirror Go's `createWorkflowContext`: `OriginalRunId`,
        // `ParentWorkflowDomain`, and `RetryPolicy` come straight off the started
        // event, while `Domain` is the worker's configured domain (`wth.domain`).
        let original_run_id =
            started_attrs.and_then(|attrs| attrs.original_execution_run_id.clone());
        let parent_workflow_domain =
            started_attrs.and_then(|attrs| attrs.parent_workflow_domain.clone());
        let retry_policy = started_attrs
            .and_then(|attrs| attrs.retry_policy.as_ref())
            .map(convert_retry_policy_from_wire);
        let parent_workflow_execution = started_attrs.and_then(|attrs| {
            attrs
                .parent_workflow_execution
                .as_ref()
                .map(|exec| crabdance_core::WorkflowExecution {
                    workflow_id: exec.workflow_id.clone(),
                    run_id: exec.run_id.clone(),
                })
        });
        // `first_execution_run_id` and `last_completion_result` ride on the started
        // event just like `original_run_id`; Go reads them from the same attributes
        // (`lastCompletionResult` feeds cron workflows the prior run's output).
        let first_execution_run_id =
            started_attrs.and_then(|attrs| attrs.first_execution_run_id.clone());
        let last_completion_result =
            started_attrs.and_then(|attrs| attrs.last_completion_result.clone());
        // Go's `WorkflowInfo.BinaryChecksum` is the identifier of the worker code
        // that made the last completed decision (auto-reset feature). Mirror it by
        // taking the checksum off the most recent `DecisionTaskCompleted` event in
        // the replayed history; when none has completed yet, fall back to an
        // explicitly configured checksum (`worker::set_binary_checksum`). Go also
        // falls back to the *computed* local checksum (`getBinaryChecksum()`), but we
        // deliberately do not md5-hash the executable on this hot decision path — see
        // the field doc on `WorkflowInfo::binary_checksum`.
        let binary_checksum = events
            .iter()
            .rev()
            .find_map(|event| match event.attributes.as_ref() {
                Some(
                    crabdance_proto::shared::EventAttributes::DecisionTaskCompletedEventAttributes(
                        attrs,
                    ),
                ) if !attrs.binary_checksum.is_empty() => Some(attrs.binary_checksum.clone()),
                _ => None,
            })
            .or_else(crate::config::binary_checksum_override);
        // Per-decision-task stats. Go refreshes these on every `ProcessWorkflowTask`:
        // `DecisionStartedEventID` is the current task's started event id,
        // `HistoryBytesServer`/`HistoryCount` come off the poll response
        // (`HistoryCount == NextEventID - 1`).
        let decision_started_event_id = task.started_event_id;
        let history_bytes_server = task.total_history_bytes;
        let history_count = task.next_event_id.saturating_sub(1);

        let workflow_info = if let Some((cached_info, _, _)) = cached_state.as_ref() {
            // Sticky cache hit: reuse the cached `WorkflowInfo` wholesale rather
            // than rebuilding it from the incremental slice (which has no
            // `WorkflowExecutionStarted`, so every started-event field above fell
            // back to a default). Go reuses the cached
            // `workflowExecutionContextImpl.workflowInfo`, refreshing only the
            // per-task fields on each `ProcessWorkflowTask`: `HistoryBytesServer`,
            // `HistoryCount`, `DecisionStartedEventID`, and `BinaryChecksum`.
            let mut info = cached_info.clone();
            info.decision_started_event_id = decision_started_event_id;
            info.history_bytes_server = history_bytes_server;
            info.history_count = history_count;
            // Keep the cached checksum unless this slice carries a newer
            // `DecisionTaskCompleted` checksum (or a configured override); the
            // `binary_checksum` computed above already encodes that precedence.
            if let Some(checksum) = binary_checksum {
                info.binary_checksum = Some(checksum);
            }
            info
        } else {
            WorkflowInfo {
                workflow_execution: crabdance_core::WorkflowExecution {
                    workflow_id: workflow_id.clone(),
                    run_id: run_id.clone(),
                },
                workflow_type: crabdance_core::WorkflowType {
                    name: workflow_type.clone(),
                },
                task_list: self.task_list.clone(),
                start_time,
                execution_start_to_close_timeout,
                task_start_to_close_timeout,
                attempt,
                continued_execution_run_id,
                parent_workflow_execution,
                cron_schedule,
                memo: started_memo,
                search_attributes: started_search_attributes,
                domain: self.domain.clone(),
                original_run_id,
                parent_workflow_domain,
                retry_policy,
                first_execution_run_id,
                binary_checksum,
                decision_started_event_id,
                history_bytes_server,
                history_count,
                total_history_bytes: 0,
                last_completion_result,
            }
        };

        // Create sink with workflow_info. The propagation context is shared with the
        // WorkflowContext below so the sink injects the live context into outbound
        // activity / child-workflow headers.
        //
        // Seed it from the started event's `header` through the worker's configured
        // propagators (Go's `rootCtx` header extraction in `getWorkflowContext` /
        // `processors` in `internal_task_handlers.go`): a traceparent set at
        // StartWorkflow flows into the workflow's propagation context automatically.
        // On a sticky hit the incremental slice has no started event, so reuse the
        // seed cached when the execution was first built from full history. The
        // seed is deterministic (history-derived), so re-seeding on every task
        // keeps replay and live execution identical.
        let pending_local_activity_submissions = Arc::new(Mutex::new(Vec::new()));
        let local_activity_wakers = Arc::new(Mutex::new(HashMap::new()));
        let local_activity_cancel_requests: LocalActivityCancelRequests =
            Arc::new(Mutex::new(HashSet::new()));
        let local_activity_cancel_tokens: LocalActivityCancelTokens =
            Arc::new(Mutex::new(HashMap::new()));
        let propagation_seed = if let Some((_, _, cached_seed)) = cached_state.as_ref() {
            cached_seed.clone()
        } else {
            crate::interceptor::extract_propagation(
                &started_attrs.and_then(|attrs| attrs.header.clone()),
                &self.options.context_propagators,
            )
        };
        let propagation = Arc::new(Mutex::new(propagation_seed.clone()));
        let sink = Arc::new(ReplayCommandSink {
            engine: engine_arc.clone(),
            default_task_list: self.task_list.clone(),
            local_activity_queue: self.local_activity_queue.clone(),
            workflow_info: workflow_info.clone(),
            pending_local_activity_submissions: pending_local_activity_submissions.clone(),
            local_activity_wakers: local_activity_wakers.clone(),
            local_activity_cancel_requests: local_activity_cancel_requests.clone(),
            local_activity_cancel_tokens: local_activity_cancel_tokens.clone(),
            marker_sequence: Arc::new(AtomicU64::new(0)),
            propagation: propagation.clone(),
            propagators: self.options.context_propagators.clone(),
        });

        // Seed the context from the replay engine in one handoff: the engine produces
        // a ReplayState (its caches + the shared deterministic clock), the context
        // consumes it. No per-call-site cache repackaging or replay-flag setters.
        let replay_state = {
            let engine = engine_arc.lock().unwrap();
            engine.to_replay_state()
        };

        let context = WorkflowContext::with_replay_state(
            workflow_info.clone(),
            sink,
            replay_state,
            self.resources.clone(),
        )
        .with_converter(self.data_converter.clone())
        // Share the same propagation context the sink injects from, so when workflow
        // code (or an interceptor) seeds trace context / baggage it flows onto the
        // wire for downstream activities and child workflows.
        .with_shared_propagation(propagation.clone());

        // Seeding from sources outside the recorded history.
        context.set_logging_enabled_in_replay(self.options.enable_logging_in_replay);
        let query_handlers_arc = context.query_handlers_handle();

        // History-size accounting for this decision task. The server-tracked byte
        // figure is not surfaced on the poll path, so total bytes is a best-effort
        // serialized size.
        let history_bytes = serde_json::to_vec(&events).map(|b| b.len()).unwrap_or(0);
        context.set_history_size(events.len() as u64, history_bytes as u64);

        // Find workflow
        let workflow = self
            .registry
            .get_workflow(&workflow_type)
            .ok_or_else(|| CadenceError::Other(format!("Workflow not found: {}", workflow_type)))?;

        // Determine the workflow input. On a sticky cache hit the incremental
        // slice has no `WorkflowExecutionStarted`, so reuse the args cached when
        // the execution was first built from full history (Go re-runs the workflow
        // function with the same input each decision task); otherwise decode them
        // from the started event.
        let args = if let Some((_, cached_args, _)) = cached_state.as_ref() {
            // Re-seed the cron previous-run result the same way the full-history
            // path does, from the cached `WorkflowInfo`.
            context.set_last_completion_result(workflow_info.last_completion_result.clone());
            cached_args.clone()
        } else if let Some(first_event) = events.first() {
            if let Some(
                crabdance_proto::shared::EventAttributes::WorkflowExecutionStartedEventAttributes(
                    attrs,
                ),
            ) = &first_event.attributes
            {
                debug!(input_len = attrs.input.len(), "workflow started event");
                // Seed the cron previous-run result, if present.
                context.set_last_completion_result(attrs.last_completion_result.clone());
                if attrs.input.is_empty() {
                    None
                } else {
                    Some(attrs.input.clone())
                }
            } else {
                warn!(
                    event_type = ?first_event.event_type,
                    "first event is not WorkflowExecutionStarted"
                );
                None
            }
        } else {
            warn!("no events in history");
            None
        };

        let workflow_future = workflow.execute(context.clone(), args.clone());

        // Create dispatcher for managing spawned tasks
        let dispatcher = Arc::new(Mutex::new(WorkflowDispatcher::new()));
        context.set_dispatcher(dispatcher.clone());

        // Create root workflow task
        let root_task = WorkflowTask::new(0, "root".to_string(), workflow_future);

        // Add root task to dispatcher
        {
            let mut disp = dispatcher.lock().unwrap();
            disp.spawn_task(root_task);
        }

        info!("starting workflow execution polling loop");

        // Force-complete deadline: when local activities are still running as the
        // decision task approaches its start-to-close timeout, we force-complete
        // it with the markers recorded so far and continue on a follow-up
        // (heartbeated) decision task — mirroring Go's decision heartbeat driven
        // by `ratioToForceCompleteDecisionTaskComplete`. The deadline is measured
        // from the start of processing this task; a zero decision timeout disables
        // heartbeating (the loop then simply awaits every local activity).
        let heartbeat_deadline = if task_start_to_close_timeout.is_zero() {
            None
        } else {
            Some(
                tokio::time::Instant::now()
                    + task_start_to_close_timeout.mul_f64(RATIO_TO_FORCE_COMPLETE_DECISION_TASK),
            )
        };

        // Result receivers for local activities running under this decision task,
        // keyed by activity id (value also carries the activity type needed to
        // record the marker on completion).
        let mut outstanding: HashMap<String, (String, oneshot::Receiver<LocalActivityResult>)> =
            HashMap::new();
        // Receivers for activities that were still running when a previous decision
        // task heartbeated. The workflow re-schedules them deterministically on
        // this follow-up task; each is re-attached to its still-running execution
        // instead of being resubmitted (Go's laResultCh continuation), so a single
        // activity may span several decision tasks without a duplicate run or
        // marker.
        let mut carried: HashMap<String, oneshot::Receiver<LocalActivityResult>> =
            self.live_local_activities.take(&key);
        let mut force_create_new_decision_task = false;

        // The workflow-cancel gate shared with the root scope. When a
        // `WorkflowExecutionCancelRequested` was folded from history, the
        // cancellation is delivered at the quiesce point below (once nothing
        // recorded is left to consume), reproducing its history-ordered position.
        let cancel_gate = { engine_arc.lock().unwrap().cancel_gate() };

        // Main execution loop - drive the workflow, run its local activities, and
        // heartbeat the decision task when they outlive its deadline.
        loop {
            // Execute dispatcher until all tasks blocked, enforcing the
            // deadlock-detection timeout (Go's deadlockDetector). A workflow
            // that busy-loops or blocks the executor on a non-workflow
            // operation never reaches the all-blocked state; on timeout this
            // evicts the corrupted sticky entry and fails the decision task.
            let all_done = match self
                .drive_until_blocked(&dispatcher, &workflow_type, &workflow_id, &run_id)
                .await
            {
                Ok(all_done) => all_done,
                Err(e) => {
                    self.cache.remove(&key);
                    self.live_local_activities.remove(&key);
                    return Err(e);
                }
            };

            // Check if root task (workflow) completed
            if all_done {
                info!("workflow completed");
                let mut engine = engine_arc.lock().unwrap();

                // Get result from root task
                let disp = dispatcher.lock().unwrap();
                if let Some(result_any) = disp.get_task_result(0) {
                    // Downcast to Result<Vec<u8>, DefaultWorkflowError>
                    if let Ok(result) =
                        result_any.downcast::<Result<Vec<u8>, DefaultWorkflowError>>()
                    {
                        match *result {
                            Ok(output) => {
                                info!("workflow completed successfully");
                                engine.decisions_helper.complete_workflow_execution(output);
                            }
                            // A terminal error whose type `is_cancelled()` closes the
                            // workflow with `CancelWorkflowExecution` (Go's close-decision
                            // selection in `completeWorkflow`), not `FailWorkflowExecution`.
                            // This is the history-ordered outcome of a cancelled root scope
                            // (delivered `WorkflowExecutionCancelRequested`) or a workflow
                            // that returns a cancelled error itself. No panic metric.
                            Err(e) if e.is_cancelled() => {
                                info!("workflow cancelled");
                                let details = match e {
                                    WorkflowError::Cancelled { details } => details,
                                    _ => None,
                                };
                                engine.decisions_helper.cancel_workflow_execution(details);
                            }
                            Err(e) => {
                                error!(error = %e, "workflow failed");
                                // Only count true panics here; a normal Err return is a
                                // workflow failure, not a panic.
                                if matches!(e, WorkflowError::Panic(_)) {
                                    crate::metrics::incr(
                                        crate::metrics::WORKFLOW_PANIC,
                                        crate::metrics::TAG_TASK_LIST,
                                        &self.task_list,
                                    );
                                }
                                // Encode the terminal error into the Go-compatible
                                // (reason, details) pair so peers reconstruct the
                                // right typed error from this FailWorkflowExecution.
                                let (reason, details) =
                                    crate::error_encoding_bridge::workflow_failure_reason_details(
                                        &e,
                                    );
                                engine
                                    .decisions_helper
                                    .fail_workflow_execution(reason, details);
                            }
                        }
                    } else {
                        error!("failed to downcast workflow result");
                        let (reason, details) =
                            crate::error_encoding_bridge::workflow_failure_reason_details(
                                &WorkflowError::message("Type error"),
                            );
                        engine
                            .decisions_helper
                            .fail_workflow_execution(reason, details);
                    }
                } else {
                    error!("root task result not found");
                    let (reason, details) =
                        crate::error_encoding_bridge::workflow_failure_reason_details(
                            &WorkflowError::message("Missing result"),
                        );
                    engine
                        .decisions_helper
                        .fail_workflow_execution(reason, details);
                }
                break; // Exit loop - workflow is done
            }

            if cancel_gate.pending_delivery() {
                // Deliver the workflow-level cancellation at the quiesce point: cancels
                // the root scope (emitting cancel decisions for in-flight operations in
                // creation order), releases results held back behind the cancel event,
                // and wakes parked waiters. Re-arm every task so pull-gated futures
                // (disconnected scopes, gated recorded results) are re-polled.
                //
                // `deliver_cancellation` submits commands through the sink, which locks
                // the engine — no engine lock is held here. `pending_delivery()` goes
                // false after delivery, so this fires at most once per task.
                context.deliver_cancellation();
                // The quiesce point is the live segment: all recorded history for this
                // task has been consumed (nothing progressed above), so any operation
                // scheduled as a consequence of the delivered cancellation — e.g.
                // compensation in a disconnected scope — is genuinely new work, not
                // replay. Flip the clock to live so those decisions are not mis-flagged
                // as replay divergences ("extra replay decision"). During a full-history
                // replay the clock is already live here (the recorded terminal events
                // advanced it), so this is a no-op in that path.
                engine_arc.lock().unwrap().clock().set_replay(false);
                dispatcher.lock().unwrap().rearm_all();
                continue;
            }

            debug!("all tasks blocked");

            // Submit any newly-scheduled local activities. A still-running activity
            // carried across a heartbeat is re-attached to its existing execution
            // rather than resubmitted, so it is never run twice.
            let pending_submissions = {
                let mut pending = pending_local_activity_submissions.lock().unwrap();
                std::mem::take(&mut *pending)
            };
            for submission in pending_submissions {
                use crate::local_activity_queue::LocalActivityTask;

                let activity_id = submission.activity_id.clone();
                let activity_type = submission.activity_type.clone();

                // Cancel-before-dispatch: the owning scope was cancelled before
                // this local activity reached the executor (the common case, since
                // workflow-level cancellation is delivered at the quiesce point
                // just above, before this drain). Complete it as cancelled through
                // the normal completion path — Go records a `CanceledError` marker
                // for the cancelled attempt — rather than running it. A carried
                // (cross-heartbeat) still-running attempt takes this path too: its
                // cancelled marker is recorded now and the prior task's running
                // attempt is left to wind down when its (dropped) receiver closes.
                if local_activity_cancel_requests
                    .lock()
                    .unwrap()
                    .contains(&activity_id)
                {
                    debug!(activity_id = %activity_id, "local activity cancelled before dispatch; recording cancelled result");
                    let (result_tx, result_rx) = oneshot::channel();
                    // Route through the same oneshot the executor would use, so the
                    // marker recording + workflow wake happens uniformly below.
                    let _ = result_tx.send(LocalActivityResult {
                        result: Err(crate::registry::ActivityError::cancelled()),
                        attempt: 0,
                        backoff: None,
                    });
                    // Drop any carried receiver so the abandoned attempt's later
                    // result is discarded (the cancelled marker is authoritative).
                    carried.remove(&activity_id);
                    outstanding.insert(activity_id, (activity_type, result_rx));
                    continue;
                }

                let result_rx = if let Some(rx) = carried.remove(&activity_id) {
                    debug!(activity_id = %activity_id, "re-attaching local activity carried across heartbeat");
                    rx
                } else {
                    debug!(activity_id = %activity_id, "submitting local activity");
                    let (result_tx, result_rx) = oneshot::channel();
                    // Register a cancellation latch reachable from the sink so a
                    // `RequestCancelLocalActivity` that arrives after dispatch (e.g.
                    // a scope cancel between two sibling completions) can interrupt
                    // this running attempt.
                    let cancel = LocalActivityCancellation::new();
                    local_activity_cancel_tokens
                        .lock()
                        .unwrap()
                        .insert(activity_id.clone(), cancel.clone());
                    let task = LocalActivityTask {
                        activity_id: activity_id.clone(),
                        activity_type: activity_type.clone(),
                        args: submission.args,
                        options: submission.options,
                        workflow_info: workflow_info.clone(),
                        header: submission.header,
                        attempt: 0,
                        scheduled_time: std::time::SystemTime::now(),
                        cancel,
                        result_sender: result_tx,
                    };
                    if self.local_activity_queue.send(task).is_err() {
                        error!(activity_id = %activity_id, "failed to submit local activity task");
                        local_activity_cancel_tokens
                            .lock()
                            .unwrap()
                            .remove(&activity_id);
                        continue;
                    }
                    result_rx
                };

                outstanding.insert(activity_id, (activity_type, result_rx));
            }

            if outstanding.is_empty() {
                // No local activities in flight: the workflow is genuinely blocked
                // on external events (regular activities / timers / signals).
                debug!("no local activities in flight, workflow blocked on external events");
                break;
            }

            // Wait for the next local-activity result, or force-complete the
            // decision task if its deadline arrives first while activities are
            // still running (Go's decision heartbeat). The result branch is
            // biased so any already-ready result is delivered before the deadline
            // is considered.
            let completed = tokio::select! {
                biased;
                completed = futures::future::poll_fn(|cx| {
                    for (id, (_ty, rx)) in outstanding.iter_mut() {
                        if let Poll::Ready(res) = Pin::new(rx).poll(cx) {
                            return Poll::Ready((id.clone(), res));
                        }
                    }
                    Poll::Pending
                }) => Some(completed),
                _ = async {
                    match heartbeat_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => None,
            };

            match completed {
                Some((activity_id, Ok(outcome))) => {
                    let (activity_type, _rx) = outstanding
                        .remove(&activity_id)
                        .expect("completed local activity must be tracked as outstanding");
                    // This attempt is finished (possibly with a cancelled result);
                    // drop its cancellation latch so a late cancel request is a
                    // harmless no-op.
                    local_activity_cancel_tokens
                        .lock()
                        .unwrap()
                        .remove(&activity_id);
                    // Record the marker (in program order — this activity's marker
                    // is appended now) and wake the workflow coroutine.
                    self.record_local_activity_result(
                        &engine_arc,
                        &local_activity_wakers,
                        &activity_id,
                        &activity_type,
                        outcome,
                    )?;
                    // Re-drive: the workflow may now schedule further activities.
                    continue;
                }
                Some((activity_id, Err(recv_err))) => {
                    // The executor dropped the result sender without delivering a
                    // result (e.g. worker shutdown). Stop tracking this activity;
                    // the workflow coroutine stays blocked on it.
                    error!(
                        activity_id = %activity_id,
                        error = %recv_err,
                        "local activity result channel closed"
                    );
                    outstanding.remove(&activity_id);
                    if outstanding.is_empty() {
                        break;
                    }
                    continue;
                }
                None => {
                    // Deadline reached with local activities still running: force
                    // a heartbeat. The markers for activities completed so far are
                    // already recorded in the engine and returned below; the
                    // still-running activities are carried to the follow-up decision
                    // task so they continue instead of being resubmitted.
                    info!(
                        outstanding = outstanding.len(),
                        "decision task deadline reached with local activities still running; \
                         force-completing to heartbeat"
                    );
                    let carry: HashMap<String, oneshot::Receiver<LocalActivityResult>> =
                        outstanding
                            .drain()
                            .map(|(id, (_ty, rx))| (id, rx))
                            .collect();
                    self.live_local_activities.store(key.clone(), carry);
                    force_create_new_decision_task = true;
                    break;
                }
            }
        }

        // Handle Query
        let mut query_results = HashMap::new();

        // Direct (legacy) query task: the server polled with the singular `query`
        // field set (Go's `task.Query != nil`). Evaluate the single query against
        // the replayed state and return immediately WITHOUT emitting decisions or
        // mutating the sticky cache — matching Go's query path in
        // `internal_task_handlers.go`, which builds a `RespondQueryTaskCompleted`
        // request and never touches sticky state for query tasks. The single
        // answer is surfaced under [`DIRECT_QUERY_RESULT_KEY`] for
        // [`WorkflowExecutor::execute_query_task`] to unwrap.
        if let Some(query) = &task.query {
            let handlers = query_handlers_arc.lock().unwrap();
            let answer = evaluate_query(&handlers, query);
            drop(handlers);
            query_results.insert(DIRECT_QUERY_RESULT_KEY.to_string(), answer);
            return Ok((Vec::new(), query_results, false));
        }

        if let Some(queries) = &task.queries {
            let handlers = query_handlers_arc.lock().unwrap();
            for (id, query) in queries {
                query_results.insert(id.clone(), evaluate_query(&handlers, query));
            }
        }

        // Save to cache
        let execution = WorkflowExecution {
            engine: engine_arc.clone(),
            workflow_info,
            // Persist the input so a later sticky decision task (whose incremental
            // slice lacks the started event) re-executes with the same args.
            args,
            // Persist the started-event propagation seed for the same reason: the
            // sticky slice cannot re-derive it.
            propagation_seed,
        };

        // Stamp the cached entry with the boundary the next sticky decision task
        // resumes after: the id of the last `DecisionTaskStarted` this engine
        // actually folded (Go's `previousStartedEventID`), not `events.last()`.
        // The two coincide for a normal task whose history ends at its started
        // event, but a batch carrying events past the started decision (e.g.
        // buffered signals) must not advance the boundary past it.
        let last_event_id = engine_arc.lock().unwrap().last_decision_started_event_id();

        let cached = CachedWorkflow {
            execution: Arc::new(Mutex::new(execution)),
            last_event_id,
        };

        // Defer the sticky-cache disposition until the decisions for this task
        // are known: a terminal decision (complete/fail/cancel/continue-as-new)
        // or a nondeterminism failure must EVICT the entry so a retried task
        // replays the full history against a fresh engine, while an ongoing
        // workflow re-caches its engine for the next sticky decision task.
        let mut engine = engine_arc.lock().unwrap();

        // Non-determinism checks for the replayed segment, all grounded in the
        // pre-initiated state machines built from history:
        // - mismatch: a decision claimed a machine under its deterministic id
        //   but with different attributes than the recorded event (captured at
        //   the claim point);
        // - extra: a decision emitted while the clock still said "replaying"
        //   with no machine to absorb it;
        // - missing: a machine from replayed history no code path claimed by
        //   task end (every task re-runs the workflow from the start, so a
        //   deterministic re-execution re-claims all of them; in-flight
        //   decisions are claimed when their duplicate is suppressed).
        let divergent = std::mem::take(&mut engine.replay_divergent_decisions);
        let mismatches = engine.take_replay_attribute_mismatches();
        let unclaimed = engine.unclaimed_replay_events();
        let mut failed_as_non_deterministic = false;
        if !(divergent.is_empty() && mismatches.is_empty() && unclaimed.is_empty()) {
            let replay_context = ReplayContext::new(
                &workflow_type,
                &workflow_id,
                &run_id,
                &self.task_list,
                &self.domain,
            );

            // Report the most precise divergence first: a mismatch pins the
            // exact decision-event pair, an extra decision pins the emit
            // point, an unclaimed machine only says something recorded never
            // re-ran. The verdicts come straight from the claim-based pass —
            // its matching rules are `replay_verifier::is_decision_match_event`,
            // applied at claim time — so no positional re-walk is needed here.
            let non_deterministic_error = if let Some((event, decision)) = mismatches.first() {
                mismatch_error(&replay_context, event, decision)
            } else if let Some(decision) = divergent.first() {
                extra_decision_error(&replay_context, decision)
            } else {
                // The outer guard plus the two arms above leave `unclaimed`
                // non-empty here.
                missing_decision_error(
                    &replay_context,
                    unclaimed.first().expect("unclaimed is non-empty"),
                )
            };

            error!(
                workflow_id = %workflow_id,
                error = %non_deterministic_error,
                "non-determinism detected"
            );

            // Apply the worker's configured NonDeterministicWorkflowPolicy
            // (Go's `nonDeterministicWorkflowPolicy` switch in
            // `internal_task_handlers.go`).
            match self.options.non_deterministic_workflow_policy {
                NonDeterministicWorkflowPolicy::FailWorkflow => {
                    // Fail the WORKFLOW EXECUTION: emit a
                    // FailWorkflowExecution decision that terminates the
                    // workflow. The descriptive reason stays a custom
                    // reason (no `cadenceInternal:` prefix), so the text
                    // is preserved rather than collapsed into a generic
                    // failure.
                    engine.decisions_helper.fail_workflow_execution(
                        format!(
                            "Non-deterministic workflow execution: {}",
                            non_deterministic_error
                        ),
                        Vec::new(),
                    );
                    failed_as_non_deterministic = true;
                }
                NonDeterministicWorkflowPolicy::BlockWorkflow => {
                    // Fail the DECISION TASK, not the workflow: drop the
                    // engine lock, evict the corrupted sticky entry so the
                    // server's retry replays the full history against a
                    // fresh engine, and surface the error. The
                    // decision-task handler converts it into
                    // RespondDecisionTaskFailed (cause
                    // WorkflowWorkerUnhandledFailure) — the workflow
                    // survives and retries.
                    drop(engine);
                    self.cache.remove(&key);
                    self.live_local_activities.remove(&key);
                    return Err(CadenceError::NonDeterministic(non_deterministic_error));
                }
            }
        }

        let mut decisions = engine.decisions_helper.get_pending_decisions();

        // When failing for non-determinism, the divergent decision(s) are still
        // pending in the helper; a batch carrying both them and the failure would
        // be an invalid decision-task response, so keep only the failure.
        if failed_as_non_deterministic {
            decisions.retain(|d| {
                d.decision_type == crabdance_proto::shared::DecisionType::FailWorkflowExecution
            });
        }

        // Mark decisions as sent to prevent them from being returned again
        engine.decisions_helper.mark_decisions_sent();
        drop(engine);

        // Sticky-cache disposition: a terminal decision closes or restarts the
        // execution, so resuming its engine on the next task would be wrong;
        // evict and let a follow-up task replay from scratch. Non-terminal
        // tasks re-cache the engine so the next sticky decision task resumes
        // instead of full-replaying.
        if decisions.iter().any(is_terminal_workflow_decision) {
            self.cache.remove(&key);
            self.live_local_activities.remove(&key);
        } else {
            self.cache.insert(key, cached);
        }

        info!(
            decision_count = decisions.len(),
            workflow_id = %workflow_id,
            "generated decisions for workflow"
        );
        if let Some(d) = decisions.first() {
            debug!(decision_type = ?d.decision_type, "first decision type");
        }

        Ok((decisions, query_results, force_create_new_decision_task))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Workflow;
    use crate::registry::WorkflowRegistry;
    use crate::WorkerOptions;
    use crabdance_proto::shared::WorkflowExecution;
    use crabdance_proto::shared::{
        EventAttributes, EventType, History, HistoryEvent, WorkflowExecutionStartedEventAttributes,
    };
    // Request/response types for the `HistoryFetchService` test double below.
    // Explicit imports above shadow any same-named glob entries.
    use crabdance_proto::workflow_service::*;

    use crate::test_support::{Stubbed, WorkflowServiceStub};

    #[derive(Clone)]
    struct TestWorkflow;

    impl Workflow for TestWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let activity_opts = crabdance_core::ActivityOptions::default();
                let res = ctx
                    .execute_activity("test_activity", input, activity_opts)
                    .await?;
                Ok(res)
            })
        }
    }

    /// Seeds a propagation context then schedules an activity — used to assert the
    /// trace context flows into the outbound activity header.
    #[derive(Clone)]
    struct PropagatingWorkflow;

    impl Workflow for PropagatingWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let mut pc = crabdance_core::PropagationContext::new();
                pc.set(
                    crabdance_core::TRACEPARENT_HEADER,
                    b"00-trace-span-01".to_vec(),
                );
                ctx.set_propagation_context(pc);
                let res = ctx
                    .execute_activity(
                        "test_activity",
                        input,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await?;
                Ok(res)
            })
        }
    }

    /// Runs a single local activity — used to assert the started-event header's
    /// propagation context reaches the local activity's `ActivityContext`.
    #[derive(Clone)]
    struct LocalActivityPropagationWorkflow;

    impl Workflow for LocalActivityPropagationWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let options = crabdance_workflow::LocalActivityOptions {
                    schedule_to_close_timeout: std::time::Duration::from_secs(10),
                    retry_policy: None,
                };
                ctx.execute_local_activity("la_propagation_probe", None, options)
                    .await?;
                Ok(Vec::new())
            })
        }
    }

    /// Local activity that records the `traceparent` its `ActivityContext`
    /// observed, so the test can assert the workflow's propagation context
    /// reached it.
    #[derive(Clone)]
    struct PropagationProbeActivity {
        observed: Arc<Mutex<Option<Vec<u8>>>>,
    }

    impl crate::registry::Activity for PropagationProbeActivity {
        fn execute(
            &self,
            ctx: &crabdance_activity::ActivityContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::ActivityError>> + Send>>
        {
            let observed = self.observed.clone();
            let value = ctx
                .propagation_context()
                .get(crabdance_core::TRACEPARENT_HEADER)
                .map(|v| v.to_vec());
            Box::pin(async move {
                *observed.lock().unwrap() = value;
                Ok(Vec::new())
            })
        }
    }

    #[derive(Clone)]
    struct TimeWorkflow;

    impl Workflow for TimeWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                // Return current time as nanoseconds
                let now = ctx.now();
                let nanos = now.timestamp_nanos_opt().unwrap_or(0);
                Ok(nanos.to_le_bytes().to_vec())
            })
        }
    }

    /// Serializes the fields of `workflow_info()` that issue #93 sources from the
    /// started event, so a test can assert they flow through unchanged.
    #[derive(Clone)]
    struct InfoWorkflow;

    impl Workflow for InfoWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let info = ctx.workflow_info();
                let parent = info
                    .parent_workflow_execution
                    .as_ref()
                    .map(|p| (p.workflow_id.clone(), p.run_id.clone()));
                let snapshot = serde_json::json!({
                    "execution_timeout_secs": info.execution_start_to_close_timeout.as_secs(),
                    "task_timeout_secs": info.task_start_to_close_timeout.as_secs(),
                    "attempt": info.attempt,
                    "continued_run_id": info.continued_execution_run_id,
                    "parent": parent,
                    "cron_schedule": info.cron_schedule,
                    "domain": info.domain,
                    "original_run_id": info.original_run_id,
                    "parent_workflow_domain": info.parent_workflow_domain,
                    "retry_max_attempts": info.retry_policy.as_ref().map(|p| p.maximum_attempts),
                    "retry_initial_interval_secs": info
                        .retry_policy
                        .as_ref()
                        .map(|p| p.initial_interval.as_secs()),
                });
                Ok(serde_json::to_vec(&snapshot).unwrap())
            })
        }
    }

    #[tokio::test]
    async fn test_workflow_info_populated_from_started_event() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("InfoWorkflow", Box::new(InfoWorkflow));
        let executor = make_executor(registry, WorkerOptions::default()).with_domain("info-domain");

        let ts = 1_000_000_000_000i64;
        // A started event carrying non-default timeouts, a non-1 attempt, a
        // continued-execution run id, a parent execution, a cron schedule, an
        // original run id, a parent workflow domain, and a retry policy — the exact
        // fields #93 (cron via #97, and the last three via #98) say must flow into
        // `WorkflowInfo` instead of being hardcoded. `domain` comes from the
        // worker's configured domain (Go's `wth.domain`), set via `with_domain`.
        let started = HistoryEvent {
            event_id: 1,
            event_type: EventType::WorkflowExecutionStarted,
            attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: "InfoWorkflow".to_string(),
                    }),
                    parent_workflow_execution: Some(WorkflowExecution {
                        workflow_id: "parent-wf".to_string(),
                        run_id: "parent-run".to_string(),
                    }),
                    task_list: Some(crabdance_proto::shared::TaskList {
                        name: "test-list".to_string(),
                        kind: crabdance_proto::shared::TaskListKind::Normal,
                    }),
                    execution_start_to_close_timeout_seconds: 42,
                    task_start_to_close_timeout_seconds: 7,
                    identity: "test-identity".to_string(),
                    continued_execution_run_id: Some("prev-run".to_string()),
                    parent_workflow_domain: Some("parent-domain".to_string()),
                    original_execution_run_id: Some("orig-run".to_string()),
                    retry_policy: Some(crabdance_proto::shared::RetryPolicy {
                        initial_interval_in_seconds: 5,
                        backoff_coefficient: 2.0,
                        maximum_interval_in_seconds: 60,
                        maximum_attempts: 9,
                        non_retryable_error_types: vec![],
                        expiration_interval_in_seconds: 0,
                    }),
                    attempt: 3,
                    cron_schedule: Some("*/5 * * * *".to_string()),
                    ..Default::default()
                }),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        };

        let events = vec![started, decision_scheduled(2, ts), decision_started(3, ts)];
        let task = decision_task("info-wf", "info-run", "InfoWorkflow", events, 0, 3);

        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();
        assert_eq!(decisions.len(), 1);
        let attr = match &decisions[0].attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(
                    attr,
                ),
            ) => attr,
            other => panic!("expected CompleteWorkflowExecution, got {other:?}"),
        };
        let snapshot: serde_json::Value =
            serde_json::from_slice(attr.result.as_ref().unwrap()).unwrap();

        assert_eq!(snapshot["execution_timeout_secs"], 42);
        assert_eq!(snapshot["task_timeout_secs"], 7);
        assert_eq!(snapshot["attempt"], 3);
        assert_eq!(snapshot["continued_run_id"], "prev-run");
        assert_eq!(snapshot["parent"][0], "parent-wf");
        assert_eq!(snapshot["parent"][1], "parent-run");
        assert_eq!(snapshot["cron_schedule"], "*/5 * * * *");
        assert_eq!(snapshot["domain"], "info-domain");
        assert_eq!(snapshot["original_run_id"], "orig-run");
        assert_eq!(snapshot["parent_workflow_domain"], "parent-domain");
        assert_eq!(snapshot["retry_max_attempts"], 9);
        assert_eq!(snapshot["retry_initial_interval_secs"], 5);
    }

    /// Serializes the `workflow_info()` fields issue #103 wires from the decision
    /// task and the last completed decision, so a test can assert they flow through.
    /// Sleeps first so the workflow spans two decision tasks, exercising the
    /// per-task refresh and a recorded `DecisionTaskCompleted` binary checksum.
    #[derive(Clone)]
    struct InfoTaskWorkflow;

    impl Workflow for InfoTaskWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                ctx.sleep(Duration::from_secs(10)).await;
                let info = ctx.workflow_info();
                let snapshot = serde_json::json!({
                    "first_execution_run_id": info.first_execution_run_id,
                    "binary_checksum": info.binary_checksum,
                    "decision_started_event_id": info.decision_started_event_id,
                    "history_bytes_server": info.history_bytes_server,
                    "history_count": info.history_count,
                    "total_history_bytes": info.total_history_bytes,
                    "last_completion_result": info.last_completion_result,
                });
                Ok(serde_json::to_vec(&snapshot).unwrap())
            })
        }
    }

    #[tokio::test]
    async fn test_workflow_info_per_task_fields_from_decision_task() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("InfoTaskWorkflow", Box::new(InfoTaskWorkflow));
        let executor = make_executor(registry, WorkerOptions::default());

        let t0 = 1_000_000_000_000i64;
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Started event carries `first_execution_run_id` and `last_completion_result`
        // (the cron chain's prior output) — both ride the started event like
        // `original_run_id`.
        let started = HistoryEvent {
            event_id: 1,
            event_type: EventType::WorkflowExecutionStarted,
            attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: "InfoTaskWorkflow".to_string(),
                    }),
                    task_list: Some(crabdance_proto::shared::TaskList {
                        name: "test-list".to_string(),
                        kind: crabdance_proto::shared::TaskListKind::Normal,
                    }),
                    execution_start_to_close_timeout_seconds: 10,
                    task_start_to_close_timeout_seconds: 10,
                    identity: "test-identity".to_string(),
                    last_completion_result: Some(b"cron-prev".to_vec()),
                    first_execution_run_id: Some("first-run".to_string()),
                    ..Default::default()
                }),
            )),
            timestamp: t0,
            version: 0,
            task_id: 0,
        };

        // Two decision tasks: the first completed (recording binary checksum
        // "checksum" via `decision_completed`), a timer fired, and the live decision
        // (started event id 8) is now being processed. `binary_checksum` should
        // surface the last completed decision's checksum, and the per-task stats come
        // off the poll response.
        let events = vec![
            started,
            decision_scheduled(2, t0),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            timer_fired(6, 5, "0", t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];
        let mut task = decision_task("info-wf", "info-run", "InfoTaskWorkflow", events, 3, 8);
        task.next_event_id = 9;
        task.total_history_bytes = 8192;

        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();
        let result = complete_result(&decisions).expect("workflow should complete");
        let snapshot: serde_json::Value = serde_json::from_slice(&result).unwrap();

        assert_eq!(snapshot["first_execution_run_id"], "first-run");
        assert_eq!(snapshot["binary_checksum"], "checksum");
        assert_eq!(snapshot["decision_started_event_id"], 8);
        assert_eq!(snapshot["history_bytes_server"], 8192);
        assert_eq!(snapshot["history_count"], 8);
        // `total_history_bytes` is deferred (Go's client-side estimator is not ported).
        assert_eq!(snapshot["total_history_bytes"], 0);
        let last_completion_result: Vec<u8> =
            serde_json::from_value(snapshot["last_completion_result"].clone()).unwrap();
        assert_eq!(last_completion_result, b"cron-prev");
    }

    #[tokio::test]
    async fn test_workflow_deterministic_time() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TimeWorkflow", Box::new(TimeWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let options = WorkerOptions::default();
        let local_activity_queue = LocalActivityQueue::new();
        let executor = WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            local_activity_queue,
            None,
        );

        // Define timestamps in nanoseconds
        let t0_nanos = 1_000_000_000_000i64; // Workflow start time
        let t1_nanos = 2_000_000_000_000i64; // First decision task time
        let t2_nanos = 3_000_000_000_000i64; // Second decision task time

        // Create history with WorkflowExecutionStarted at T0 and DecisionTaskStarted at T1
        let events = vec![
            HistoryEvent {
                event_id: 1,
                event_type: EventType::WorkflowExecutionStarted,
                attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                    Box::new(WorkflowExecutionStartedEventAttributes {
                        workflow_type: Some(WorkflowType {
                            name: "TimeWorkflow".to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        execution_start_to_close_timeout_seconds: 10,
                        task_start_to_close_timeout_seconds: 10,
                        identity: "test-identity".to_string(),
                        ..Default::default()
                    }),
                )),
                timestamp: t0_nanos,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0_nanos,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 2,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t1_nanos,
                version: 0,
                task_id: 0,
            },
        ];

        let task = PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "time-wf".to_string(),
                run_id: "time-run".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "TimeWorkflow".to_string(),
            }),
            history: Some(History {
                events: events.clone(),
            }),
            previous_started_event_id: 0,
            started_event_id: 3,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(t1_nanos),
            started_timestamp: Some(t1_nanos),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let result = executor.execute_decision_task(task).await.unwrap();
        let (decisions, _, _) = result;

        // Should complete workflow with the timestamp
        assert_eq!(decisions.len(), 1);
        let decision = &decisions[0];
        assert_eq!(
            decision.decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution
        );

        // Check that the returned time is T1 (decision task time)
        if let Some(
            crabdance_proto::shared::DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(
                attr,
            ),
        ) = &decision.attributes
        {
            let result_bytes = attr.result.as_ref().unwrap();
            let returned_nanos = i64::from_le_bytes(result_bytes.as_slice().try_into().unwrap());
            assert_eq!(
                returned_nanos, t1_nanos,
                "Expected workflow time to be T1 (decision task time)"
            );
        } else {
            panic!(
                "Expected CompleteWorkflowExecution attributes, found {:?}",
                decision.attributes
            );
        }

        // Replay the same code against a history that has advanced to a second
        // decision task at T2: the now() read at the same code point (workflow
        // start, before any await) must be replay-stable and still observe T1,
        // not the newest decision task's time.
        let events_with_t2 = vec![
            events[0].clone(),
            events[1].clone(),
            events[2].clone(),
            HistoryEvent {
                event_id: 4,
                event_type: EventType::DecisionTaskCompleted,
                attributes: Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskCompletedEventAttributes {
                            scheduled_event_id: 2,
                            started_event_id: 3,
                            binary_checksum: "checksum".to_string(),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t1_nanos,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 5,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t1_nanos,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 6,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 5,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2_nanos,
                version: 0,
                task_id: 0,
            },
        ];

        let task2 = PollForDecisionTaskResponse {
            task_token: vec![2],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "time-wf-2".to_string(), // Different workflow ID
                run_id: "time-run-2".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "TimeWorkflow".to_string(),
            }),
            history: Some(History {
                events: events_with_t2,
            }),
            previous_started_event_id: 3,
            started_event_id: 6,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(t2_nanos),
            started_timestamp: Some(t2_nanos),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let result2 = executor.execute_decision_task(task2).await.unwrap();
        let (decisions2, _, _) = result2;

        assert_eq!(decisions2.len(), 1);
        let decision2 = &decisions2[0];
        assert_eq!(
            decision2.decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution
        );

        // The same code point must observe the same time on replay: T1, the
        // decision task in effect where the read originally executed — never T2.
        if let Some(
            crabdance_proto::shared::DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(
                attr,
            ),
        ) = &decision2.attributes
        {
            let result_bytes = attr.result.as_ref().unwrap();
            let returned_nanos = i64::from_le_bytes(result_bytes.as_slice().try_into().unwrap());
            assert_eq!(
                returned_nanos, t1_nanos,
                "now() at a replayed code point must be replay-stable (T1)"
            );
        } else {
            panic!(
                "Expected CompleteWorkflowExecution attributes, found {:?}",
                decision2.attributes
            );
        }
    }

    #[tokio::test]
    async fn test_propagation_context_injected_into_activity_header() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("PropagatingWorkflow", Box::new(PropagatingWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        // Configure a W3C propagator so the workflow's propagation context is carried.
        let options = WorkerOptions {
            context_propagators: vec![Arc::new(crabdance_core::W3CTraceContextPropagator)],
            ..Default::default()
        };
        let executor = WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            LocalActivityQueue::new(),
            None,
        );

        let t0 = 1_000_000_000_000i64;
        let events = vec![
            HistoryEvent {
                event_id: 1,
                event_type: EventType::WorkflowExecutionStarted,
                attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                    Box::new(WorkflowExecutionStartedEventAttributes {
                        workflow_type: Some(WorkflowType {
                            name: "PropagatingWorkflow".to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        execution_start_to_close_timeout_seconds: 10,
                        task_start_to_close_timeout_seconds: 10,
                        identity: "test-identity".to_string(),
                        ..Default::default()
                    }),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 2,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
        ];

        let task = PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "prop-wf".to_string(),
                run_id: "prop-run".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "PropagatingWorkflow".to_string(),
            }),
            history: Some(History { events }),
            previous_started_event_id: 0,
            started_event_id: 3,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(t0),
            started_timestamp: Some(t0),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        // The workflow blocks on the scheduled (uncompleted) activity, so the decision
        // task emits a ScheduleActivityTask carrying the propagated traceparent header.
        let schedule = decisions
            .iter()
            .find_map(|d| match &d.attributes {
                Some(crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(a)) => Some(a),
                _ => None,
            })
            .expect("expected a ScheduleActivityTask decision");

        let header = schedule
            .header
            .as_ref()
            .expect("activity header should carry propagated context");
        assert_eq!(
            header.fields.get(crabdance_core::TRACEPARENT_HEADER),
            Some(&b"00-trace-span-01".to_vec()),
            "traceparent should be injected into the activity header"
        );
    }

    /// End-to-end (executor-level) propagation: a `traceparent` set at
    /// StartWorkflow rides the started event's `header`, is extracted through the
    /// worker's configured propagators into the workflow's propagation context
    /// (no workflow code involved), and is re-injected into the outbound
    /// ScheduleActivityTask decision's `header` — the wire the activity worker
    /// receives it on (issue #39).
    #[tokio::test]
    async fn test_started_event_header_flows_to_activity_schedule_header() {
        let registry = Arc::new(WorkflowRegistry::new());
        // TestWorkflow schedules an activity without touching the propagation
        // context, so any header on the schedule decision must have come from
        // the started event.
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let options = WorkerOptions {
            context_propagators: vec![Arc::new(crabdance_core::W3CTraceContextPropagator)],
            ..Default::default()
        };
        let executor = WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            LocalActivityQueue::new(),
            None,
        );

        let mut header_fields = HashMap::new();
        header_fields.insert(
            crabdance_core::TRACEPARENT_HEADER.to_string(),
            b"00-start-trace-01".to_vec(),
        );
        // A key no configured propagator understands must NOT propagate.
        header_fields.insert("x-unrelated".to_string(), b"dropped".to_vec());

        let t0 = 1_000_000_000_000i64;
        let events = vec![
            HistoryEvent {
                event_id: 1,
                event_type: EventType::WorkflowExecutionStarted,
                attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                    Box::new(WorkflowExecutionStartedEventAttributes {
                        workflow_type: Some(WorkflowType {
                            name: "TestWorkflow".to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        execution_start_to_close_timeout_seconds: 10,
                        task_start_to_close_timeout_seconds: 10,
                        identity: "test-identity".to_string(),
                        header: Some(crabdance_proto::shared::Header {
                            fields: header_fields,
                        }),
                        ..Default::default()
                    }),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 2,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
        ];

        let task = PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "start-header-wf".to_string(),
                run_id: "start-header-run".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "TestWorkflow".to_string(),
            }),
            history: Some(History { events }),
            previous_started_event_id: 0,
            started_event_id: 3,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(t0),
            started_timestamp: Some(t0),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        let schedule = decisions
            .iter()
            .find_map(|d| match &d.attributes {
                Some(crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(a)) => Some(a),
                _ => None,
            })
            .expect("expected a ScheduleActivityTask decision");

        let header = schedule
            .header
            .as_ref()
            .expect("activity schedule should carry the propagated start header");
        assert_eq!(
            header.fields.get(crabdance_core::TRACEPARENT_HEADER),
            Some(&b"00-start-trace-01".to_vec()),
            "traceparent from the started event must reach the activity schedule header"
        );
        assert!(
            !header.fields.contains_key("x-unrelated"),
            "keys no propagator understands must not propagate"
        );
    }

    /// End-to-end (executor-level) propagation into a *local* activity: a
    /// `traceparent` on the started event's `header` is extracted into the
    /// workflow's propagation context, snapshotted onto the local-activity
    /// task's header when the workflow schedules it, and extracted again into
    /// the local `ActivityContext` — so `ctx.propagation_context()` works inside
    /// local activities like regular ones (issue #152; Go carries the workflow
    /// header on `localActivityTask.header`).
    #[tokio::test]
    async fn test_started_event_header_flows_to_local_activity_context() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "LocalActivityPropagationWorkflow",
            Box::new(LocalActivityPropagationWorkflow),
        );
        let observed = Arc::new(Mutex::new(None));
        registry.register_activity(
            "la_propagation_probe",
            Box::new(PropagationProbeActivity {
                observed: observed.clone(),
            }),
        );

        // Local activity executor draining the shared queue in the background,
        // configured with the same propagators as the workflow worker.
        let local_activity_queue = LocalActivityQueue::new();
        let la_executor = crate::executor::local_activity::LocalActivityExecutor::new(
            registry.clone(),
            local_activity_queue.clone(),
            None,
        )
        .with_context_propagators(vec![Arc::new(crabdance_core::W3CTraceContextPropagator)]);
        tokio::spawn(async move { la_executor.run().await });

        let cache = Arc::new(WorkflowCache::new(10));
        let options = WorkerOptions {
            context_propagators: vec![Arc::new(crabdance_core::W3CTraceContextPropagator)],
            ..Default::default()
        };
        let executor = WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            local_activity_queue,
            None,
        );

        let mut header_fields = HashMap::new();
        header_fields.insert(
            crabdance_core::TRACEPARENT_HEADER.to_string(),
            b"00-la-trace-01".to_vec(),
        );

        let t0 = 1_000_000_000_000i64;
        let events = vec![
            HistoryEvent {
                event_id: 1,
                event_type: EventType::WorkflowExecutionStarted,
                attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                    Box::new(WorkflowExecutionStartedEventAttributes {
                        workflow_type: Some(WorkflowType {
                            name: "LocalActivityPropagationWorkflow".to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        execution_start_to_close_timeout_seconds: 10,
                        task_start_to_close_timeout_seconds: 10,
                        identity: "test-identity".to_string(),
                        header: Some(crabdance_proto::shared::Header {
                            fields: header_fields,
                        }),
                        ..Default::default()
                    }),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 2,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t0,
                version: 0,
                task_id: 0,
            },
        ];

        let task = PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "la-header-wf".to_string(),
                run_id: "la-header-run".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "LocalActivityPropagationWorkflow".to_string(),
            }),
            history: Some(History { events }),
            previous_started_event_id: 0,
            started_event_id: 3,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(t0),
            started_timestamp: Some(t0),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        // The local activity ran to completion within this decision task, so the
        // workflow completed — sanity that the whole flow actually executed.
        assert!(
            decisions.iter().any(|d| d.decision_type
                == crabdance_proto::shared::DecisionType::CompleteWorkflowExecution),
            "workflow should complete after its local activity, got {decisions:?}"
        );

        assert_eq!(
            observed.lock().unwrap().as_deref(),
            Some(&b"00-la-trace-01"[..]),
            "the local activity must observe the traceparent propagated from the started event"
        );
    }

    #[tokio::test]
    async fn test_workflow_executor_replay() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let options = WorkerOptions::default();
        let local_activity_queue = LocalActivityQueue::new();
        let executor = WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            local_activity_queue,
            None,
        );

        // Create history with started event + activity scheduled/completed
        let events = vec![
            HistoryEvent {
                event_id: 1,
                event_type: EventType::WorkflowExecutionStarted,
                attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                    Box::new(WorkflowExecutionStartedEventAttributes {
                        workflow_type: Some(WorkflowType {
                            name: "TestWorkflow".to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        input: vec![1, 2, 3],
                        execution_start_to_close_timeout_seconds: 10,
                        task_start_to_close_timeout_seconds: 10,
                        identity: "test-identity".to_string(),
                        ..Default::default()
                    }),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 2,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 3,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 2,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 4,
                event_type: EventType::DecisionTaskCompleted,
                attributes: Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskCompletedEventAttributes {
                            scheduled_event_id: 2,
                            started_event_id: 3,
                            binary_checksum: "checksum".to_string(),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 5,
                event_type: EventType::ActivityTaskScheduled,
                attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::ActivityTaskScheduledEventAttributes {
                            activity_id: "0".to_string(),
                            // ID generated by sequence is 0
                            activity_type: Some(ActivityType {
                                name: "test_activity".to_string(),
                            }),
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            decision_task_completed_event_id: 4,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 6,
                event_type: EventType::ActivityTaskStarted,
                attributes: Some(EventAttributes::ActivityTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::ActivityTaskStartedEventAttributes {
                            scheduled_event_id: 5,
                            identity: "test-worker".to_string(),
                            request_id: "req-2".to_string(),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 7,
                event_type: EventType::ActivityTaskCompleted,
                attributes: Some(EventAttributes::ActivityTaskCompletedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::ActivityTaskCompletedEventAttributes {
                            scheduled_event_id: 5,
                            started_event_id: 6,
                            result: Some(vec![4, 5, 6]),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 8,
                event_type: EventType::DecisionTaskScheduled,
                attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                            task_list: Some(crabdance_proto::shared::TaskList {
                                name: "test-list".to_string(),
                                kind: crabdance_proto::shared::TaskListKind::Normal,
                            }),
                            start_to_close_timeout_seconds: 10,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
            HistoryEvent {
                event_id: 9,
                event_type: EventType::DecisionTaskStarted,
                attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                    Box::new(
                        crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                            scheduled_event_id: 8,
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: 0,
                version: 0,
                task_id: 0,
            },
        ];

        let task = PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: "w1".to_string(),
                run_id: "r1".to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: "TestWorkflow".to_string(),
            }),
            history: Some(History { events }),
            previous_started_event_id: 0,
            started_event_id: 9,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: Some(0),
            started_timestamp: Some(0),
            next_event_id: 0,
            total_history_bytes: 0,
        };

        let result = executor.execute_decision_task(task).await.unwrap();
        let (decisions, _, _) = result;

        // Should complete workflow with result
        assert_eq!(decisions.len(), 1);
        let decision = &decisions[0];
        assert_eq!(
            decision.decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution
        );

        // Check attributes via pattern matching
        if let Some(
            crabdance_proto::shared::DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(
                attr,
            ),
        ) = &decision.attributes
        {
            assert_eq!(attr.result, Some(vec![4, 5, 6]));
        } else {
            panic!(
                "Expected CompleteWorkflowExecution attributes, found {:?}",
                decision.attributes
            );
        }
    }

    // ---- Replay-mode / deterministic-time regression tests (issues #45, #46) ----

    fn history_started(workflow_type: &str, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id: 1,
            event_type: EventType::WorkflowExecutionStarted,
            attributes: Some(EventAttributes::WorkflowExecutionStartedEventAttributes(
                Box::new(WorkflowExecutionStartedEventAttributes {
                    workflow_type: Some(WorkflowType {
                        name: workflow_type.to_string(),
                    }),
                    task_list: Some(crabdance_proto::shared::TaskList {
                        name: "test-list".to_string(),
                        kind: crabdance_proto::shared::TaskListKind::Normal,
                    }),
                    execution_start_to_close_timeout_seconds: 10,
                    task_start_to_close_timeout_seconds: 10,
                    identity: "test-identity".to_string(),
                    ..Default::default()
                }),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn decision_scheduled(event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::DecisionTaskScheduled,
            attributes: Some(EventAttributes::DecisionTaskScheduledEventAttributes(
                Box::new(
                    crabdance_proto::shared::DecisionTaskScheduledEventAttributes {
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        start_to_close_timeout_seconds: 10,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn decision_started(event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::DecisionTaskStarted,
            attributes: Some(EventAttributes::DecisionTaskStartedEventAttributes(
                Box::new(
                    crabdance_proto::shared::DecisionTaskStartedEventAttributes {
                        scheduled_event_id: event_id - 1,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn decision_completed(event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::DecisionTaskCompleted,
            attributes: Some(EventAttributes::DecisionTaskCompletedEventAttributes(
                Box::new(
                    crabdance_proto::shared::DecisionTaskCompletedEventAttributes {
                        scheduled_event_id: event_id - 2,
                        started_event_id: event_id - 1,
                        binary_checksum: "checksum".to_string(),
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn timer_started(event_id: i64, timer_id: &str, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::TimerStarted,
            attributes: Some(EventAttributes::TimerStartedEventAttributes(Box::new(
                crabdance_proto::shared::TimerStartedEventAttributes {
                    timer_id: timer_id.to_string(),
                    start_to_fire_timeout_seconds: 10,
                    decision_task_completed_event_id: event_id - 1,
                },
            ))),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn timer_fired(event_id: i64, started_event_id: i64, timer_id: &str, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::TimerFired,
            attributes: Some(EventAttributes::TimerFiredEventAttributes(Box::new(
                crabdance_proto::shared::TimerFiredEventAttributes {
                    timer_id: timer_id.to_string(),
                    started_event_id,
                },
            ))),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn timer_canceled(
        event_id: i64,
        started_event_id: i64,
        timer_id: &str,
        ts: i64,
    ) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::TimerCanceled,
            attributes: Some(EventAttributes::TimerCanceledEventAttributes(Box::new(
                crabdance_proto::shared::TimerCanceledEventAttributes {
                    timer_id: timer_id.to_string(),
                    started_event_id,
                    decision_task_completed_event_id: event_id - 1,
                    ..Default::default()
                },
            ))),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn activity_scheduled(
        event_id: i64,
        activity_id: &str,
        activity_type: &str,
        ts: i64,
    ) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskScheduled,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskScheduledEventAttributes {
                        activity_id: activity_id.to_string(),
                        activity_type: Some(ActivityType {
                            name: activity_type.to_string(),
                        }),
                        task_list: Some(crabdance_proto::shared::TaskList {
                            name: "test-list".to_string(),
                            kind: crabdance_proto::shared::TaskListKind::Normal,
                        }),
                        decision_task_completed_event_id: event_id - 1,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn side_effect_marker(
        event_id: i64,
        side_effect_id: u64,
        value: &[u8],
        ts: i64,
    ) -> HistoryEvent {
        let details = crabdance_workflow::side_effect_serialization::encode_side_effect_details(
            &JsonDataConverter,
            side_effect_id,
            value,
        )
        .expect("encode side effect marker details");
        HistoryEvent {
            event_id,
            event_type: EventType::MarkerRecorded,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                crabdance_proto::shared::MarkerRecordedEventAttributes {
                    marker_name: crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME.to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: event_id - 1,
                    ..Default::default()
                },
            ))),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn decision_task(
        workflow_id: &str,
        run_id: &str,
        workflow_type: &str,
        events: Vec<HistoryEvent>,
        previous_started_event_id: i64,
        started_event_id: i64,
    ) -> PollForDecisionTaskResponse {
        let started_timestamp = events.last().map(|e| e.timestamp);
        PollForDecisionTaskResponse {
            task_token: vec![1],
            workflow_execution: Some(WorkflowExecution {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
            }),
            workflow_type: Some(WorkflowType {
                name: workflow_type.to_string(),
            }),
            history: Some(History { events }),
            previous_started_event_id,
            started_event_id,
            attempt: 0,
            backlog_count_hint: 0,
            queries: None,
            next_page_token: Some(vec![]),
            query: None,
            workflow_execution_task_list: None,
            scheduled_timestamp: started_timestamp,
            started_timestamp,
            next_event_id: 0,
            total_history_bytes: 0,
        }
    }

    fn make_executor(registry: Arc<WorkflowRegistry>, options: WorkerOptions) -> WorkflowExecutor {
        WorkflowExecutor::new(
            registry,
            Arc::new(WorkflowCache::new(10)),
            options,
            "test-list".to_string(),
            LocalActivityQueue::new(),
            None,
        )
    }

    /// Builds an executor sharing an explicit cache, so a test can assert what
    /// the sticky cache retains or evicts across decision tasks.
    fn make_executor_with_cache(
        registry: Arc<WorkflowRegistry>,
        options: WorkerOptions,
        cache: Arc<WorkflowCache>,
    ) -> WorkflowExecutor {
        WorkflowExecutor::new(
            registry,
            cache,
            options,
            "test-list".to_string(),
            LocalActivityQueue::new(),
            None,
        )
    }

    /// Worker options whose nondeterminism policy fails the workflow execution,
    /// so a detected divergence surfaces as a `FailWorkflowExecution` decision
    /// rather than a failed decision task (the `BlockWorkflow` default).
    fn fail_workflow_options() -> WorkerOptions {
        WorkerOptions {
            non_deterministic_workflow_policy: NonDeterministicWorkflowPolicy::FailWorkflow,
            ..Default::default()
        }
    }

    fn complete_result(decisions: &[Decision]) -> Option<Vec<u8>> {
        decisions.iter().find_map(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(a),
            ) => a.result.clone(),
            _ => None,
        })
    }

    /// Reads now() before and after a timer — the two reads must differ, and each
    /// must be replay-stable.
    #[derive(Clone)]
    struct TwoTimeReadsWorkflow;

    impl Workflow for TwoTimeReadsWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let before = ctx.now().timestamp_nanos_opt().unwrap_or(0);
                ctx.sleep(Duration::from_secs(10)).await;
                let after = ctx.now().timestamp_nanos_opt().unwrap_or(0);
                let mut out = before.to_le_bytes().to_vec();
                out.extend_from_slice(&after.to_le_bytes());
                Ok(out)
            })
        }
    }

    #[tokio::test]
    async fn test_now_advances_per_decision_task_and_is_replay_stable() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TwoTimeReads", Box::new(TwoTimeReadsWorkflow));

        let t0 = 1_000_000_000_000i64;
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1 ran at T1 (timer scheduled), timer fired, task 2 runs at T2.
        let events = vec![
            history_started("TwoTimeReads", t0),
            decision_scheduled(2, t0),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            timer_fired(6, 5, "0", t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let read_times = |decisions: &[Decision]| {
            let result = complete_result(decisions).expect("workflow should complete");
            let before = i64::from_le_bytes(result[0..8].try_into().unwrap());
            let after = i64::from_le_bytes(result[8..16].try_into().unwrap());
            (before, after)
        };

        // Full replay of the task-1 segment plus the live task-2 segment.
        let executor = make_executor(registry.clone(), WorkerOptions::default());
        let task = decision_task("time-wf", "r1", "TwoTimeReads", events.clone(), 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();
        let (before, after) = read_times(&decisions);

        assert_eq!(
            before, t1,
            "read before the timer sees its decision task's time"
        );
        assert_eq!(
            after, t2,
            "read after the timer sees the next decision task's time"
        );
        assert!(
            before < after,
            "workflow time must be monotonically non-decreasing"
        );

        // Replaying the identical history again (fresh executor = evicted cache)
        // must observe the identical values at both code points.
        let executor2 = make_executor(registry, WorkerOptions::default());
        let task2 = decision_task("time-wf", "r1", "TwoTimeReads", events, 3, 8);
        let (decisions2, _, _) = executor2.execute_decision_task(task2).await.unwrap();
        assert_eq!(read_times(&decisions2), (before, after));
    }

    /// Runs a recorded side effect, then blocks on a timer; completes with the
    /// side-effect value. The closure draws from a shared counter, so re-execution
    /// during replay is observable.
    #[derive(Clone)]
    struct SideEffectWorkflow {
        counter: Arc<AtomicU64>,
    }

    impl Workflow for SideEffectWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            let counter = self.counter.clone();
            Box::pin(async move {
                let value: u64 = ctx
                    .side_effect(move || counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
                    .await;
                ctx.sleep(Duration::from_secs(10)).await;
                Ok(value.to_le_bytes().to_vec())
            })
        }
    }

    #[tokio::test]
    async fn test_side_effect_replays_recorded_value_without_reexecution() {
        let counter = Arc::new(AtomicU64::new(0));
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "SideEffectWf",
            Box::new(SideEffectWorkflow {
                counter: counter.clone(),
            }),
        );

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1: live execution — the side effect runs once and records a marker.
        let executor = make_executor(registry.clone(), WorkerOptions::default());
        let task1_events = vec![
            history_started("SideEffectWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let task1 = decision_task("se-wf", "r1", "SideEffectWf", task1_events, 0, 3);
        let (decisions1, _, _) = executor.execute_decision_task(task1).await.unwrap();
        assert_eq!(counter.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(
            decisions1
                .iter()
                .any(|d| d.decision_type == crabdance_proto::shared::DecisionType::RecordMarker),
            "live execution records the side-effect marker"
        );

        // Task 2 history: the recorded marker (value 0), the timer, and its firing.
        let recorded_value = serde_json::to_vec(&0u64).unwrap();
        let task2_events = vec![
            history_started("SideEffectWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            side_effect_marker(5, 0, &recorded_value, t1),
            timer_started(6, "1", t1),
            timer_fired(7, 6, "1", t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
        ];

        // Sticky replay: same executor, cached engine.
        let task2 = decision_task("se-wf", "r1", "SideEffectWf", task2_events.clone(), 3, 9);
        let (decisions2, _, _) = executor.execute_decision_task(task2).await.unwrap();
        assert_eq!(
            complete_result(&decisions2),
            Some(0u64.to_le_bytes().to_vec()),
            "replay returns the recorded side-effect value"
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the side-effect closure must not re-run during sticky replay"
        );
        assert!(
            !decisions2
                .iter()
                .any(|d| d.decision_type == crabdance_proto::shared::DecisionType::RecordMarker),
            "replay must not emit a duplicate side-effect marker"
        );

        // Post-eviction full replay: fresh executor (empty cache), same history.
        let executor2 = make_executor(registry, WorkerOptions::default());
        let task2_again = decision_task("se-wf", "r1", "SideEffectWf", task2_events, 3, 9);
        let (decisions3, _, _) = executor2.execute_decision_task(task2_again).await.unwrap();
        assert_eq!(
            complete_result(&decisions3),
            Some(0u64.to_le_bytes().to_vec())
        );
        assert_eq!(
            counter.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the side-effect closure must not re-run during a post-eviction full replay"
        );
        assert!(
            !decisions3
                .iter()
                .any(|d| d.decision_type == crabdance_proto::shared::DecisionType::RecordMarker),
            "full replay must not emit a duplicate side-effect marker"
        );
    }

    /// Calls get_version for a change id, then blocks on a timer; completes with
    /// the version.
    #[derive(Clone)]
    struct VersionedWorkflow;

    impl Workflow for VersionedWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let version =
                    ctx.get_version("change-1", crabdance_workflow::context::DEFAULT_VERSION, 1);
                ctx.sleep(Duration::from_secs(10)).await;
                Ok(version.to_le_bytes().to_vec())
            })
        }
    }

    #[tokio::test]
    async fn test_get_version_returns_default_version_on_replay() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("VersionedWf", Box::new(VersionedWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // History produced by code that predates the get_version call: no version
        // marker anywhere. Replaying the new code must take the old path
        // (DEFAULT_VERSION), not max_supported.
        let events = vec![
            history_started("VersionedWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            timer_fired(6, 5, "0", t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("ver-wf", "r1", "VersionedWf", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(
            complete_result(&decisions),
            Some(
                crabdance_workflow::context::DEFAULT_VERSION
                    .to_le_bytes()
                    .to_vec()
            ),
            "a change id absent from history must resolve to DEFAULT_VERSION during replay"
        );
        assert!(
            !decisions
                .iter()
                .any(|d| d.decision_type == crabdance_proto::shared::DecisionType::RecordMarker),
            "replay must not record a version marker"
        );
    }

    /// Diverges from recorded history: sleeps on a timer where the recorded
    /// execution scheduled an activity.
    #[derive(Clone)]
    struct DivergentWorkflow;

    impl Workflow for DivergentWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                ctx.sleep(Duration::from_secs(10)).await;
                let res = ctx
                    .execute_activity(
                        "test_activity",
                        None,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await?;
                Ok(res)
            })
        }
    }

    #[tokio::test]
    async fn test_divergent_replay_is_detected_on_production_path() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("DivergentWf", Box::new(DivergentWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The recorded execution scheduled an activity in its first decision task;
        // the code now starts a timer there instead.
        let events = vec![
            history_started("DivergentWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        // Use the FailWorkflow policy so the detected divergence surfaces as a
        // FailWorkflowExecution decision (BlockWorkflow, the default, is covered
        // separately and fails the decision task instead).
        let executor = make_executor(registry, fail_workflow_options());
        let task = decision_task("div-wf", "r1", "DivergentWf", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        // The response must carry only the failure — shipping the divergent
        // decision alongside it would be an invalid decision-task response.
        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        let fail_reason = decisions.iter().find_map(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::FailWorkflowExecutionDecisionAttributes(a),
            ) => a.reason.clone(),
            _ => None,
        });
        let reason = fail_reason.expect("a replayed history mismatch must fail the workflow");
        assert!(
            reason.contains("Non-deterministic"),
            "failure reason should identify non-determinism, got: {reason}"
        );
    }

    fn activity_completed(event_id: i64, scheduled_event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskCompleted,
            attributes: Some(EventAttributes::ActivityTaskCompletedEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskCompletedEventAttributes {
                        result: Some(vec![1, 2, 3]),
                        scheduled_event_id,
                        started_event_id: scheduled_event_id + 1,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    /// Pulls the reason out of a `FailWorkflowExecution` decision, if present.
    fn activity_started(event_id: i64, scheduled_event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskStarted,
            attributes: Some(EventAttributes::ActivityTaskStartedEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskStartedEventAttributes {
                        scheduled_event_id,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn activity_cancel_requested(event_id: i64, activity_id: &str, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskCancelRequested,
            attributes: Some(EventAttributes::ActivityTaskCancelRequestedEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskCancelRequestedEventAttributes {
                        activity_id: activity_id.to_string(),
                        decision_task_completed_event_id: event_id - 1,
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn activity_canceled(event_id: i64, scheduled_event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskCanceled,
            attributes: Some(EventAttributes::ActivityTaskCanceledEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskCanceledEventAttributes {
                        latest_cancel_requested_event_id: event_id - 1,
                        scheduled_event_id,
                        started_event_id: scheduled_event_id + 1,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    fn fail_reason(decisions: &[Decision]) -> Option<String> {
        decisions.iter().find_map(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::FailWorkflowExecutionDecisionAttributes(a),
            ) => a.reason.clone(),
            _ => None,
        })
    }

    /// Completes immediately without scheduling anything — replayed against a
    /// history whose recorded execution scheduled an activity, the pre-initiated
    /// machine goes unclaimed.
    #[derive(Clone)]
    struct CompletesImmediatelyWorkflow;

    impl Workflow for CompletesImmediatelyWorkflow {
        fn execute(
            &self,
            _ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move { Ok(Vec::new()) })
        }
    }

    #[tokio::test]
    async fn test_missing_replay_decision_is_detected_on_production_path() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("NoActivityWf", Box::new(CompletesImmediatelyWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The recorded execution scheduled an activity and observed its
        // completion; the code no longer schedules anything on that path.
        let events = vec![
            history_started("NoActivityWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_completed(6, 5, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, fail_workflow_options());
        let task = decision_task("miss-wf", "r1", "NoActivityWf", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        let reason = fail_reason(&decisions)
            .expect("an activity dropped from the code path must fail the workflow");
        assert!(
            reason.contains("Non-deterministic") && reason.contains("missing replay decision"),
            "failure reason should identify the missing decision, got: {reason}"
        );
    }

    /// Races a signal against a workflow timer, like the payment-confirmation
    /// integration workflow. `biased` makes the poll order deterministic: when
    /// the signal is already cached on replay, the parked sleep future is
    /// never polled, so its lazily-submitted StartTimer never re-registers.
    #[derive(Clone)]
    struct SignalOrTimeoutWorkflow;

    impl Workflow for SignalOrTimeoutWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let mut signal = ctx.get_signal_channel("go");
                let timeout = ctx.sleep(Duration::from_secs(30));
                tokio::select! {
                    biased;
                    data = signal.recv() => Ok(data.unwrap_or_default()),
                    _ = timeout => Ok(b"timeout".to_vec()),
                }
            })
        }
    }

    #[tokio::test]
    async fn test_timer_parked_in_select_is_not_flagged_as_missing() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("SignalOrTimeout", Box::new(SignalOrTimeoutWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The recorded execution polled the sleep branch (signal not yet
        // ready) and started the timer; the signal then won the race. On
        // replay the cached signal resolves the select immediately, so the
        // sleep is never polled and its in-flight (never-fired) timer machine
        // stays unclaimed — which must not be reported as missing.
        let events = vec![
            history_started("SignalOrTimeout", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            HistoryEvent {
                event_id: 6,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "go".to_string(),
                            input: Some(b"confirmed".to_vec()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("select-wf", "r1", "SignalOrTimeout", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "a parked, unresolved timer must not fail the workflow: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(b"confirmed".to_vec()),
            "the signal branch completes the workflow: {decisions:?}"
        );
    }

    fn has_cancel_timer(decisions: &[Decision], timer_id: &str) -> bool {
        decisions.iter().any(|d| match &d.attributes {
            Some(crabdance_proto::shared::DecisionAttributes::CancelTimerDecisionAttributes(a)) => {
                a.timer_id == timer_id
            }
            _ => false,
        })
    }

    /// Starts a cancellable timer, waits for the `cancel` signal, then cancels the
    /// timer and reports whether the timer future resolved as cancelled.
    #[derive(Clone)]
    struct CancelTimerOnSignalWorkflow;

    impl Workflow for CancelTimerOnSignalWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let timer = ctx.new_timer(Duration::from_secs(30));
                let handle = timer.cancel_handle();
                let mut signal = ctx.get_signal_channel("cancel");
                // ADR 0004: op command submission is lazy — a timer that is never
                // polled emits no StartTimer decision. Race the timer against the
                // cancel signal (biased: timer polled first) so it is genuinely in
                // flight (StartTimer submitted) when the signal fires cancel().
                // On a full replay whose TimerCanceled is already in history, the
                // timer's first poll resolves cancelled from the recorded result and
                // the signal branch is never reached, so no cancel is re-emitted.
                let cancelled = tokio::select! {
                    biased;
                    r = timer => r.is_err(),
                    _ = signal.recv() => {
                        handle.cancel();
                        true
                    }
                };
                Ok(vec![cancelled as u8])
            })
        }
    }

    /// AC #2: cancelling a started timer emits a `CancelTimer` decision and the
    /// timer future resolves as cancelled (the workflow completes with `[1]`).
    #[tokio::test]
    async fn test_cancel_started_timer_emits_cancel_timer_decision() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("CancelTimerOnSignal", Box::new(CancelTimerOnSignalWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1 started the timer (id "0"); the `cancel` signal then arrives, so
        // task 2 cancels the still-running timer.
        let events = vec![
            history_started("CancelTimerOnSignal", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            HistoryEvent {
                event_id: 6,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "cancel".to_string(),
                            input: Some(Vec::new()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("cancel-wf", "r1", "CancelTimerOnSignal", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "cancelling a started timer must not fail the workflow: {decisions:?}"
        );
        assert!(
            has_cancel_timer(&decisions, "0"),
            "a CancelTimer decision must be emitted for the started timer: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the timer future must resolve as cancelled: {decisions:?}"
        );
    }

    /// AC #3: replaying a history that already contains `TimerCanceled` matches —
    /// the workflow re-runs, observes the cancellation, and does *not* re-emit a
    /// `CancelTimer` decision (that decision is already in history).
    #[tokio::test]
    async fn test_replay_with_timer_canceled_does_not_reemit_cancel() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("CancelTimerOnSignal", Box::new(CancelTimerOnSignalWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        let t3 = 4_000_000_000_000i64;

        // Full replay of a completed cancellation: the timer was started (evt5),
        // the signal arrived (evt6), the CancelTimer decision was made and recorded
        // as TimerCanceled (evt10), and now the final decision task re-runs the
        // workflow. No new timer decision should be produced.
        let events = vec![
            history_started("CancelTimerOnSignal", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            HistoryEvent {
                event_id: 6,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "cancel".to_string(),
                            input: Some(Vec::new()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(7, t2),
            decision_started(8, t2),
            decision_completed(9, t2),
            timer_canceled(10, 5, "0", t2),
            decision_scheduled(11, t3),
            decision_started(12, t3),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task(
            "replay-cancel-wf",
            "r1",
            "CancelTimerOnSignal",
            events,
            8,
            12,
        );
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "replaying a TimerCanceled history must match, not fail: {decisions:?}"
        );
        assert!(
            !has_cancel_timer(&decisions, "0"),
            "a CancelTimer already in history must not be re-emitted: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the replayed timer future must still resolve as cancelled: {decisions:?}"
        );
    }

    fn has_request_cancel_activity(decisions: &[Decision], activity_id: &str) -> bool {
        decisions.iter().any(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::RequestCancelActivityTaskDecisionAttributes(
                    a,
                ),
            ) => a.activity_id == activity_id,
            _ => false,
        })
    }

    fn has_schedule_activity(decisions: &[Decision], activity_id: &str) -> bool {
        decisions.iter().any(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(
                    a,
                ),
            ) => a.activity_id == activity_id,
            _ => false,
        })
    }

    /// Starts a cancellable activity (`wait_for_cancellation: false`), waits for the
    /// `cancel` signal, then cancels the activity and reports whether the activity
    /// future resolved as cancelled.
    #[derive(Clone)]
    struct CancelActivityOnSignalWorkflow;

    impl Workflow for CancelActivityOnSignalWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let activity = ctx.execute_activity_cancellable(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions {
                        wait_for_cancellation: false,
                        ..Default::default()
                    },
                );
                let handle = activity.cancel_handle();
                let mut signal = ctx.get_signal_channel("cancel");
                // ADR 0004: op command submission is lazy — an activity that is
                // never polled emits no ScheduleActivityTask decision. Race the
                // activity against the cancel signal (biased: activity polled first)
                // so it is genuinely in flight when the signal fires cancel(). On a
                // full replay whose ActivityTaskCanceled is already in history, the
                // activity's first poll resolves cancelled from the recorded result
                // and the signal branch is never reached, so no cancel is re-emitted.
                let cancelled = tokio::select! {
                    biased;
                    r = activity => matches!(r, Err(ref e) if e.is_cancelled()),
                    _ = signal.recv() => {
                        handle.cancel();
                        true
                    }
                };
                Ok(vec![cancelled as u8])
            })
        }
    }

    /// AC #1: cancelling a started activity emits a `RequestCancelActivityTask` decision
    /// and the activity future resolves as cancelled (the workflow completes with `[1]`).
    #[tokio::test]
    async fn test_cancel_started_activity_emits_request_cancel_decision() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "CancelActivityOnSignal",
            Box::new(CancelActivityOnSignalWorkflow),
        );

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1 scheduled the activity (id "0") and it started; the `cancel` signal
        // then arrives, so task 2 cancels the still-running activity.
        let events = vec![
            history_started("CancelActivityOnSignal", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            HistoryEvent {
                event_id: 7,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "cancel".to_string(),
                            input: Some(Vec::new()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(8, t2),
            decision_started(9, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task(
            "cancel-act-wf",
            "r1",
            "CancelActivityOnSignal",
            events,
            3,
            9,
        );
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "cancelling a started activity must not fail the workflow: {decisions:?}"
        );
        assert!(
            has_request_cancel_activity(&decisions, "0"),
            "a RequestCancelActivityTask decision must be emitted for the started activity: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the activity future must resolve as cancelled: {decisions:?}"
        );
    }

    /// AC #4 (cancel-after-started): replaying a history that already contains
    /// `ActivityTaskCanceled` matches — the workflow re-runs, observes the
    /// cancellation, and does *not* re-emit a `RequestCancelActivityTask` decision.
    #[tokio::test]
    async fn test_replay_cancel_after_started_does_not_reemit_cancel() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "CancelActivityOnSignal",
            Box::new(CancelActivityOnSignalWorkflow),
        );

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        let t3 = 4_000_000_000_000i64;

        // Full replay of a completed cancellation: the activity was scheduled (evt5)
        // and started (evt6), the signal arrived (evt7), the RequestCancelActivityTask
        // decision was made and recorded as ActivityTaskCancelRequested (evt11) then
        // ActivityTaskCanceled (evt12); now the final task re-runs the workflow.
        let events = vec![
            history_started("CancelActivityOnSignal", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            HistoryEvent {
                event_id: 7,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "cancel".to_string(),
                            input: Some(Vec::new()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(8, t2),
            decision_started(9, t2),
            decision_completed(10, t2),
            activity_cancel_requested(11, "0", t2),
            activity_canceled(12, 5, t2),
            decision_scheduled(13, t3),
            decision_started(14, t3),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task(
            "replay-cancel-after-wf",
            "r1",
            "CancelActivityOnSignal",
            events,
            9,
            14,
        );
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "replaying an ActivityTaskCanceled history must match, not fail: {decisions:?}"
        );
        assert!(
            !has_request_cancel_activity(&decisions, "0"),
            "a RequestCancelActivityTask already in history must not be re-emitted: {decisions:?}"
        );
        assert!(
            !has_schedule_activity(&decisions, "0"),
            "the already-scheduled activity must not be re-scheduled: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the replayed activity future must still resolve as cancelled: {decisions:?}"
        );
    }

    /// AC #4 (cancel-before-started): the activity was cancelled while scheduled but
    /// before it started running (no `ActivityTaskStarted` event). Full replay of the
    /// completed cancellation must still match and resolve the future as cancelled.
    #[tokio::test]
    async fn test_replay_cancel_before_started_does_not_reemit_cancel() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "CancelActivityOnSignal",
            Box::new(CancelActivityOnSignalWorkflow),
        );

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        let t3 = 4_000_000_000_000i64;

        // Full replay: activity scheduled (evt5) but never started; the signal arrived
        // (evt6); the cancel was requested and the activity canceled (evt11, evt12).
        let events = vec![
            history_started("CancelActivityOnSignal", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            HistoryEvent {
                event_id: 6,
                event_type: EventType::WorkflowExecutionSignaled,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(
                        crabdance_proto::shared::WorkflowExecutionSignaledEventAttributes {
                            signal_name: "cancel".to_string(),
                            input: Some(Vec::new()),
                            ..Default::default()
                        },
                    ),
                )),
                timestamp: t2,
                version: 0,
                task_id: 0,
            },
            decision_scheduled(7, t2),
            decision_started(8, t2),
            decision_completed(9, t2),
            activity_cancel_requested(10, "0", t2),
            activity_canceled(11, 5, t2),
            decision_scheduled(12, t3),
            decision_started(13, t3),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task(
            "replay-cancel-before-wf",
            "r1",
            "CancelActivityOnSignal",
            events,
            8,
            13,
        );
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "replaying a cancel-before-started history must match, not fail: {decisions:?}"
        );
        assert!(
            !has_request_cancel_activity(&decisions, "0"),
            "a RequestCancelActivityTask already in history must not be re-emitted: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the replayed activity future must still resolve as cancelled: {decisions:?}"
        );
    }

    fn cancel_requested(event_id: i64, ts: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::WorkflowExecutionCancelRequested,
            attributes: None,
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    /// Whether a `CancelWorkflowExecution` close decision is present (ADR 0004:
    /// a root result whose error `is_cancelled()` closes with this, not
    /// `FailWorkflowExecution`).
    fn has_cancel_workflow(decisions: &[Decision]) -> bool {
        decisions.iter().any(|d| {
            matches!(
                &d.attributes,
                Some(
                    crabdance_proto::shared::DecisionAttributes::CancelWorkflowExecutionDecisionAttributes(_)
                )
            )
        })
    }

    /// Awaits a plain (non-cancellable) activity and propagates its outcome with
    /// `?`. When the workflow is cancelled while the activity is in flight, the
    /// root scope cancels the activity; its future resolves cancelled and the `?`
    /// propagates the cancelled error, so the workflow closes as cancelled.
    #[derive(Clone)]
    struct AwaitActivityWorkflow;

    impl Workflow for AwaitActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let out = ctx
                    .execute_activity(
                        "slow_activity",
                        None,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await?;
                Ok(out)
            })
        }
    }

    /// ADR 0004: `WorkflowExecutionCancelRequested` cancels the root scope at its
    /// history-ordered position. An in-flight activity receives a
    /// `RequestCancelActivityTask`, and because the workflow propagates the
    /// resulting cancelled error, the run closes with `CancelWorkflowExecution`
    /// (not `FailWorkflowExecution`).
    #[tokio::test]
    async fn test_workflow_cancel_cancels_inflight_activity_and_closes_cancelled() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("AwaitActivity", Box::new(AwaitActivityWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1 scheduled the activity (id "0") and it started; the workflow was
        // then cancelled (evt7). Task 2 delivers the cancellation.
        let events = vec![
            history_started("AwaitActivity", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            cancel_requested(7, t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-cancel-act", "r1", "AwaitActivity", events, 3, 9);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            has_request_cancel_activity(&decisions, "0"),
            "the in-flight activity must receive a RequestCancelActivityTask: {decisions:?}"
        );
        assert!(
            has_cancel_workflow(&decisions),
            "a cancelled root must close with CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "a cancelled root must not close with FailWorkflowExecution: {decisions:?}"
        );
    }

    /// Awaits a plain activity but swallows the outcome and returns `Ok`. A
    /// workflow that ignores the cancellation completes normally (ADR 0004: the
    /// close decision follows the *error type* — `Ok` completes even after a
    /// cancel request).
    #[derive(Clone)]
    struct SwallowCancelWorkflow;

    impl Workflow for SwallowCancelWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let _ = ctx
                    .execute_activity(
                        "slow_activity",
                        None,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await;
                Ok(vec![42])
            })
        }
    }

    /// ADR 0004: a workflow that returns `Ok` after the cancel event completes
    /// normally (`CompleteWorkflowExecution`), never `CancelWorkflowExecution`.
    #[tokio::test]
    async fn test_workflow_swallows_cancel_completes_normally() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("SwallowCancel", Box::new(SwallowCancelWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        let events = vec![
            history_started("SwallowCancel", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            cancel_requested(7, t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-swallow-cancel", "r1", "SwallowCancel", events, 3, 9);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(
            complete_result(&decisions),
            Some(vec![42]),
            "a swallowed cancellation completes normally: {decisions:?}"
        );
        assert!(
            !has_cancel_workflow(&decisions),
            "returning Ok must not emit CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "returning Ok must not emit FailWorkflowExecution: {decisions:?}"
        );
    }

    /// Awaits `ctx.cancelled()` and then returns an explicit cancelled error.
    #[derive(Clone)]
    struct AwaitCancelledWorkflow;

    impl Workflow for AwaitCancelledWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                ctx.cancelled().await;
                Err(crate::registry::WorkflowError::cancelled())
            })
        }
    }

    /// ADR 0004: a workflow that observes cancellation via `ctx.cancelled()` and
    /// returns a cancelled error closes with `CancelWorkflowExecution` and no
    /// fail decision.
    #[tokio::test]
    async fn test_workflow_awaits_cancelled_then_closes_cancelled() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("AwaitCancelled", Box::new(AwaitCancelledWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        let events = vec![
            history_started("AwaitCancelled", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            cancel_requested(5, t2),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-await-cancelled", "r1", "AwaitCancelled", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            has_cancel_workflow(&decisions),
            "observing cancellation and returning a cancelled error must close with CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "a cancelled close must not emit FailWorkflowExecution: {decisions:?}"
        );
    }

    /// Awaits a registered local activity and propagates its outcome with `?`.
    /// When the workflow is cancelled while the local activity is in flight, the
    /// root scope requests its cancellation; it resolves cancelled and the `?`
    /// propagates, so the workflow closes as cancelled.
    #[derive(Clone)]
    struct AwaitLocalActivityWorkflow;

    impl Workflow for AwaitLocalActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let out = ctx
                    .execute_local_activity(
                        "slow_la",
                        None,
                        crabdance_workflow::LocalActivityOptions {
                            schedule_to_close_timeout: Duration::from_secs(60),
                            retry_policy: None,
                        },
                    )
                    .await?;
                Ok(out)
            })
        }
    }

    /// A cancelled local activity's `CanceledError` marker as it appears in
    /// recorded history (Go's `localActivityMarkerData` with `errReasonCanceled`),
    /// encoded through the default converter the executor replays with.
    fn local_activity_cancelled_marker(event_id: i64, activity_id: &str, ts: i64) -> HistoryEvent {
        use crabdance_workflow::local_activity::{
            encode_local_activity_marker, LocalActivityMarkerData, LOCAL_ACTIVITY_MARKER_NAME,
        };
        let marker = LocalActivityMarkerData::failure(
            activity_id.to_string(),
            "slow_la".to_string(),
            crabdance_core::ERR_REASON_CANCELED.to_string(),
            None,
            chrono::DateTime::from_timestamp_nanos(ts),
            0,
            None,
        );
        let details = encode_local_activity_marker(&crabdance_core::JsonDataConverter, &marker)
            .expect("encode cancelled local activity marker");
        HistoryEvent {
            event_id,
            event_type: EventType::MarkerRecorded,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                crabdance_proto::shared::MarkerRecordedEventAttributes {
                    marker_name: LOCAL_ACTIVITY_MARKER_NAME.to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: event_id - 1,
                    ..Default::default()
                },
            ))),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    /// The `errReason` of the first recorded `LocalActivity` marker decision, if
    /// any — used to assert a cancelled local activity recorded a `CanceledError`.
    fn local_activity_marker_reason(decisions: &[Decision]) -> Option<String> {
        use crabdance_workflow::local_activity::{
            decode_local_activity_marker, LOCAL_ACTIVITY_MARKER_NAME,
        };
        decisions.iter().find_map(|d| match &d.attributes {
            Some(crabdance_proto::shared::DecisionAttributes::RecordMarkerDecisionAttributes(
                a,
            )) if a.marker_name == LOCAL_ACTIVITY_MARKER_NAME => {
                let details = a.details.clone().unwrap_or_default();
                decode_local_activity_marker(&details)
                    .ok()
                    .and_then(|m| m.err_reason)
            }
            _ => None,
        })
    }

    /// ADR 0004 / Go `RequestCancelLocalActivity`: a `WorkflowExecutionCancelRequested`
    /// cancels the root scope, which cancels an in-flight local activity. The
    /// cancelled attempt is recorded as a `CanceledError` local-activity marker
    /// (through the normal completion path, so replay stays deterministic) and,
    /// because the workflow propagates the cancelled error, the run closes with
    /// `CancelWorkflowExecution`.
    #[tokio::test]
    async fn test_workflow_cancel_cancels_inflight_local_activity_records_cancelled_marker() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("AwaitLocalActivity", Box::new(AwaitLocalActivityWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The workflow scheduled a local activity (id "0"); before it completed the
        // workflow was cancelled (evt5). Task 2 delivers the cancellation.
        let events = vec![
            history_started("AwaitLocalActivity", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            cancel_requested(5, t2),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-cancel-la", "r1", "AwaitLocalActivity", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(
            local_activity_marker_reason(&decisions).as_deref(),
            Some(crabdance_core::ERR_REASON_CANCELED),
            "a cancelled local activity must record a CanceledError marker: {decisions:?}"
        );
        assert!(
            has_cancel_workflow(&decisions),
            "a cancelled root must close with CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "a cancelled root must not close with FailWorkflowExecution: {decisions:?}"
        );
    }

    /// Replaying a history whose local activity completed as cancelled (a
    /// `CanceledError` marker) must reconstruct the cancelled error deterministically
    /// and close with `CancelWorkflowExecution`, with no non-determinism / fail
    /// decision — the record→replay round trip for the live test above.
    #[tokio::test]
    async fn test_replay_cancelled_local_activity_marker_closes_cancelled() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("AwaitLocalActivity", Box::new(AwaitLocalActivityWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        let events = vec![
            history_started("AwaitLocalActivity", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            // The local activity (id "0") completed as cancelled on task 1.
            local_activity_cancelled_marker(5, "0", t1),
            cancel_requested(6, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-replay-la", "r1", "AwaitLocalActivity", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            has_cancel_workflow(&decisions),
            "a replayed cancelled local-activity marker must close with CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "replay must not diverge into FailWorkflowExecution: {decisions:?}"
        );
    }

    /// Awaits two plain activities in flight simultaneously, created in a known
    /// order (id "0" then id "1"). When the workflow is cancelled the root scope
    /// cancels both in creation order; both futures resolve cancelled and the
    /// propagated cancelled error closes the workflow as cancelled.
    #[derive(Clone)]
    struct AwaitTwoActivitiesWorkflow;

    impl Workflow for AwaitTwoActivitiesWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let first = ctx.execute_activity(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions::default(),
                );
                let second = ctx.execute_activity(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions::default(),
                );
                // Both futures are in flight (both schedule decisions submitted) by
                // the time `join` has polled each once, so a cancel finds two live
                // operations.
                let (r0, r1) = futures::future::join(first, second).await;
                r0?;
                r1?;
                Ok(Vec::new())
            })
        }
    }

    /// The ordered position of a `RequestCancelActivityTask` for `activity_id`.
    fn request_cancel_activity_pos(decisions: &[Decision], activity_id: &str) -> Option<usize> {
        decisions.iter().position(|d| match &d.attributes {
            Some(
                crabdance_proto::shared::DecisionAttributes::RequestCancelActivityTaskDecisionAttributes(
                    a,
                ),
            ) => a.activity_id == activity_id,
            _ => false,
        })
    }

    /// An `ActivityTaskCanceled` event with explicit scheduled/started ids (the
    /// `activity_canceled` helper assumes `started == scheduled + 1`, which does
    /// not hold when two activities are scheduled back to back).
    fn activity_canceled_ids(
        event_id: i64,
        scheduled_event_id: i64,
        started_event_id: i64,
        ts: i64,
    ) -> HistoryEvent {
        HistoryEvent {
            event_id,
            event_type: EventType::ActivityTaskCanceled,
            attributes: Some(EventAttributes::ActivityTaskCanceledEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskCanceledEventAttributes {
                        latest_cancel_requested_event_id: event_id - 1,
                        scheduled_event_id,
                        started_event_id,
                        ..Default::default()
                    },
                ),
            )),
            timestamp: ts,
            version: 0,
            task_id: 0,
        }
    }

    /// ADR 0004 (replay determinism for the creation-order cascade): a workflow
    /// with two activities in flight, cancelled by `WorkflowExecutionCancelRequested`,
    /// emits the two `RequestCancelActivityTask` decisions in creation order
    /// followed by `CancelWorkflowExecution` — and re-executing the completed
    /// history (replay path) diverges nowhere and re-emits no recorded cancel.
    #[tokio::test]
    async fn test_workflow_cancel_cascades_activities_in_creation_order() {
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Phase 1 — live cancel. Task 1 scheduled both activities (ids "0" then
        // "1", creation order) and both started; the workflow was then cancelled
        // (evt9). Task 2 delivers the cancellation.
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("AwaitTwoActivities", Box::new(AwaitTwoActivitiesWorkflow));
        let live_events = vec![
            history_started("AwaitTwoActivities", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_scheduled(6, "1", "slow_activity", t1),
            activity_started(7, 5, t1),
            activity_started(8, 6, t1),
            cancel_requested(9, t2),
            decision_scheduled(10, t2),
            decision_started(11, t2),
        ];
        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-cascade", "r1", "AwaitTwoActivities", live_events, 3, 11);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        let pos0 = request_cancel_activity_pos(&decisions, "0")
            .expect("activity 0 must receive a RequestCancelActivityTask");
        let pos1 = request_cancel_activity_pos(&decisions, "1")
            .expect("activity 1 must receive a RequestCancelActivityTask");
        assert!(
            pos0 < pos1,
            "cancel decisions must be emitted in creation order (0 before 1): {decisions:?}"
        );
        let close_pos = decisions
            .iter()
            .position(|d| {
                matches!(
                    &d.attributes,
                    Some(crabdance_proto::shared::DecisionAttributes::CancelWorkflowExecutionDecisionAttributes(_))
                )
            })
            .expect("a cancelled root must close with CancelWorkflowExecution");
        assert!(
            pos1 < close_pos,
            "both cancel decisions must precede CancelWorkflowExecution: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "a cancelled root must not close with FailWorkflowExecution: {decisions:?}"
        );

        // Phase 2 — replay determinism. Extend the history with the recorded
        // outcome of task 2 (the two cancel requests + both activities canceled)
        // and close it as WorkflowExecutionCanceled, then re-execute the final
        // decision task from scratch. The re-execution must diverge nowhere and
        // must not re-emit any cancel already in history.
        let t3 = 4_000_000_000_000i64;
        let registry2 = Arc::new(WorkflowRegistry::new());
        registry2.register_workflow("AwaitTwoActivities", Box::new(AwaitTwoActivitiesWorkflow));
        let replay_events = vec![
            history_started("AwaitTwoActivities", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_scheduled(6, "1", "slow_activity", t1),
            activity_started(7, 5, t1),
            activity_started(8, 6, t1),
            cancel_requested(9, t2),
            decision_scheduled(10, t2),
            decision_started(11, t2),
            decision_completed(12, t2),
            activity_cancel_requested(13, "0", t2),
            activity_cancel_requested(14, "1", t2),
            activity_canceled_ids(15, 5, 7, t2),
            activity_canceled_ids(16, 6, 8, t2),
            decision_scheduled(17, t3),
            decision_started(18, t3),
        ];
        let executor2 = make_executor(registry2, WorkerOptions::default());
        let replay_task = decision_task(
            "wf-cascade",
            "r2",
            "AwaitTwoActivities",
            replay_events,
            11,
            18,
        );
        let (replay_decisions, _, _) = executor2.execute_decision_task(replay_task).await.unwrap();

        assert!(
            fail_reason(&replay_decisions).is_none(),
            "replaying the completed cancel history must not diverge/fail: {replay_decisions:?}"
        );
        assert!(
            request_cancel_activity_pos(&replay_decisions, "0").is_none(),
            "cancel for activity 0 is already recorded and must not be re-emitted: {replay_decisions:?}"
        );
        assert!(
            request_cancel_activity_pos(&replay_decisions, "1").is_none(),
            "cancel for activity 1 is already recorded and must not be re-emitted: {replay_decisions:?}"
        );
        assert!(
            !has_schedule_activity(&replay_decisions, "0")
                && !has_schedule_activity(&replay_decisions, "1"),
            "already-scheduled activities must not be re-scheduled on replay: {replay_decisions:?}"
        );
        assert!(
            has_cancel_workflow(&replay_decisions),
            "the replayed cancelled root must close with CancelWorkflowExecution: {replay_decisions:?}"
        );
    }

    /// Awaits a single activity scheduled with `wait_for_cancellation: true`:
    /// after a cancel request its future must stay pending until the activity's
    /// terminal event arrives.
    #[derive(Clone)]
    struct AwaitWaitForCancellationActivityWorkflow;

    impl Workflow for AwaitWaitForCancellationActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                ctx.execute_activity(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions {
                        wait_for_cancellation: true,
                        ..Default::default()
                    },
                )
                .await?;
                Ok(Vec::new())
            })
        }
    }

    /// ADR 0004, `wait_for_cancellation: true` across decision tasks: the cancel
    /// task emits the cancel request but does NOT close the workflow (the await
    /// holds for the terminal event); the follow-up task carrying the recorded
    /// `ActivityTaskCanceled` resolves the await and closes as cancelled.
    /// Regression test for the delivery-released result being deadlocked behind
    /// the replay clock's boundary gate.
    #[tokio::test]
    async fn test_wait_for_cancellation_activity_resolves_on_terminal_event_task() {
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Phase 1 — the cancel task: the cancel request is emitted, but the
        // workflow must not close (it waits for the activity's terminal event).
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "AwaitWaitCancel",
            Box::new(AwaitWaitForCancellationActivityWorkflow),
        );
        let live_events = vec![
            history_started("AwaitWaitCancel", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            cancel_requested(7, t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
        ];
        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-wait-cancel", "r1", "AwaitWaitCancel", live_events, 3, 9);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            request_cancel_activity_pos(&decisions, "0").is_some(),
            "the in-flight activity must receive a RequestCancelActivityTask: {decisions:?}"
        );
        assert!(
            !has_cancel_workflow(&decisions) && fail_reason(&decisions).is_none(),
            "wait_for_cancellation must hold the workflow open until the terminal \
             event — no close decision yet: {decisions:?}"
        );

        // Phase 2 — the terminal-event task: the recorded ActivityTaskCanceled
        // resolves the await (released by cancellation delivery, past the
        // boundary gate) and the propagated cancelled error closes the workflow.
        let t3 = 4_000_000_000_000i64;
        let registry2 = Arc::new(WorkflowRegistry::new());
        registry2.register_workflow(
            "AwaitWaitCancel",
            Box::new(AwaitWaitForCancellationActivityWorkflow),
        );
        let terminal_events = vec![
            history_started("AwaitWaitCancel", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            cancel_requested(7, t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
            decision_completed(10, t2),
            activity_cancel_requested(11, "0", t2),
            activity_canceled_ids(12, 5, 6, t2),
            decision_scheduled(13, t3),
            decision_started(14, t3),
        ];
        let executor2 = make_executor(registry2, WorkerOptions::default());
        let terminal_task = decision_task(
            "wf-wait-cancel",
            "r2",
            "AwaitWaitCancel",
            terminal_events,
            9,
            14,
        );
        let (terminal_decisions, _, _) = executor2
            .execute_decision_task(terminal_task)
            .await
            .unwrap();

        assert!(
            request_cancel_activity_pos(&terminal_decisions, "0").is_none(),
            "the recorded cancel request must not be re-emitted: {terminal_decisions:?}"
        );
        assert!(
            has_cancel_workflow(&terminal_decisions),
            "the resolved cancelled await must close the workflow as cancelled: {terminal_decisions:?}"
        );
        assert!(
            fail_reason(&terminal_decisions).is_none(),
            "no FailWorkflowExecution on the cancelled close: {terminal_decisions:?}"
        );
    }

    /// ADR 0004, duplicate-cancel guard: a decision task arriving *between* the
    /// recorded cancel request (`ActivityTaskCancelRequested`) and the activity's
    /// terminal event must not re-emit `RequestCancelActivityTask` — the folded
    /// cancel-requested event drives the machine to `CancellationDecisionSent`,
    /// so the re-execution's cancel is a no-op.
    #[tokio::test]
    async fn test_recorded_cancel_request_is_not_reemitted_before_terminal_event() {
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        let t3 = 4_000_000_000_000i64;

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "AwaitWaitCancel",
            Box::new(AwaitWaitForCancellationActivityWorkflow),
        );
        let events = vec![
            history_started("AwaitWaitCancel", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "slow_activity", t1),
            activity_started(6, 5, t1),
            cancel_requested(7, t2),
            decision_scheduled(8, t2),
            decision_started(9, t2),
            decision_completed(10, t2),
            activity_cancel_requested(11, "0", t2),
            // No terminal event for the activity yet; a fresh decision task
            // arrives regardless (full re-execution, cache miss).
            decision_scheduled(12, t3),
            decision_started(13, t3),
        ];
        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("wf-mid-cancel", "r1", "AwaitWaitCancel", events, 9, 13);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            request_cancel_activity_pos(&decisions, "0").is_none(),
            "the cancel request already in history must not be re-emitted: {decisions:?}"
        );
        assert!(
            !has_schedule_activity(&decisions, "0"),
            "the activity must not be re-scheduled: {decisions:?}"
        );
        assert!(
            !has_cancel_workflow(&decisions) && fail_reason(&decisions).is_none(),
            "still waiting on the terminal event — no close decision: {decisions:?}"
        );
    }

    /// Schedules a cancellable activity and immediately cancels it within the same
    /// decision task, before the schedule decision is sent. Used for AC #2.
    #[derive(Clone)]
    struct ScheduleThenCancelActivityWorkflow;

    impl Workflow for ScheduleThenCancelActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let activity = ctx.execute_activity_cancellable(
                    "slow_activity",
                    None,
                    crabdance_core::ActivityOptions {
                        wait_for_cancellation: false,
                        ..Default::default()
                    },
                );
                let handle = activity.cancel_handle();
                // Poll the schedule once (registering the decision as Created), then
                // cancel it in the same task before it is sent to the server.
                let cancelled = {
                    let mut activity = Box::pin(activity);
                    let poll_once = futures::future::poll_fn(|cx| {
                        let _ = activity.as_mut().poll(cx);
                        std::task::Poll::Ready(())
                    });
                    poll_once.await;
                    handle.cancel();
                    matches!(activity.await, Err(ref e) if e.is_cancelled())
                };
                Ok(vec![cancelled as u8])
            })
        }
    }

    /// AC #2: cancelling an activity before its `ScheduleActivityTask` decision is sent
    /// produces no net activity decisions — the state machine goes `Created -> Completed`
    /// and emits neither `ScheduleActivityTask` nor `RequestCancelActivityTask`.
    #[tokio::test]
    async fn test_cancel_before_schedule_sent_produces_no_net_activity_decisions() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow(
            "ScheduleThenCancelActivity",
            Box::new(ScheduleThenCancelActivityWorkflow),
        );

        let t1 = 2_000_000_000_000i64;

        // A fresh first decision task (not replaying).
        let events = vec![
            history_started("ScheduleThenCancelActivity", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task(
            "no-net-wf",
            "r1",
            "ScheduleThenCancelActivity",
            events,
            0,
            3,
        );
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "cancel-before-send must not fail the workflow: {decisions:?}"
        );
        assert!(
            !has_schedule_activity(&decisions, "0"),
            "a cancelled-before-send activity must not emit ScheduleActivityTask: {decisions:?}"
        );
        assert!(
            !has_request_cancel_activity(&decisions, "0"),
            "a never-sent activity must not emit RequestCancelActivityTask: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![1]),
            "the activity future must resolve as cancelled: {decisions:?}"
        );
    }

    #[tokio::test]
    async fn test_unresolved_removed_decision_is_exempt_until_it_resolves() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("NoActivityWf", Box::new(CompletesImmediatelyWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The recorded activity is still in flight (no completion event). The
        // engine cannot tell a removed decision from a lazily-submitted future
        // this replay never polled, so the unclaimed machine is exempt; the
        // divergence is reported once the completion lands in history
        // (test_missing_replay_decision_is_detected_on_production_path).
        let events = vec![
            history_started("NoActivityWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("exempt-wf", "r1", "NoActivityWf", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            fail_reason(&decisions).is_none(),
            "an unresolved machine must not be flagged: {decisions:?}"
        );
        assert_eq!(complete_result(&decisions), Some(Vec::new()));
    }

    /// Schedules `other_activity` — same deterministic sequence id as the
    /// recorded `test_activity`, different type.
    #[derive(Clone)]
    struct RenamedActivityWorkflow;

    impl Workflow for RenamedActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let res = ctx
                    .execute_activity(
                        "other_activity",
                        None,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await?;
                Ok(res)
            })
        }
    }

    #[tokio::test]
    async fn test_changed_activity_type_under_same_id_is_detected_in_flight() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("RenamedWf", Box::new(RenamedActivityWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The recorded execution scheduled `test_activity` under sequence id
        // "0"; the activity is still in flight (no completion). The code now
        // schedules `other_activity`, which collides with the same id and
        // would previously be silently absorbed.
        let events = vec![
            history_started("RenamedWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let executor = make_executor(registry, fail_workflow_options());
        let task = decision_task("rename-wf", "r1", "RenamedWf", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        let reason = fail_reason(&decisions)
            .expect("a changed activity type under the same id must fail the workflow");
        assert!(
            reason.contains("Non-deterministic") && reason.contains("mismatch"),
            "failure reason should identify the attribute mismatch, got: {reason}"
        );
    }

    #[tokio::test]
    async fn test_changed_activity_type_under_same_id_is_detected_when_completed() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("RenamedWf", Box::new(RenamedActivityWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Same divergence, but the recorded activity already completed — the
        // cached result would previously be served without ever comparing the
        // activity type.
        let events = vec![
            history_started("RenamedWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_completed(6, 5, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        let executor = make_executor(registry, fail_workflow_options());
        let task = decision_task("rename-wf2", "r1", "RenamedWf", events, 3, 8);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        let reason = fail_reason(&decisions)
            .expect("a changed activity type under the same id must fail the workflow");
        assert!(
            reason.contains("Non-deterministic") && reason.contains("mismatch"),
            "failure reason should identify the attribute mismatch, got: {reason}"
        );
    }

    #[tokio::test]
    async fn test_in_flight_activity_is_not_flagged_as_missing() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // The activity is scheduled but not completed; the code still schedules
        // it, so the suppressed duplicate claims the machine and the workflow
        // blocks without failing or re-scheduling.
        let events = vec![
            history_started("TestWorkflow", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let executor = make_executor(registry, WorkerOptions::default());
        let task = decision_task("inflight-wf", "r1", "TestWorkflow", events, 3, 7);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            decisions.is_empty(),
            "an in-flight decision the code still emits must produce no decisions: {decisions:?}"
        );
    }

    #[tokio::test]
    async fn test_query_only_task_is_not_flagged() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        let events = vec![
            history_started("TestWorkflow", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ];

        let mut task = decision_task("query-wf", "r1", "TestWorkflow", events, 3, 7);
        task.queries = Some(HashMap::from([(
            "q1".to_string(),
            crabdance_proto::WorkflowQuery {
                query_type: "unknown".to_string(),
                query_args: None,
            },
        )]));

        let executor = make_executor(registry, WorkerOptions::default());
        let (decisions, query_results, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            decisions.is_empty(),
            "a query task over an in-flight replay must not flag non-determinism: {decisions:?}"
        );
        assert_eq!(query_results.len(), 1, "the query must still be answered");
    }

    /// A direct (legacy) query task must be counted under the `cadence_query_task_*`
    /// series and must NOT touch the `cadence_decision_task_*` series — a query is
    /// not a decision task (issue #134). Uses a thread-local debugging recorder and a
    /// current-thread runtime so every emission lands on the recorder's thread.
    #[test]
    fn test_direct_query_task_records_query_metrics_not_decision() {
        use metrics_util::debugging::DebuggingRecorder;

        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();

        metrics::with_local_recorder(&recorder, || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let registry = Arc::new(WorkflowRegistry::new());
                registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

                let t1 = 2_000_000_000_000i64;
                let t2 = 3_000_000_000_000i64;

                // Same clean history the consistent-query test replays, so the task
                // succeeds and we exercise the COMPLETED (not FAILED) exit path.
                let events = vec![
                    history_started("TestWorkflow", t1),
                    decision_scheduled(2, t1),
                    decision_started(3, t1),
                    decision_completed(4, t1),
                    activity_scheduled(5, "0", "test_activity", t1),
                    decision_scheduled(6, t2),
                    decision_started(7, t2),
                ];

                let mut task = decision_task("query-wf", "r1", "TestWorkflow", events, 3, 7);
                // A direct query arrives on the singular `query` field.
                task.query = Some(crabdance_proto::WorkflowQuery {
                    query_type: "unknown".to_string(),
                    query_args: None,
                });

                let executor = make_executor(registry, WorkerOptions::default());
                executor
                    .execute_query_task(task)
                    .await
                    .expect("direct query task should succeed");
            });
        });

        let names: Vec<String> = snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .map(|(ck, _, _, _)| ck.key().name().to_string())
            .collect();

        assert!(
            names
                .iter()
                .any(|n| n == crate::metrics::QUERY_TASK_STARTED),
            "direct query must increment the query-task started counter; saw {names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n == crate::metrics::QUERY_TASK_COMPLETED),
            "direct query must increment the query-task completed counter; saw {names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n == crate::metrics::QUERY_TASK_LATENCY),
            "direct query must record query-task latency; saw {names:?}"
        );
        assert!(
            !names.iter().any(|n| {
                n == crate::metrics::DECISION_TASK_STARTED
                    || n == crate::metrics::DECISION_TASK_COMPLETED
                    || n == crate::metrics::DECISION_TASK_FAILED
                    || n == crate::metrics::DECISION_TASK_LATENCY
            }),
            "direct query must NOT touch any decision-task metric; saw {names:?}"
        );
    }

    #[tokio::test]
    async fn test_completed_activity_replay_is_not_flagged() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        let task2_events = vec![
            history_started("TestWorkflow", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_completed(6, 5, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];

        // Sticky path: task 1 schedules the activity live, task 2 reuses the
        // cached engine and consumes the recorded result.
        let executor = make_executor(registry.clone(), WorkerOptions::default());
        let task1_events = vec![
            history_started("TestWorkflow", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let task1 = decision_task("done-wf", "r1", "TestWorkflow", task1_events, 0, 3);
        let (decisions1, _, _) = executor.execute_decision_task(task1).await.unwrap();
        assert!(
            decisions1
                .iter()
                .any(|d| d.decision_type
                    == crabdance_proto::shared::DecisionType::ScheduleActivityTask),
            "the first task schedules the activity live"
        );

        let task2 = decision_task("done-wf", "r1", "TestWorkflow", task2_events.clone(), 3, 8);
        let (decisions2, _, _) = executor.execute_decision_task(task2).await.unwrap();
        assert_eq!(
            complete_result(&decisions2),
            Some(vec![1, 2, 3]),
            "sticky replay must complete with the recorded result, got: {decisions2:?}"
        );
        assert!(fail_reason(&decisions2).is_none());

        // Post-eviction full replay: a fresh executor consumes the whole
        // history; the consume-side claim must cover the completed activity.
        let executor2 = make_executor(registry, WorkerOptions::default());
        let task2_again = decision_task("done-wf", "r1", "TestWorkflow", task2_events, 3, 8);
        let (decisions3, _, _) = executor2.execute_decision_task(task2_again).await.unwrap();
        assert_eq!(
            complete_result(&decisions3),
            Some(vec![1, 2, 3]),
            "full replay must complete with the recorded result, got: {decisions3:?}"
        );
        assert!(fail_reason(&decisions3).is_none());
    }

    /// Records the `is_replaying` flag each interceptor invocation observes.
    struct ReplayCaptureInterceptor {
        seen: Mutex<Vec<bool>>,
    }

    impl crabdance_core::Interceptor for ReplayCaptureInterceptor {
        fn before(&self, ctx: &InterceptorContext) -> crabdance_core::CadenceResult<()> {
            self.seen.lock().unwrap().push(ctx.is_replaying);
            Ok(())
        }
    }

    #[tokio::test]
    async fn test_interceptor_context_reflects_replay_state() {
        let interceptor = Arc::new(ReplayCaptureInterceptor {
            seen: Mutex::new(Vec::new()),
        });
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TwoTimeReads", Box::new(TwoTimeReadsWorkflow));

        let options = WorkerOptions {
            interceptors: vec![interceptor.clone()],
            ..Default::default()
        };
        let executor = make_executor(registry, options);

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // First-ever decision task: nothing to replay.
        let task1_events = vec![
            history_started("TwoTimeReads", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let task1 = decision_task("icpt-wf", "r1", "TwoTimeReads", task1_events, 0, 3);
        executor.execute_decision_task(task1).await.unwrap();

        // Second decision task replays the first segment.
        let task2_events = vec![
            history_started("TwoTimeReads", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            timer_started(5, "0", t1),
            timer_fired(6, 5, "0", t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];
        let task2 = decision_task("icpt-wf", "r1", "TwoTimeReads", task2_events, 3, 8);
        executor.execute_decision_task(task2).await.unwrap();

        assert_eq!(
            *interceptor.seen.lock().unwrap(),
            vec![false, true],
            "interceptor must observe live on the first task and replaying afterwards"
        );
    }

    fn test_header(key: &str, value: &[u8]) -> crabdance_proto::shared::Header {
        let mut fields = HashMap::new();
        fields.insert(key.to_string(), value.to_vec());
        crabdance_proto::shared::Header { fields }
    }

    #[test]
    fn test_build_start_child_workflow_attrs_carries_all_options() {
        let mut memo = HashMap::new();
        memo.insert("memo-key".to_string(), b"memo-value".to_vec());
        let mut search = HashMap::new();
        search.insert("sa-key".to_string(), b"sa-value".to_vec());

        let cmd = StartChildWorkflowCommand {
            workflow_id: "child-wf".to_string(),
            workflow_type: "ChildType".to_string(),
            args: Some(b"input".to_vec()),
            options: crabdance_core::ChildWorkflowOptions {
                domain: Some("child-domain".to_string()),
                workflow_id: "child-wf".to_string(),
                task_list: Some("child-list".to_string()),
                retry_policy: None,
                cron_schedule: Some("* * * * *".to_string()),
                execution_start_to_close_timeout: Duration::from_secs(30),
                task_start_to_close_timeout: Duration::from_secs(10),
                wait_for_cancellation: false,
                workflow_id_reuse_policy: crabdance_core::WorkflowIdReusePolicy::RejectDuplicate,
                parent_close_policy: crabdance_core::ParentClosePolicy::Abandon,
                memo: Some(memo),
                search_attributes: Some(search),
            },
        };

        let header = test_header("traceparent", b"00-trace-01");
        let attrs = build_start_child_workflow_attrs(&cmd, Some(header.clone()));

        assert_eq!(attrs.domain, "child-domain");
        assert_eq!(attrs.workflow_id, "child-wf");
        assert_eq!(
            attrs.parent_close_policy,
            Some(crabdance_proto::shared::ParentClosePolicy::Abandon)
        );
        assert_eq!(
            attrs.workflow_id_reuse_policy,
            Some(crabdance_proto::shared::WorkflowIdReusePolicy::RejectDuplicate)
        );
        assert_eq!(
            attrs.memo.as_ref().unwrap().fields.get("memo-key"),
            Some(&b"memo-value".to_vec())
        );
        assert_eq!(
            attrs
                .search_attributes
                .as_ref()
                .unwrap()
                .indexed_fields
                .get("sa-key"),
            Some(&b"sa-value".to_vec())
        );
        assert_eq!(attrs.header, Some(header));
    }

    #[test]
    fn test_build_start_child_workflow_attrs_uses_defaults() {
        let cmd = StartChildWorkflowCommand {
            workflow_id: "child-wf".to_string(),
            workflow_type: "ChildType".to_string(),
            args: None,
            options: crabdance_core::ChildWorkflowOptions::default(),
        };

        let attrs = build_start_child_workflow_attrs(&cmd, None);

        // Policies are always sent (Go parity), defaulting to the option defaults.
        assert_eq!(
            attrs.parent_close_policy,
            Some(crabdance_proto::shared::ParentClosePolicy::Terminate)
        );
        assert_eq!(
            attrs.workflow_id_reuse_policy,
            Some(crabdance_proto::shared::WorkflowIdReusePolicy::AllowDuplicateFailedOnly)
        );
        assert!(attrs.memo.is_none());
        assert!(attrs.search_attributes.is_none());
        assert!(attrs.header.is_none());
    }

    #[test]
    fn test_build_continue_as_new_attrs_carries_all_options() {
        let cmd = ContinueAsNewWorkflowCommand {
            workflow_type: "NextRun".to_string(),
            input: Some(b"next-input".to_vec()),
            options: crabdance_workflow::context::ContinueAsNewOptions {
                task_list: "can-list".to_string(),
                execution_start_to_close_timeout: Duration::from_secs(60),
                task_start_to_close_timeout: Duration::from_secs(20),
                retry_policy: None,
                cron_schedule: Some("0 * * * *".to_string()),
                memo: Some(vec![("memo-key".to_string(), b"memo-value".to_vec())]),
                search_attributes: Some(vec![("sa-key".to_string(), b"sa-value".to_vec())]),
            },
        };

        let header = test_header("traceparent", b"00-trace-02");
        // Provide inherited values too, to prove explicit options win over them.
        let attrs = build_continue_as_new_attrs(
            cmd,
            Some(header.clone()),
            Some(HashMap::from([(
                "memo-key".to_string(),
                b"inherited-memo".to_vec(),
            )])),
            Some(HashMap::from([(
                "sa-key".to_string(),
                b"inherited-sa".to_vec(),
            )])),
        );

        assert_eq!(attrs.input, Some(b"next-input".to_vec()));
        assert_eq!(
            attrs.memo.as_ref().unwrap().fields.get("memo-key"),
            Some(&b"memo-value".to_vec())
        );
        assert_eq!(
            attrs
                .search_attributes
                .as_ref()
                .unwrap()
                .indexed_fields
                .get("sa-key"),
            Some(&b"sa-value".to_vec())
        );
        assert_eq!(attrs.header, Some(header));
    }

    #[test]
    fn test_build_continue_as_new_attrs_uses_defaults() {
        let cmd = ContinueAsNewWorkflowCommand {
            workflow_type: "NextRun".to_string(),
            input: None,
            options: crabdance_workflow::context::ContinueAsNewOptions::default(),
        };

        let attrs = build_continue_as_new_attrs(cmd, None, None, None);

        assert!(attrs.memo.is_none());
        assert!(attrs.search_attributes.is_none());
        assert!(attrs.header.is_none());
    }

    #[test]
    fn test_build_continue_as_new_attrs_inherits_when_options_omit() {
        // Options carry no memo / search attributes, so the current run's values
        // (as they would come from `WorkflowInfo`) are carried forward — Go parity.
        let cmd = ContinueAsNewWorkflowCommand {
            workflow_type: "NextRun".to_string(),
            input: None,
            options: crabdance_workflow::context::ContinueAsNewOptions::default(),
        };

        let attrs = build_continue_as_new_attrs(
            cmd,
            None,
            Some(HashMap::from([(
                "memo-key".to_string(),
                b"inherited-memo".to_vec(),
            )])),
            Some(HashMap::from([(
                "sa-key".to_string(),
                b"inherited-sa".to_vec(),
            )])),
        );

        assert_eq!(
            attrs.memo.as_ref().unwrap().fields.get("memo-key"),
            Some(&b"inherited-memo".to_vec())
        );
        assert_eq!(
            attrs
                .search_attributes
                .as_ref()
                .unwrap()
                .indexed_fields
                .get("sa-key"),
            Some(&b"inherited-sa".to_vec())
        );
    }

    /// Inserts a live (non-terminal) engine into the sticky cache under the
    /// given key so a test can assert a later task evicts it. The engine is a
    /// fresh `ReplayEngine`, equivalent to a first-poll state.
    fn seed_sticky_entry(
        cache: &WorkflowCache,
        workflow_id: &str,
        run_id: &str,
    ) -> WorkflowExecutionKey {
        seed_sticky_entry_with_boundary(cache, workflow_id, run_id, 0)
    }

    /// Like [`seed_sticky_entry`] but stamps the cached entry with an explicit
    /// `last_event_id` boundary, so a test can drive the stale-cache path (#139)
    /// where an incoming task's first event does not follow the boundary.
    fn seed_sticky_entry_with_boundary(
        cache: &WorkflowCache,
        workflow_id: &str,
        run_id: &str,
        last_event_id: i64,
    ) -> WorkflowExecutionKey {
        let key = WorkflowExecutionKey {
            workflow_id: workflow_id.to_string(),
            run_id: run_id.to_string(),
        };
        let info = crabdance_core::WorkflowInfo {
            workflow_execution: crabdance_core::WorkflowExecution {
                workflow_id: workflow_id.to_string(),
                run_id: run_id.to_string(),
            },
            workflow_type: crabdance_core::WorkflowType {
                name: "Seed".to_string(),
            },
            task_list: "test-list".to_string(),
            start_time: chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap(),
            execution_start_to_close_timeout: Duration::from_secs(60),
            task_start_to_close_timeout: Duration::from_secs(10),
            attempt: 0,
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
        };
        let execution = super::WorkflowExecution {
            engine: Arc::new(Mutex::new(ReplayEngine::new())),
            workflow_info: info,
            args: None,
            propagation_seed: crabdance_core::PropagationContext::new(),
        };
        cache.insert(
            key.clone(),
            CachedWorkflow {
                execution: Arc::new(Mutex::new(execution)),
                last_event_id,
            },
        );
        key
    }

    /// Builds the standard divergent history: the recorded execution scheduled
    /// an activity where `DivergentWorkflow` now starts a timer.
    fn divergent_events() -> Vec<HistoryEvent> {
        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        vec![
            history_started("DivergentWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            decision_scheduled(6, t2),
            decision_started(7, t2),
        ]
    }

    /// A terminal decision (here, normal completion) must evict the sticky cache
    /// entry so a follow-up task replays from scratch rather than resuming a
    /// finished engine.
    #[tokio::test]
    async fn test_completing_workflow_evicts_sticky_cache() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("NoActivityWf", Box::new(CompletesImmediatelyWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());

        let t1 = 2_000_000_000_000i64;
        let events = vec![
            history_started("NoActivityWf", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let key = WorkflowExecutionKey {
            workflow_id: "done-wf".to_string(),
            run_id: "r1".to_string(),
        };
        let task = decision_task("done-wf", "r1", "NoActivityWf", events, 0, 3);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            decisions.iter().any(is_terminal_workflow_decision),
            "workflow should complete with a terminal decision: {decisions:?}"
        );
        assert!(
            cache.get(&key).is_none(),
            "a completed workflow must not remain in the sticky cache"
        );
    }

    /// An ongoing (non-terminal) workflow is cached so the next sticky decision
    /// task resumes instead of full-replaying. Contrast with the eviction test.
    #[tokio::test]
    async fn test_ongoing_workflow_is_cached_for_sticky_replay() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TwoTimeReads", Box::new(TwoTimeReadsWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());

        let t1 = 2_000_000_000_000i64;
        let events = vec![
            history_started("TwoTimeReads", t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let key = WorkflowExecutionKey {
            workflow_id: "sleep-wf".to_string(),
            run_id: "r1".to_string(),
        };
        let task = decision_task("sleep-wf", "r1", "TwoTimeReads", events, 0, 3);
        let (decisions, _, _) = executor.execute_decision_task(task).await.unwrap();

        assert!(
            !decisions.iter().any(is_terminal_workflow_decision),
            "sleeping workflow should not emit a terminal decision: {decisions:?}"
        );
        assert!(
            cache.get(&key).is_some(),
            "an ongoing workflow must be cached for sticky replay"
        );
    }

    /// Default `BlockWorkflow` policy: a detected divergence fails the DECISION
    /// TASK (surfaced as an error the handler turns into
    /// RespondDecisionTaskFailed) rather than the workflow execution, and evicts
    /// the corrupted sticky entry so the retry replays cleanly.
    #[tokio::test]
    async fn test_block_workflow_policy_fails_decision_task_and_evicts_cache() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("DivergentWf", Box::new(DivergentWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        // Pre-seed a sticky entry so we can prove it is evicted on failure.
        let key = seed_sticky_entry(&cache, "blk-wf", "r1");
        assert!(cache.get(&key).is_some(), "precondition: entry seeded");

        // Default options use BlockWorkflow.
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());
        let task = decision_task("blk-wf", "r1", "DivergentWf", divergent_events(), 3, 7);
        let result = executor.execute_decision_task(task).await;

        let err = result.expect_err("BlockWorkflow must fail the decision task, not complete it");
        assert!(
            crabdance_core::is_non_deterministic_error(&err),
            "the decision task must fail with a non-determinism error, got: {err:?}"
        );
        assert!(
            cache.get(&key).is_none(),
            "the corrupted engine must be evicted on a nondeterminism failure"
        );
    }

    /// `FailWorkflow` policy: a detected divergence fails the WORKFLOW EXECUTION
    /// (a FailWorkflowExecution decision) and evicts the sticky entry.
    #[tokio::test]
    async fn test_fail_workflow_policy_fails_workflow_execution_and_evicts_cache() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("DivergentWf", Box::new(DivergentWorkflow));

        let cache = Arc::new(WorkflowCache::new(10));
        let key = seed_sticky_entry(&cache, "fail-wf", "r1");
        assert!(cache.get(&key).is_some(), "precondition: entry seeded");

        let executor = make_executor_with_cache(registry, fail_workflow_options(), cache.clone());
        let task = decision_task("fail-wf", "r1", "DivergentWf", divergent_events(), 3, 7);
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("FailWorkflow must complete the decision task with a fail decision");

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        assert_eq!(
            decisions[0].decision_type,
            crabdance_proto::shared::DecisionType::FailWorkflowExecution,
            "FailWorkflow must emit a FailWorkflowExecution decision"
        );
        let reason = fail_reason(&decisions).expect("the fail decision must carry a reason");
        assert!(
            reason.contains("Non-deterministic"),
            "failure reason should identify non-determinism, got: {reason}"
        );
        assert!(
            cache.get(&key).is_none(),
            "a terminal fail decision must evict the sticky entry"
        );
    }

    // ---- Deadlock detection (issue #61) --------------------------------------

    /// Blocks the pump thread on a non-workflow operation that never completes
    /// and never busy-spins: a std channel receive with a live-but-silent sender
    /// parks the thread indefinitely. The dispatcher's synchronous poll can never
    /// return, so the workflow task never reaches an all-blocked state.
    #[derive(Clone)]
    struct ParkedOnNonWorkflowFutureWorkflow;

    impl Workflow for ParkedOnNonWorkflowFutureWorkflow {
        fn execute(
            &self,
            _ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                // Keep the sender alive so the receive never disconnects; it just
                // parks the polling thread forever without consuming CPU.
                let (_tx, rx) = std::sync::mpsc::channel::<()>();
                let _ = rx.recv();
                Ok(Vec::new())
            })
        }
    }

    /// Busy-loops without ever yielding to the dispatcher. The bound keeps the
    /// abandoned pump thread from spinning indefinitely once the watchdog fires;
    /// it comfortably outlasts the short detection timeout used by the test.
    #[derive(Clone)]
    struct BusyLoopWorkflow;

    impl Workflow for BusyLoopWorkflow {
        fn execute(
            &self,
            _ctx: WorkflowContext,
            _input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_secs(2) {
                    std::hint::spin_loop();
                }
                Ok(Vec::new())
            })
        }
    }

    fn short_deadlock_options() -> WorkerOptions {
        WorkerOptions {
            deadlock_detection_timeout: Duration::from_millis(200),
            ..Default::default()
        }
    }

    /// Pays process-wide one-time init costs before a timing-sensitive section
    /// (#133). The deadlock tests below assert `elapsed < 1s` against a 200ms
    /// detection budget, so any expensive lazily-computed value first touched on
    /// the first decision task would silently flake them. Warming consists of:
    ///
    /// - running one throwaway decision task end-to-end, which initializes
    ///   whatever the decision path itself touches lazily (dispatcher machinery,
    ///   metrics recorders, …), and
    /// - pre-touching `config::binary_checksum()`, whose first call md5-hashes
    ///   the whole test binary (can cost ~900ms on debug builds).
    async fn warm_one_time_init() {
        crate::config::binary_checksum();

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("NoActivityWf", Box::new(CompletesImmediatelyWorkflow));
        let executor = make_executor(registry, WorkerOptions::default());

        let ts = 1_000_000_000_000i64;
        let events = vec![
            history_started("NoActivityWf", ts),
            decision_scheduled(2, ts),
            decision_started(3, ts),
        ];
        let task = decision_task("warmup-wf", "r-warmup", "NoActivityWf", events, 0, 3);
        executor
            .execute_decision_task(task)
            .await
            .expect("warm-up decision task must complete");
    }

    #[tokio::test]
    async fn test_deadlock_detected_when_awaiting_non_workflow_future() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("ParkedWf", Box::new(ParkedOnNonWorkflowFutureWorkflow));
        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, short_deadlock_options(), cache.clone());

        let ts = 1_000_000_000_000i64;
        let events = vec![
            history_started("ParkedWf", ts),
            decision_scheduled(2, ts),
            decision_started(3, ts),
        ];
        let task = decision_task("parked-wf", "r1", "ParkedWf", events, 0, 3);

        // Pay one-time lazy-init costs before the timed section, so `elapsed`
        // measures only the detector window (#133).
        warm_one_time_init().await;

        let started = std::time::Instant::now();
        let result = executor.execute_decision_task(task).await;
        let elapsed = started.elapsed();

        match result {
            Err(CadenceError::PotentialDeadlock(msg)) => {
                assert!(
                    msg.contains("potential deadlock detected"),
                    "message must identify a deadlock, got: {msg}"
                );
                assert!(
                    msg.contains("parked-wf"),
                    "message must identify the stuck workflow, got: {msg}"
                );
            }
            other => panic!("expected PotentialDeadlock, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(1),
            "detection must fire near the 200ms budget, took {elapsed:?}"
        );
        assert!(
            cache
                .get(&WorkflowExecutionKey {
                    workflow_id: "parked-wf".to_string(),
                    run_id: "r1".to_string(),
                })
                .is_none(),
            "a deadlocked task must evict the sticky entry"
        );
    }

    #[tokio::test]
    async fn test_deadlock_detected_when_busy_looping() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("BusyLoopWf", Box::new(BusyLoopWorkflow));
        let executor = make_executor(registry, short_deadlock_options());

        let ts = 1_000_000_000_000i64;
        let events = vec![
            history_started("BusyLoopWf", ts),
            decision_scheduled(2, ts),
            decision_started(3, ts),
        ];
        let task = decision_task("busy-wf", "r1", "BusyLoopWf", events, 0, 3);

        // Pay one-time lazy-init costs before the timed section, so `elapsed`
        // measures only the detector window (#133).
        warm_one_time_init().await;

        let started = std::time::Instant::now();
        let result = executor.execute_decision_task(task).await;
        let elapsed = started.elapsed();

        match result {
            Err(CadenceError::PotentialDeadlock(msg)) => {
                assert!(
                    msg.contains("potential deadlock detected"),
                    "message must identify a deadlock, got: {msg}"
                );
            }
            other => panic!("expected PotentialDeadlock, got {other:?}"),
        }
        assert!(
            elapsed < Duration::from_secs(1),
            "detection must fire near the 200ms budget, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn test_normal_blocking_workflow_unaffected_by_deadlock_detection() {
        // Uses the default options, whose deadlock_detection_timeout is 1s. A
        // workflow that blocks on a workflow primitive (here an activity) reaches
        // the all-blocked state immediately, so detection never fires and the
        // decision task completes normally with a ScheduleActivityTask decision.
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));
        let executor = make_executor(registry, WorkerOptions::default());

        let ts = 1_000_000_000_000i64;
        let events = vec![
            history_started("TestWorkflow", ts),
            decision_scheduled(2, ts),
            decision_started(3, ts),
        ];
        let task = decision_task("normal-wf", "r1", "TestWorkflow", events, 0, 3);

        let started = std::time::Instant::now();
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("a normally-blocking workflow must not be flagged as deadlocked");
        let elapsed = started.elapsed();

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        assert_eq!(
            decisions[0].decision_type,
            crabdance_proto::shared::DecisionType::ScheduleActivityTask,
            "a workflow blocked on an activity emits ScheduleActivityTask"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "a normal decision task settles well within the 1s budget, took {elapsed:?}"
        );
    }

    /// Record-then-replay round-trip for a *failing* local activity: a marker is
    /// built exactly the way the decision loop records it on failure (Go-scheme
    /// `errReason`/`errJson` via `getErrorDetails`), encoded, decoded, and then
    /// reconstructed on replay. The reconstructed `ActivityFailureInfo` must match
    /// what the live execution path (`activity_error_to_failure_info`) produced,
    /// so the error's reason and structured details survive replay (issue #126).
    #[test]
    fn test_failed_local_activity_marker_error_round_trips_on_replay() {
        use crabdance_workflow::future::WorkflowError;
        use crabdance_workflow::local_activity::{
            decode_local_activity_marker_with, encode_local_activity_marker, marker_data_to_result,
            LocalActivityMarkerData,
        };

        let converter = crabdance_core::JsonDataConverter::new();

        // Recreate the decision loop's failure-marker recording for a given error,
        // then round-trip it through encode → decode → replay reconstruction.
        let round_trip = |err: &crate::registry::ActivityError| -> ActivityFailureInfo {
            let cadence_error = crate::error_encoding_bridge::activity_error_to_cadence(err);
            let (err_reason, err_details) =
                crabdance_core::encode_error_details(&cadence_error).expect("encode details");
            let err_json = (!err_details.is_empty()).then_some(err_details);

            let marker = LocalActivityMarkerData::failure(
                "la-1".to_string(),
                "MyLocalActivity".to_string(),
                err_reason,
                err_json,
                chrono::DateTime::from_timestamp(7, 0).unwrap(),
                2,
                None,
            );

            let bytes = encode_local_activity_marker(&converter, &marker).expect("encode marker");
            let decoded =
                decode_local_activity_marker_with(&converter, &bytes).expect("decode marker");

            match marker_data_to_result(decoded) {
                Err(WorkflowError::ActivityFailed(info)) => info,
                other => panic!("expected an activity failure on replay, got {other:?}"),
            }
        };

        // A custom error with structured details: reason and JSON details survive.
        let custom = crate::registry::ActivityError::custom(
            "BizRuleViolated",
            &serde_json::json!({"code": 42, "why": "nope"}),
        );
        let replayed = round_trip(&custom);
        let live = activity_error_to_failure_info(&custom);
        assert_eq!(replayed.failure_type, ActivityFailureType::Application);
        assert_eq!(replayed.message, "BizRuleViolated");
        assert!(replayed.details.is_some(), "custom details must survive");
        assert_eq!(replayed.message, live.message);
        assert_eq!(replayed.details, live.details);
        assert_eq!(replayed.failure_type, live.failure_type);

        // A plain execution failure: the message round-trips (generic-error path);
        // Go carries the raw error string in `errJson` and rebuilds the message.
        let generic = crate::registry::ActivityError::execution_failed("boom happened");
        let replayed = round_trip(&generic);
        let live = activity_error_to_failure_info(&generic);
        assert_eq!(replayed.failure_type, ActivityFailureType::ExecutionFailed);
        // The message must be the *bare* string the activity supplied, with no
        // `GenericError: message=` boxing prefix leaking through (issue #129) —
        // both live and on replay.
        assert_eq!(
            live.message, "boom happened",
            "live message must be the bare error string, got {:?}",
            live.message
        );
        assert_eq!(
            replayed.message, "boom happened",
            "generic message must survive replay unprefixed, got {:?}",
            replayed.message
        );
        assert_eq!(replayed.message, live.message);
        assert_eq!(replayed.details, live.details);
        assert_eq!(replayed.failure_type, live.failure_type);
    }

    // --- Sticky cache miss / stale-cache full-history rebuild (#127, #139) ---

    /// Echoes its input back as the workflow result, or fails with "Missing input"
    /// when it is absent — mirroring the failure a partial-history replay against a
    /// fresh engine produces (the started event, and thus the input, is missing).
    /// A successful `[9]` result therefore proves the full history (with the
    /// started event) was folded, not the partial slice.
    #[derive(Clone)]
    struct EchoInputWorkflow;

    impl Workflow for EchoInputWorkflow {
        fn execute(
            &self,
            _ctx: WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                match input {
                    Some(bytes) if !bytes.is_empty() => Ok(bytes),
                    _ => Err(crate::registry::WorkflowError::message("Missing input")),
                }
            })
        }
    }

    /// A `WorkflowExecutionStarted` event carrying a non-empty input.
    fn started_with_input(workflow_type: &str, input: Vec<u8>, ts: i64) -> HistoryEvent {
        let mut event = history_started(workflow_type, ts);
        if let Some(EventAttributes::WorkflowExecutionStartedEventAttributes(attrs)) =
            event.attributes.as_mut()
        {
            attrs.input = input;
        }
        event
    }

    /// The single-decision full history for [`EchoInputWorkflow`], as the server
    /// would return it from `GetWorkflowExecutionHistory`.
    fn echo_full_history(input: Vec<u8>, ts: i64) -> Vec<HistoryEvent> {
        vec![
            started_with_input("EchoWf", input, ts),
            decision_scheduled(2, ts),
            decision_started(3, ts),
        ]
    }

    /// A [`WorkflowService`] test double serving a canned history over one or more
    /// pages. Only `get_workflow_execution_history` is stubbed; every other RPC
    /// panics via [`WorkflowServiceStub`] because the executor never calls it here.
    struct HistoryFetchService {
        pages: Mutex<std::collections::VecDeque<Vec<HistoryEvent>>>,
        calls: AtomicU64,
    }

    impl HistoryFetchService {
        /// Serve the whole history in a single page.
        fn full(events: Vec<HistoryEvent>) -> Arc<Stubbed<Self>> {
            Self::paged(vec![events])
        }

        /// Serve the history split across the given pages, one page per RPC.
        fn paged(pages: Vec<Vec<HistoryEvent>>) -> Arc<Stubbed<Self>> {
            Arc::new(Stubbed(Self {
                pages: Mutex::new(pages.into()),
                calls: AtomicU64::new(0),
            }))
        }

        fn calls(&self) -> u64 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl WorkflowServiceStub for HistoryFetchService {
        async fn get_workflow_execution_history(
            &self,
            _request: GetWorkflowExecutionHistoryRequest,
        ) -> Result<GetWorkflowExecutionHistoryResponse, TransportError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut pages = self.pages.lock().unwrap();
            let events = pages.pop_front().unwrap_or_default();
            // A non-empty token signals more pages remain (the executor pages until
            // the token is empty/absent).
            let next_page_token = (!pages.is_empty()).then(|| vec![1u8]);
            Ok(GetWorkflowExecutionHistoryResponse {
                history: Some(History { events }),
                next_page_token,
                archived: false,
            })
        }
    }

    fn echo_registry() -> Arc<WorkflowRegistry> {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("EchoWf", Box::new(EchoInputWorkflow));
        registry
    }

    /// #127: a sticky decision task whose execution is not cached arrives with only
    /// incremental history (first event id > 1, no started event). The executor
    /// must fetch the full history and rebuild — completing correctly with the
    /// input echoed — instead of replaying the partial slice and failing as
    /// nondeterministic.
    #[tokio::test]
    async fn test_sticky_cache_miss_fetches_full_history_and_executes() {
        let ts = 2_000_000_000_000i64;
        let service = HistoryFetchService::full(echo_full_history(vec![9], ts));
        let executor =
            make_executor(echo_registry(), WorkerOptions::default()).with_service(service.clone());

        // Incremental slice with no started event and a cold cache: a cache miss.
        let task = decision_task(
            "echo-wf",
            "r1",
            "EchoWf",
            vec![decision_started(3, ts)],
            0,
            3,
        );
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("cache miss must rebuild from full history, not fail as nondeterministic");

        assert_eq!(decisions.len(), 1, "decisions: {decisions:?}");
        assert_eq!(
            decisions[0].decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution,
            "workflow must complete against the fetched full history"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![9]),
            "the echoed input proves the full (not partial) history was folded"
        );
        assert_eq!(service.calls(), 1, "full history fetched exactly once");
    }

    /// #127: the full-history fetch pages through every `next_page_token`.
    #[tokio::test]
    async fn test_sticky_cache_miss_history_fetch_paginates() {
        let ts = 2_000_000_000_000i64;
        let full = echo_full_history(vec![9], ts);
        // Split the history across two pages.
        let (page1, page2) = full.split_at(2);
        let service = HistoryFetchService::paged(vec![page1.to_vec(), page2.to_vec()]);
        let executor =
            make_executor(echo_registry(), WorkerOptions::default()).with_service(service.clone());

        let task = decision_task(
            "echo-wf",
            "r1",
            "EchoWf",
            vec![decision_started(3, ts)],
            0,
            3,
        );
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("paged full history must be concatenated and executed");

        assert_eq!(complete_result(&decisions), Some(vec![9]));
        assert_eq!(service.calls(), 2, "both history pages fetched");
    }

    /// #127: a cache miss must not be misclassified as workflow nondeterminism, so
    /// even under `FailWorkflow` policy the workflow survives — it completes rather
    /// than being terminated with a FailWorkflowExecution decision.
    #[tokio::test]
    async fn test_sticky_cache_miss_under_fail_policy_survives() {
        let ts = 2_000_000_000_000i64;
        let service = HistoryFetchService::full(echo_full_history(vec![9], ts));
        let executor =
            make_executor(echo_registry(), fail_workflow_options()).with_service(service.clone());

        let task = decision_task(
            "echo-wf",
            "r1",
            "EchoWf",
            vec![decision_started(3, ts)],
            0,
            3,
        );
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("a cache miss is infrastructure, not nondeterminism");

        assert_eq!(
            decisions[0].decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution,
            "a cache miss must not terminate a FailWorkflow-policy workflow: {decisions:?}"
        );
        assert!(
            fail_reason(&decisions).is_none(),
            "no FailWorkflowExecution should be emitted for a cache miss"
        );
    }

    /// #139: a cached entry whose boundary does not match the incoming task's first
    /// incremental event is stale. The executor must evict it and rebuild from full
    /// history (Go's ResetIfStale), not fold the divergent slice onto the cached
    /// engine.
    #[tokio::test]
    async fn test_stale_sticky_cache_evicts_and_rebuilds_from_full_history() {
        let ts = 2_000_000_000_000i64;
        let service = HistoryFetchService::full(echo_full_history(vec![9], ts));
        let cache = Arc::new(WorkflowCache::new(10));
        // Cached boundary is 3, so a resuming task's first event should be 4. Seed a
        // bogus (empty) engine so that wrongly resuming it would misexecute.
        let key = seed_sticky_entry_with_boundary(&cache, "stale-wf", "r1", 3);
        assert!(cache.get(&key).is_some(), "precondition: entry seeded");

        let executor = make_executor_with_cache(echo_registry(), WorkerOptions::default(), cache)
            .with_service(service.clone());

        // Incremental slice whose first event (id 8) does not follow the boundary
        // (3 + 1 = 4): stale.
        let task = decision_task(
            "stale-wf",
            "r1",
            "EchoWf",
            vec![decision_started(8, ts)],
            3,
            8,
        );
        let (decisions, _, _) = executor
            .execute_decision_task(task)
            .await
            .expect("stale cache must rebuild from full history");

        assert_eq!(
            decisions[0].decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution,
            "stale cache must be discarded and rebuilt, not resumed: {decisions:?}"
        );
        assert_eq!(
            complete_result(&decisions),
            Some(vec![9]),
            "the echoed input proves the rebuilt full history was folded"
        );
        assert_eq!(
            service.calls(),
            1,
            "full history fetched to rebuild the stale entry"
        );
    }

    /// Schedules an activity on the first decision task, then — after it completes
    /// on a later task — reads its input and `workflow_info()`. It returns the
    /// input concatenated with the execution start-to-close timeout (seconds), so
    /// the completion result witnesses both. A workflow that reads these only
    /// after the first task is exactly the case #141 regressed: on a sticky cache
    /// hit the incremental slice has no started event, so a rebuild-from-slice
    /// would hand the workflow `None` input and a default 3600s timeout.
    #[derive(Clone)]
    struct InputAndInfoAfterActivityWorkflow;

    impl Workflow for InputAndInfoAfterActivityWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                // Block the first decision task on an activity; the workflow only
                // reads its input / info after this resolves on a later task.
                ctx.execute_activity(
                    "test_activity",
                    None,
                    crabdance_core::ActivityOptions::default(),
                )
                .await?;

                let input = input.ok_or_else(|| {
                    crate::registry::WorkflowError::message("missing input on sticky replay")
                })?;
                let info = ctx.workflow_info();
                let mut out = input;
                out.extend_from_slice(
                    &info
                        .execution_start_to_close_timeout
                        .as_secs()
                        .to_le_bytes(),
                );
                out.extend_from_slice(info.workflow_execution.workflow_id.as_bytes());
                Ok(out)
            })
        }
    }

    /// #141: a workflow that reads its input and `workflow_info()` only after the
    /// first decision task must, on a sticky cache hit, see the values captured
    /// from the started event — not the defaults a rebuild from the (started-event
    /// -less) incremental slice would produce. The first (full-history) task
    /// caches the execution; the second arrives as an incremental slice resuming
    /// at the cached boundary (a genuine sticky hit, no history fetch).
    #[tokio::test]
    async fn test_sticky_cache_hit_reuses_cached_info_and_args() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("StickyInfoWf", Box::new(InputAndInfoAfterActivityWorkflow));
        // A shared cache and a single executor: task 2 must hit what task 1 cached.
        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        let input = vec![7u8, 8, 9];

        // Task 1: full history. The workflow schedules the activity and blocks, so
        // the engine (with its info + args) is cached at boundary event id 3.
        let task1_events = vec![
            started_with_input("StickyInfoWf", input.clone(), t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let task1 = decision_task("sticky-info-wf", "r1", "StickyInfoWf", task1_events, 0, 3);
        let (decisions1, _, _) = executor
            .execute_decision_task(task1)
            .await
            .expect("first task schedules the activity");
        assert_eq!(
            decisions1[0].decision_type,
            crabdance_proto::shared::DecisionType::ScheduleActivityTask,
            "first task must schedule the activity and block: {decisions1:?}"
        );
        let key = WorkflowExecutionKey {
            workflow_id: "sticky-info-wf".to_string(),
            run_id: "r1".to_string(),
        };
        assert!(
            cache.get(&key).is_some(),
            "the blocked workflow must be cached for a sticky follow-up"
        );

        // Task 2: an incremental slice (no started event) resuming at id 4 = the
        // cached boundary 3 + 1 — a sticky cache hit. The activity completes here,
        // so the workflow reads input + info for the first time.
        let task2_events = vec![
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_completed(6, 5, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];
        let task2 = decision_task("sticky-info-wf", "r1", "StickyInfoWf", task2_events, 3, 8);
        let (decisions2, _, _) = executor
            .execute_decision_task(task2)
            .await
            .expect("sticky hit must resume with the cached input and info");

        assert_eq!(
            decisions2[0].decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution,
            "workflow completes after the activity on the sticky follow-up: {decisions2:?}"
        );

        // The result must witness the started-event values, not the defaults a
        // rebuild from the incremental slice would produce (args = None, and a
        // 3600s fallback timeout).
        let mut expected = input.clone();
        expected.extend_from_slice(&10u64.to_le_bytes());
        expected.extend_from_slice(b"sticky-info-wf");
        assert_eq!(
            complete_result(&decisions2),
            Some(expected),
            "sticky hit must reuse the cached args (input {input:?}) and the cached \
             WorkflowInfo (execution timeout 10s), not partial-slice defaults"
        );
    }

    /// Fans out one spawned concurrent branch per input byte — each branch runs
    /// an activity — then joins the branches in creation order and concatenates
    /// their results. The branch *structure* is derived from the input, so a
    /// re-execution that loses the args takes a different shape (it fails up
    /// front instead of fanning out) and leaves the recorded
    /// `ActivityTaskScheduled` machines unclaimed.
    #[derive(Clone)]
    struct FanOutPerInputByteWorkflow;

    impl Workflow for FanOutPerInputByteWorkflow {
        fn execute(
            &self,
            ctx: WorkflowContext,
            input: Option<Vec<u8>>,
        ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
        {
            Box::pin(async move {
                let input = input.ok_or_else(|| {
                    crate::registry::WorkflowError::message("missing input on sticky re-execution")
                })?;
                let mut handles = Vec::new();
                for _ in &input {
                    let ctx_clone = ctx.clone();
                    handles.push(ctx.spawn(async move {
                        ctx_clone
                            .execute_activity(
                                "test_activity",
                                None,
                                crabdance_core::ActivityOptions::default(),
                            )
                            .await
                    }));
                }
                let mut out = Vec::new();
                for handle in handles {
                    let result = handle.join().await.map_err(|e| {
                        crate::registry::WorkflowError::message(format!("join failed: {e}"))
                    })??;
                    out.extend_from_slice(&result);
                }
                Ok(out)
            })
        }
    }

    /// #140: a genuine sticky cache hit on a workflow with *concurrent branches*
    /// must re-claim every pre-initiated machine built from the replayed slice.
    /// The first (full-history) task fans out two spawned branches, each
    /// scheduling an activity; the second task arrives as an incremental slice
    /// resuming exactly at the cached boundary (a genuine hit — the executor has
    /// no WorkflowService, so any cache miss would fail the history fetch) and
    /// carries both recorded `ActivityTaskScheduled` events plus their
    /// completions. Deterministic re-execution must re-claim both machines and
    /// complete; before the #141 fix the hit path rebuilt the args from the
    /// (started-event-less) slice, the workflow re-ran with `None` input, took a
    /// different branch shape, and the unclaimed machines failed the task as
    /// nondeterministic ("missing replay decision") under the default
    /// `BlockWorkflow` policy — which would surface here as an `Err`.
    #[tokio::test]
    async fn test_sticky_cache_hit_with_concurrent_branches_reclaims_preinitiated_machines() {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("FanOutWf", Box::new(FanOutPerInputByteWorkflow));
        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;
        // Two input bytes => two concurrent branches => two parallel activities.
        let input = vec![41u8, 42];

        // Task 1: full history. Both branches schedule their activity in this
        // one task (the dispatcher drains spawned tasks in creation order), then
        // the workflow blocks joining them, so the engine is cached at boundary 3.
        let task1_events = vec![
            started_with_input("FanOutWf", input, t1),
            decision_scheduled(2, t1),
            decision_started(3, t1),
        ];
        let task1 = decision_task("sticky-fanout-wf", "r1", "FanOutWf", task1_events, 0, 3);
        let (decisions1, _, _) = executor
            .execute_decision_task(task1)
            .await
            .expect("first task fans out the branches");
        let scheduled: Vec<_> = decisions1
            .iter()
            .filter(|d| {
                d.decision_type == crabdance_proto::shared::DecisionType::ScheduleActivityTask
            })
            .collect();
        assert_eq!(
            scheduled.len(),
            2,
            "both concurrent branches must schedule their activity on the first \
             task: {decisions1:?}"
        );
        let key = WorkflowExecutionKey {
            workflow_id: "sticky-fanout-wf".to_string(),
            run_id: "r1".to_string(),
        };
        assert!(
            cache.get(&key).is_some(),
            "the blocked fan-out workflow must be cached for a sticky follow-up"
        );

        // Task 2: incremental slice resuming at id 4 = cached boundary 3 + 1 (a
        // genuine sticky hit). It records both scheduled machines and completes
        // both activities, so re-execution must re-claim both and complete.
        let task2_events = vec![
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_scheduled(6, "1", "test_activity", t1),
            activity_completed(7, 5, t2),
            activity_completed(8, 6, t2),
            decision_scheduled(9, t2),
            decision_started(10, t2),
        ];
        let task2 = decision_task("sticky-fanout-wf", "r1", "FanOutWf", task2_events, 3, 10);
        let (decisions2, _, _) = executor.execute_decision_task(task2).await.expect(
            "sticky hit with concurrent branches must re-claim the pre-initiated \
             machines instead of failing as nondeterministic",
        );

        assert_eq!(
            decisions2[0].decision_type,
            crabdance_proto::shared::DecisionType::CompleteWorkflowExecution,
            "the fan-out workflow completes on the sticky follow-up: {decisions2:?}"
        );
        // Each recorded completion carries [1, 2, 3]; both branches must have
        // resolved from the replayed slice, in creation order.
        assert_eq!(
            complete_result(&decisions2),
            Some(vec![1, 2, 3, 1, 2, 3]),
            "both branch results must come from the recorded activity completions"
        );
    }

    /// The propagation seed extracted from the started event's header survives a
    /// sticky continuation (issue #39): the incremental slice has no started
    /// event, so the second activity's schedule header can only come from the
    /// seed cached alongside the engine.
    #[tokio::test]
    async fn test_sticky_cache_hit_reuses_started_event_propagation_seed() {
        /// Runs two activities in sequence, so the second is scheduled on the
        /// sticky follow-up task.
        #[derive(Clone)]
        struct TwoActivitiesWorkflow;

        impl Workflow for TwoActivitiesWorkflow {
            fn execute(
                &self,
                ctx: WorkflowContext,
                _input: Option<Vec<u8>>,
            ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, crate::registry::WorkflowError>> + Send>>
            {
                Box::pin(async move {
                    ctx.execute_activity(
                        "test_activity",
                        None,
                        crabdance_core::ActivityOptions::default(),
                    )
                    .await?;
                    let res = ctx
                        .execute_activity(
                            "test_activity",
                            None,
                            crabdance_core::ActivityOptions::default(),
                        )
                        .await?;
                    Ok(res)
                })
            }
        }

        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TwoActsWf", Box::new(TwoActivitiesWorkflow));
        let cache = Arc::new(WorkflowCache::new(10));
        let options = WorkerOptions {
            context_propagators: vec![Arc::new(crabdance_core::W3CTraceContextPropagator)],
            ..Default::default()
        };
        let executor = make_executor_with_cache(registry, options, cache.clone());

        let t1 = 2_000_000_000_000i64;
        let t2 = 3_000_000_000_000i64;

        // Task 1: full history whose started event carries the traceparent.
        let mut started = history_started("TwoActsWf", t1);
        if let Some(EventAttributes::WorkflowExecutionStartedEventAttributes(attrs)) =
            started.attributes.as_mut()
        {
            let mut fields = HashMap::new();
            fields.insert(
                crabdance_core::TRACEPARENT_HEADER.to_string(),
                b"00-sticky-trace-01".to_vec(),
            );
            attrs.header = Some(crabdance_proto::shared::Header { fields });
        }
        let task1_events = vec![started, decision_scheduled(2, t1), decision_started(3, t1)];
        let task1 = decision_task("sticky-prop-wf", "r1", "TwoActsWf", task1_events, 0, 3);
        let (decisions1, _, _) = executor
            .execute_decision_task(task1)
            .await
            .expect("first task schedules the first activity");
        let schedule1 = decisions1
            .iter()
            .find_map(|d| match &d.attributes {
                Some(crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(a)) => Some(a),
                _ => None,
            })
            .expect("first task emits a ScheduleActivityTask");
        assert_eq!(
            schedule1
                .header
                .as_ref()
                .and_then(|h| h.fields.get(crabdance_core::TRACEPARENT_HEADER)),
            Some(&b"00-sticky-trace-01".to_vec()),
            "first schedule carries the header extracted from the started event"
        );

        // Task 2: incremental sticky slice (no started event) completing the
        // first activity; the workflow schedules the second one.
        let task2_events = vec![
            decision_completed(4, t1),
            activity_scheduled(5, "0", "test_activity", t1),
            activity_completed(6, 5, t2),
            decision_scheduled(7, t2),
            decision_started(8, t2),
        ];
        let task2 = decision_task("sticky-prop-wf", "r1", "TwoActsWf", task2_events, 3, 8);
        let (decisions2, _, _) = executor
            .execute_decision_task(task2)
            .await
            .expect("sticky hit resumes and schedules the second activity");
        let schedule2 = decisions2
            .iter()
            .find_map(|d| match &d.attributes {
                Some(crabdance_proto::shared::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(a)) => Some(a),
                _ => None,
            })
            .expect("sticky follow-up emits the second ScheduleActivityTask");
        assert_eq!(
            schedule2
                .header
                .as_ref()
                .and_then(|h| h.fields.get(crabdance_core::TRACEPARENT_HEADER)),
            Some(&b"00-sticky-trace-01".to_vec()),
            "the sticky follow-up's schedule must reuse the cached propagation seed \
             (the incremental slice has no started event to re-derive it from)"
        );
    }

    // ---- History-integrity checks (issue #176, go-client parity) ---------------

    use crabdance_core::HistoryIntegrityError;

    /// Run a first decision task for `TestWorkflow` that schedules its activity
    /// and then blocks awaiting the result, so the engine is left non-terminal
    /// and cached. Returns the shared executor and cache so a follow-up
    /// (malformed) task can be fed to it. The cached engine's boundary is the
    /// first `DecisionTaskStarted` (event id 3).
    async fn cached_after_first_task() -> (WorkflowExecutor, Arc<WorkflowCache>) {
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));
        let cache = Arc::new(WorkflowCache::new(10));
        let executor = make_executor_with_cache(registry, WorkerOptions::default(), cache.clone());

        let events = vec![
            history_started("TestWorkflow", 0),
            decision_scheduled(2, 0),
            decision_started(3, 0),
        ];
        let task = decision_task("wf", "run", "TestWorkflow", events, 0, 3);
        executor
            .execute_decision_task(task)
            .await
            .expect("first task schedules the activity and blocks");
        assert_eq!(cache.len(), 1, "a non-terminal workflow must be cached");
        (executor, cache)
    }

    #[tokio::test]
    async fn test_gapped_full_history_fails_with_missing_events_error() {
        // A fresh full history with a deliberate event-id gap (5 is skipped)
        // must fail the decision task with a clean typed error, not panic or
        // replay as if valid (Go's "missing history events").
        let registry = Arc::new(WorkflowRegistry::new());
        registry.register_workflow("TestWorkflow", Box::new(TestWorkflow));
        let executor = make_executor(registry, WorkerOptions::default());

        let events = vec![
            history_started("TestWorkflow", 0),
            decision_scheduled(2, 0),
            decision_started(3, 0),
            decision_completed(4, 0),
            // event id 5 is missing — jump straight to 6.
            decision_scheduled(6, 0),
        ];
        let task = decision_task("wf", "run", "TestWorkflow", events, 0, 3);
        let err = executor
            .execute_decision_task(task)
            .await
            .expect_err("a gapped history must fail the decision task");
        assert!(
            matches!(
                err,
                CadenceError::HistoryIntegrity(HistoryIntegrityError::MissingEvents {
                    expected: 5,
                    received: 6,
                })
            ),
            "expected a MissingEvents integrity error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn test_truncated_history_keeps_cached_workflow() {
        // Go's cache asymmetry: a premature end of stream (the task's
        // started_event_id target is never reached) fails the decision task but
        // KEEPS the cached workflow — the state built so far is valid.
        let (executor, cache) = cached_after_first_task().await;

        // Incremental sticky slice that resumes at the cached boundary (id 4)
        // but ends at id 7, while the server says the started event is id 9.
        let slice = vec![
            decision_completed(4, 0),
            activity_scheduled(5, "0", "test_activity", 0),
            activity_started(6, 5, 0),
            activity_completed(7, 5, 0),
        ];
        let task = decision_task("wf", "run", "TestWorkflow", slice, 3, 9);
        let err = executor
            .execute_decision_task(task)
            .await
            .expect_err("a truncated history must fail the decision task");
        assert!(
            matches!(
                err,
                CadenceError::HistoryIntegrity(HistoryIntegrityError::Truncated {
                    expected_last: 9,
                    last_seen: 7,
                })
            ),
            "expected a Truncated integrity error, got: {err:?}"
        );
        assert_eq!(
            cache.len(),
            1,
            "a truncated history must keep the cached workflow (Go parity)"
        );
    }

    #[tokio::test]
    async fn test_missing_events_evicts_cached_workflow() {
        // Go's cache asymmetry: an event-id gap fails the decision task AND
        // evicts the cached workflow — its folded state is now suspect.
        let (executor, cache) = cached_after_first_task().await;

        // Incremental slice resuming at id 4 but with a gap (id 6 skipped).
        let slice = vec![
            decision_completed(4, 0),
            activity_scheduled(5, "0", "test_activity", 0),
            activity_completed(7, 5, 0),
        ];
        let task = decision_task("wf", "run", "TestWorkflow", slice, 3, 9);
        let err = executor
            .execute_decision_task(task)
            .await
            .expect_err("a gapped history must fail the decision task");
        assert!(
            matches!(
                err,
                CadenceError::HistoryIntegrity(HistoryIntegrityError::MissingEvents {
                    expected: 6,
                    received: 7,
                })
            ),
            "expected a MissingEvents integrity error, got: {err:?}"
        );
        assert_eq!(
            cache.len(),
            0,
            "missing events must evict the cached workflow (Go parity)"
        );
    }

    #[test]
    fn test_validate_history_integrity_branches() {
        // Direct coverage of the pre-replay history sanity checks, including the
        // missing-started-event branch used on a fresh full-history rebuild.
        let good = vec![
            history_started("TestWorkflow", 0),
            decision_scheduled(2, 0),
            decision_started(3, 0),
        ];
        assert!(validate_history_integrity(&good, true, 3).is_ok());

        // Empty history has nothing to validate (sticky query from cached state).
        assert!(validate_history_integrity(&[], true, 5).is_ok());

        // A fresh rebuild that does not begin at WorkflowExecutionStarted.
        let no_start = vec![decision_scheduled(2, 0), decision_started(3, 0)];
        assert_eq!(
            validate_history_integrity(&no_start, true, 0),
            Err(HistoryIntegrityError::MissingStartedEvent)
        );
        // A sticky slice (require_started = false) legitimately starts mid-stream.
        assert!(validate_history_integrity(&no_start, false, 3).is_ok());

        // Gap detection.
        let gapped = vec![
            history_started("TestWorkflow", 0),
            decision_scheduled(2, 0),
            decision_completed(4, 0),
        ];
        assert_eq!(
            validate_history_integrity(&gapped, true, 0),
            Err(HistoryIntegrityError::MissingEvents {
                expected: 3,
                received: 4,
            })
        );

        // Truncation is disabled by a non-positive target (query / refetch).
        assert!(validate_history_integrity(&good, true, 0).is_ok());
    }
}
