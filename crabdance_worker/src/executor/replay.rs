use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crabdance_core::{CadenceResult, DataConverter, JsonDataConverter};
use crabdance_proto::shared::{Decision, EventAttributes, EventType, HistoryEvent};
use crabdance_workflow::local_activity::{
    decode_local_activity_marker_with, LocalActivityMarkerData,
};
use crabdance_workflow::replay_clock::ReplayClock;
use crabdance_workflow::side_effect_serialization::{
    decode_mutable_side_effect_details, decode_side_effect_details, decode_version_details,
};
use crabdance_workflow::state_machine::{DecisionId, DecisionsHelper, StateMachineDecisionType};
use crabdance_workflow::CancelGate;
use tracing::{debug, warn};

use crate::registry::ActivityError;

pub type EventResult = Result<Vec<u8>, ActivityError>;

/// Whether a recorded scheduling event is the internal session-creation
/// activity. Its decision point is driven lazily — `create_session` races the
/// activity future against the session worker's establishment signal, and once
/// the signal wins the future is never polled again; the running activity is
/// then watched *out-of-band* through the clock-gated `watch_activity` seam.
/// A re-execution therefore legitimately never re-drives this decision point,
/// even after its completion (heartbeat timeout on worker death) lands in
/// history, so it is exempt from the missing-replay-decision check. User
/// activities stay strict.
fn is_session_creation_schedule(event: &HistoryEvent) -> bool {
    match &event.attributes {
        Some(EventAttributes::ActivityTaskScheduledEventAttributes(attrs)) => attrs
            .activity_type
            .as_ref()
            .is_some_and(|t| t.name == crabdance_workflow::SESSION_CREATION_ACTIVITY),
        _ => false,
    }
}

/// Wrapper so [`ReplayEngine`] can keep deriving [`Default`]: an
/// `Arc<dyn DataConverter>` has no natural default, so it defaults to the
/// Go-compatible [`JsonDataConverter`]. Replaced by the worker's configured
/// converter via [`ReplayEngine::set_converter`].
#[derive(Clone)]
struct ReplayConverter(Arc<dyn DataConverter>);

impl Default for ReplayConverter {
    fn default() -> Self {
        Self(Arc::new(JsonDataConverter))
    }
}

#[derive(Default)]
pub struct ReplayEngine {
    pub decisions_helper: DecisionsHelper,
    pub event_results: HashMap<i64, EventResult>,
    pub scheduled_event_id_to_decision_id: HashMap<i64, DecisionId>,
    /// Per-name signal payloads, each tagged with the history event id it was
    /// recorded at (so consumption can advance the replay clock).
    pub signals: HashMap<String, Vec<(i64, Vec<u8>)>>,
    /// The workflow-cancel gate for this execution: records the history event id
    /// of `WorkflowExecutionCancelRequested` (position-gated visibility) and,
    /// once the workflow quiesces, gates delivery of the cancellation. Shared
    /// (via `Arc`) with the `WorkflowContext`'s root scope. `CancelGate::none()`
    /// until a cancel request is folded.
    pub cancel_gate: Arc<CancelGate>,
    pub last_processed_event_id: i64,
    // Side effect result caches for replay
    pub side_effect_results: HashMap<u64, Vec<u8>>,
    pub mutable_side_effects: HashMap<String, Vec<u8>>,
    // Whether the current decision task began in replay mode (derived from
    // `previous_started_event_id` in `prepare_decision_task`).
    pub is_replay: bool,
    // Deterministic time tracking
    pub workflow_start_time_nanos: Option<i64>,
    pub workflow_task_time_nanos: Option<i64>,
    /// `(event_id, timestamp)` of every `DecisionTaskStarted` event, in history
    /// order — the boundaries the replay clock advances through.
    pub decision_task_boundaries: Vec<(i64, i64)>,
    /// Scheduled/initiated event id → the event id of the completion event that
    /// resolved it (where in history the workflow observed the result).
    result_event_ids: HashMap<i64, i64>,
    /// The deterministic clock + replay flag for the current decision task,
    /// shared (via `Arc`) with the `WorkflowContext`. Rebuilt per task by
    /// `prepare_decision_task`.
    clock: Arc<ReplayClock>,
    /// Decisions the workflow emitted while the clock said "replaying" — for
    /// deterministic code these cannot exist (replayed decisions are absorbed
    /// by pre-initiated state machines), so any entry is a divergence from
    /// recorded history. Cleared per task by `prepare_decision_task`.
    pub replay_divergent_decisions: Vec<crabdance_proto::shared::Decision>,
    /// The recorded scheduling/initiation event behind each pre-initiated state
    /// machine (activities, timers, child workflows). Grows with history like
    /// the machines themselves; the ground truth for claim tracking and
    /// attribute comparison.
    replay_decision_events: HashMap<DecisionId, HistoryEvent>,
    /// Pre-initiated machines the current task's re-execution has claimed — a
    /// suppressed `add_decision` and a `consume_*` cache hit both count.
    /// Cleared per task by `prepare_decision_task` (every task re-runs the
    /// workflow code from the start, so each must re-claim all of them); any
    /// machine left unclaimed at task end is a decision the recorded history
    /// contains but the current code no longer produces.
    claimed_replay_decisions: HashSet<DecisionId>,
    /// `(recorded event, emitted decision)` pairs whose deterministic id
    /// collided but whose attributes differ (e.g. same sequence-generated
    /// activity id, different activity type). Cleared per task by
    /// `prepare_decision_task`.
    replay_attribute_mismatches: Vec<(HistoryEvent, Decision)>,
    /// Whether claim-time attribute comparison also checks the payload-level
    /// fields Go's `isDecisionMatchEvent` only compares under its `strictMode`
    /// flag (task lists, inputs, timer durations, ...). Defaults to `false` —
    /// live-worker matching stays non-strict, like Go; the offline replayer's
    /// strict-mode option flips it via [`set_replay_strict_mode`].
    ///
    /// [`set_replay_strict_mode`]: ReplayEngine::set_replay_strict_mode
    replay_strict_mode: bool,
    // Version markers cache for workflow versioning
    pub change_versions: HashMap<String, i32>,
    // Local activity results cache for replay (shared with workflow context)
    pub local_activity_results: Arc<Mutex<HashMap<String, LocalActivityMarkerData>>>,
    /// The worker's configured payload converter. Marker details recorded through
    /// it (since #99) are decoded back through it here, keeping encode/decode
    /// symmetric for custom (non-JSON) converters. Defaults to
    /// [`JsonDataConverter`]; the worker overrides it via [`set_converter`].
    ///
    /// [`set_converter`]: ReplayEngine::set_converter
    converter: ReplayConverter,
}

impl ReplayEngine {
    pub fn new() -> Self {
        Self {
            local_activity_results: Arc::new(Mutex::new(HashMap::new())),
            ..Default::default()
        }
    }

    /// Inject the worker's configured payload converter, used to decode marker
    /// details during replay symmetrically with how they were encoded (#99).
    pub fn set_converter(&mut self, converter: Arc<dyn DataConverter>) {
        self.converter = ReplayConverter(converter);
    }

    /// The configured payload converter (defaults to [`JsonDataConverter`]).
    fn converter(&self) -> &dyn DataConverter {
        self.converter.0.as_ref()
    }

    /// Enable/disable strict replay matching (Go's `isDecisionMatchEvent`
    /// `strictMode` flag) for claim-time attribute comparison. Defaults to
    /// `false`; the offline replayer sets it from its strict-mode option.
    pub fn set_replay_strict_mode(&mut self, strict: bool) {
        self.replay_strict_mode = strict;
    }

    /// Position this engine at the start of a decision task: build the
    /// deterministic clock from the `DecisionTaskStarted` boundaries folded so
    /// far and the task's `previous_started_event_id` (the replay boundary, per
    /// Go's `IsReplayEvent`), and reset per-task divergence tracking. Must be
    /// called after `replay_history` and before workflow code runs.
    pub fn prepare_decision_task(
        &mut self,
        previous_started_event_id: i64,
        fallback_time_nanos: i64,
    ) {
        self.clock = Arc::new(ReplayClock::from_history(
            self.decision_task_boundaries.clone(),
            previous_started_event_id,
            fallback_time_nanos,
        ));
        self.is_replay = self.clock.is_replay();
        self.replay_divergent_decisions.clear();
        self.claimed_replay_decisions.clear();
        self.replay_attribute_mismatches.clear();
    }

    /// Claim the pre-initiated state machine for `decision_id`, comparing the
    /// emitted decision's attributes against the recorded event it collides
    /// with. Call this whenever the workflow re-drives a decision point —
    /// before consuming a cached result or letting `add_decision` suppress the
    /// duplicate — so end-of-task verification can flag both unclaimed
    /// machines (missing decisions) and attribute drift under a stable id.
    /// No-op for ids history never recorded (genuinely new decisions).
    pub fn claim_replay_decision(&mut self, decision_id: &DecisionId, decision: &Decision) {
        let Some(event) = self.replay_decision_events.get(decision_id) else {
            return;
        };
        self.claimed_replay_decisions.insert(decision_id.clone());
        if !crate::replay_verifier::is_decision_match_event(
            decision,
            event,
            self.replay_strict_mode,
        ) {
            self.replay_attribute_mismatches
                .push((event.clone(), decision.clone()));
        }
    }

    /// The `(recorded event, emitted decision)` attribute mismatches captured
    /// at claim points during the current task, draining them.
    pub fn take_replay_attribute_mismatches(&mut self) -> Vec<(HistoryEvent, Decision)> {
        std::mem::take(&mut self.replay_attribute_mismatches)
    }

    /// Recorded scheduling/initiation events whose pre-initiated state machine
    /// the current task's re-execution never claimed, in history order. Each is
    /// a decision the replayed history contains but the current workflow code
    /// no longer emits.
    ///
    /// Only machines whose completion event is also part of replayed history
    /// are reported. Command submission is lazy (the id is drawn at call time,
    /// the command submitted on first poll — see #71), so a future parked in a
    /// racing combinator like `workflow_select!` may legitimately never be
    /// polled during a replay where a rival branch is ready at the select's
    /// very first poll (e.g. a signal already queued), leaving an unresolved
    /// machine unclaimed without any code divergence. Recorded *results* no
    /// longer cause this: a recorded outcome is consumed only on the poll
    /// after the claim (see `has_consumable_result` and issue #65), so every
    /// racing branch submits — and claims — its decision before any result
    /// resolves the race. A machine that *resolved* in history therefore has
    /// no excuse: a re-execution that never drives the decision point has
    /// diverged. A genuinely removed in-flight decision is flagged once its
    /// completion lands in history; until then, replacing it with a different
    /// decision is still caught as extra/mismatch.
    pub fn unclaimed_replay_events(&self) -> Vec<HistoryEvent> {
        let mut events: Vec<HistoryEvent> = self
            .replay_decision_events
            .iter()
            .filter(|(id, event)| {
                !self.claimed_replay_decisions.contains(*id)
                    && self.event_results.contains_key(&event.event_id)
                    && !is_session_creation_schedule(event)
            })
            .map(|(_, event)| event.clone())
            .collect();
        events.sort_by_key(|event| event.event_id);
        events
    }

    /// The deterministic clock for the current decision task.
    pub fn clock(&self) -> Arc<ReplayClock> {
        self.clock.clone()
    }

    /// Whether execution is replaying right now (live view of the clock, unlike
    /// the `is_replay` field which is the state at task start).
    pub fn is_replaying_now(&self) -> bool {
        self.clock.is_replay()
    }

    /// Record a decision the workflow emitted while replaying — a divergence
    /// from recorded history (see `replay_divergent_decisions`).
    pub fn note_replay_divergence(&mut self, decision: crabdance_proto::shared::Decision) {
        self.replay_divergent_decisions.push(decision);
    }

    /// Produce the [`ReplayState`](crabdance_workflow::ReplayState) seed for a
    /// `WorkflowContext` from this engine's reconstructed caches and flags. The
    /// deterministic clock and the local-activity map are shared `Arc`s, so the
    /// context and engine advance together during the task.
    pub fn to_replay_state(&self) -> crabdance_workflow::ReplayState {
        crabdance_workflow::ReplayState {
            signals: self.signals.clone(),
            side_effect_results: self.side_effect_results.clone(),
            mutable_side_effects: self.mutable_side_effects.clone(),
            change_versions: self.change_versions.clone(),
            local_activity_results: self.local_activity_results.clone(),
            cancel_gate: self.cancel_gate.clone(),
            clock: self.clock.clone(),
        }
    }

    /// The workflow-cancel gate shared with the `WorkflowContext`'s root scope,
    /// used by the executor to drive history-ordered cancellation delivery and
    /// hold back post-cancel results.
    pub fn cancel_gate(&self) -> Arc<CancelGate> {
        self.cancel_gate.clone()
    }

    pub fn replay_history(&mut self, events: &[HistoryEvent]) -> CadenceResult<()> {
        for event in events {
            // Only process events we haven't seen before
            if event.event_id > self.last_processed_event_id {
                self.process_event(event)?;
                self.last_processed_event_id = event.event_id;
            }
        }
        Ok(())
    }

    fn process_event(&mut self, event: &HistoryEvent) -> CadenceResult<()> {
        debug!(
            event_id = event.event_id,
            event_type = ?event.event_type,
            "processing event"
        );
        match event.event_type {
            EventType::WorkflowExecutionStarted => {
                // Capture workflow start time
                self.workflow_start_time_nanos = Some(event.timestamp);
                debug!(timestamp = event.timestamp, "captured workflow start time");
            }
            EventType::DecisionTaskStarted => {
                // Capture decision task time (workflow "current time") and the
                // boundary the replay clock advances through.
                self.workflow_task_time_nanos = Some(event.timestamp);
                self.decision_task_boundaries
                    .push((event.event_id, event.timestamp));
                debug!(timestamp = event.timestamp, "captured decision task time");
            }
            EventType::ActivityTaskScheduled => {
                if let Some(EventAttributes::ActivityTaskScheduledEventAttributes(attrs)) =
                    &event.attributes
                {
                    let activity_id = &attrs.activity_id;
                    debug!(
                        event_id = event.event_id,
                        activity_id = %activity_id,
                        "mapping activity scheduled"
                    );

                    // On a full (cache-miss) replay, pre-create the machine directly
                    // in Initiated state. On a sticky replay the machine already exists
                    // (in DecisionSent from the task that emitted ScheduleActivityTask),
                    // so also drive the initiated transition to advance
                    // DecisionSent -> Initiated; this is what lets a subsequent cancel
                    // reach CanceledAfterInitiated and emit RequestCancelActivityTask.
                    self.decisions_helper
                        .add_initiated_activity(activity_id.clone());
                    self.decisions_helper
                        .handle_activity_scheduled(event.event_id, activity_id);

                    // Also record in scheduled_event_id mapping
                    let decision_id =
                        DecisionId::new(StateMachineDecisionType::Activity, activity_id);
                    self.replay_decision_events
                        .insert(decision_id.clone(), event.clone());
                    self.scheduled_event_id_to_decision_id
                        .insert(event.event_id, decision_id);
                } else {
                    warn!(
                        event_id = event.event_id,
                        attributes = ?event.attributes,
                        "activity task scheduled event missing attributes or mismatch"
                    );
                }
            }
            EventType::ActivityTaskStarted => {
                if let Some(EventAttributes::ActivityTaskStartedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let scheduled_id = attrs.scheduled_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&scheduled_id)
                    {
                        self.decisions_helper
                            .handle_activity_started(&decision_id.id);
                    }
                }
            }
            EventType::ActivityTaskCompleted => {
                if let Some(EventAttributes::ActivityTaskCompletedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let scheduled_id = attrs.scheduled_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&scheduled_id)
                    {
                        self.decisions_helper
                            .handle_activity_closed(&decision_id.id);
                    }

                    let result = attrs.result.clone().unwrap_or_default();
                    self.record_event_result(scheduled_id, event.event_id, Ok(result));
                }
            }
            EventType::ActivityTaskFailed => {
                if let Some(EventAttributes::ActivityTaskFailedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let scheduled_id = attrs.scheduled_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&scheduled_id)
                    {
                        self.decisions_helper
                            .handle_activity_closed(&decision_id.id);
                    }

                    let reason = attrs.reason.clone().unwrap_or_default();
                    let details = attrs.details.clone().unwrap_or_default();

                    // Reconstruct the typed error from the Go-scheme (reason, details)
                    // pair, preserving the timeout type and any custom reason.
                    let error =
                        crate::error_encoding_bridge::reconstruct_activity_error(&reason, &details);
                    self.record_event_result(scheduled_id, event.event_id, Err(error));
                }
            }
            EventType::ActivityTaskTimedOut => {
                if let Some(EventAttributes::ActivityTaskTimedOutEventAttributes(attrs)) =
                    &event.attributes
                {
                    let scheduled_id = attrs.scheduled_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&scheduled_id)
                    {
                        self.decisions_helper
                            .handle_activity_closed(&decision_id.id);
                    }

                    // A timed-out activity resolves its future with the typed
                    // timeout error carrying the server's timeout type (Go's
                    // activity timeout handling → `NewTimeoutError`). A HEARTBEAT
                    // timeout here is how worker death reaches the workflow: the
                    // retained session-creation future failing with it is what
                    // marks a session failed (issue #150).
                    self.record_event_result(
                        scheduled_id,
                        event.event_id,
                        Err(ActivityError::Timeout(attrs.timeout_type)),
                    );
                }
            }
            EventType::ActivityTaskCancelRequested => {
                if let Some(EventAttributes::ActivityTaskCancelRequestedEventAttributes(attrs)) =
                    &event.attributes
                {
                    // The server accepted a RequestCancelActivityTask decision. Advance
                    // the pre-seeded machine's cancel-initiated transition (a tolerant
                    // no-op in this crate's pre-seed replay model; the terminal
                    // ActivityTaskCanceled below is what drives it to Completed).
                    self.decisions_helper
                        .handle_activity_cancel_requested(&attrs.activity_id);
                }
            }
            EventType::ActivityTaskCanceled => {
                if let Some(EventAttributes::ActivityTaskCanceledEventAttributes(attrs)) =
                    &event.attributes
                {
                    let scheduled_id = attrs.scheduled_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&scheduled_id)
                    {
                        // Drive the (pre-seeded, Initiated) machine to a terminal,
                        // no-decision state so a re-executing cancel() cannot re-emit a
                        // RequestCancelActivityTask already in history.
                        self.decisions_helper
                            .handle_activity_canceled(&decision_id.id);
                    }
                    // Record the cancellation as the activity's result so the awaiting
                    // CancellableActivity future observes WorkflowError::Cancelled,
                    // preserving the server-recorded cancel details (Go's
                    // handleActivityTaskCanceled -> NewCanceledError(details)).
                    self.record_event_result(
                        scheduled_id,
                        event.event_id,
                        Err(ActivityError::Cancelled {
                            details: attrs.details.clone(),
                        }),
                    );
                }
            }
            EventType::TimerStarted => {
                if let Some(EventAttributes::TimerStartedEventAttributes(attrs)) = &event.attributes
                {
                    let timer_id = &attrs.timer_id;

                    // On a full (cache-miss) replay, pre-create the machine directly in
                    // Initiated state. On a sticky replay the machine already exists (in
                    // DecisionSent from the task that emitted StartTimer), so also drive
                    // the initiated transition to advance DecisionSent -> Initiated; this
                    // is what lets a subsequent cancel reach CanceledAfterInitiated and
                    // emit CancelTimer.
                    self.decisions_helper.add_initiated_timer(timer_id.clone());
                    self.decisions_helper.handle_timer_started(timer_id);

                    let decision_id = DecisionId::new(StateMachineDecisionType::Timer, timer_id);
                    self.replay_decision_events
                        .insert(decision_id.clone(), event.clone());
                    self.scheduled_event_id_to_decision_id
                        .insert(event.event_id, decision_id);
                }
            }
            EventType::TimerFired => {
                if let Some(EventAttributes::TimerFiredEventAttributes(attrs)) = &event.attributes {
                    let started_id = attrs.started_event_id; // For timer, scheduled_event_id is essentially started_event_id

                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&started_id)
                    {
                        self.decisions_helper.handle_timer_fired(&decision_id.id);
                    }

                    // Timers usually result in a "void" success or just waking up.
                    // We treat it as empty result.
                    self.record_event_result(started_id, event.event_id, Ok(Vec::new()));
                }
            }
            EventType::TimerCanceled => {
                if let Some(EventAttributes::TimerCanceledEventAttributes(attrs)) =
                    &event.attributes
                {
                    let started_id = attrs.started_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&started_id)
                    {
                        self.decisions_helper.handle_timer_canceled(&decision_id.id);
                    }
                    // Timer cancellation is successful if we see this event. Timers
                    // carry no cancel details.
                    self.record_event_result(
                        started_id,
                        event.event_id,
                        Err(ActivityError::cancelled()),
                    );
                }
            }
            EventType::StartChildWorkflowExecutionInitiated => {
                if let Some(EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(
                    attrs,
                )) = &event.attributes
                {
                    let workflow_id = &attrs.workflow_id;

                    // On a full (cache-miss) replay, pre-create the machine directly
                    // in Initiated state. On a sticky replay the machine already exists
                    // (in DecisionSent from the task that emitted
                    // StartChildWorkflowExecution), so also drive the initiated
                    // transition to advance DecisionSent -> Initiated; this is what lets
                    // a subsequent cancel reach CanceledAfterInitiated.
                    self.decisions_helper
                        .add_initiated_child_workflow(workflow_id.clone());
                    self.decisions_helper
                        .handle_child_workflow_initiated(workflow_id);

                    let decision_id =
                        DecisionId::new(StateMachineDecisionType::ChildWorkflow, workflow_id);
                    self.replay_decision_events
                        .insert(decision_id.clone(), event.clone());
                    self.scheduled_event_id_to_decision_id
                        .insert(event.event_id, decision_id);
                }
            }
            EventType::StartChildWorkflowExecutionFailed => {
                if let Some(EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(
                    attrs,
                )) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_initiation_failed(&decision_id.id);
                    }
                    // Go resolves the child future with
                    // WorkflowExecutionAlreadyStartedError ("Workflow execution
                    // already started" — WORKFLOW_ALREADY_RUNNING is the only
                    // cause); surface the same failure, keeping the recorded
                    // cause for context.
                    let error = ActivityError::execution_failed(format!(
                        "Workflow execution already started: {:?}",
                        attrs.cause
                    ));
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::ChildWorkflowExecutionStarted => {
                if let Some(EventAttributes::ChildWorkflowExecutionStartedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_started(&decision_id.id);
                    }
                }
            }
            EventType::ChildWorkflowExecutionCompleted => {
                if let Some(EventAttributes::ChildWorkflowExecutionCompletedEventAttributes(
                    attrs,
                )) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_closed(&decision_id.id);
                    }
                    let result = attrs.result.clone().unwrap_or_default();
                    self.record_event_result(initiated_id, event.event_id, Ok(result));
                }
            }
            EventType::ChildWorkflowExecutionFailed => {
                if let Some(EventAttributes::ChildWorkflowExecutionFailedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_closed(&decision_id.id);
                    }
                    let reason = attrs.reason.clone().unwrap_or_default();
                    let details = attrs.details.clone().unwrap_or_default();

                    // Child-workflow-failed events carry the same Go-scheme
                    // (reason, details) encoding as activity failures, so route
                    // them through the shared reconstruction helper to preserve
                    // the typed kind (custom/panic/generic/timeout/canceled).
                    let error =
                        crate::error_encoding_bridge::reconstruct_activity_error(&reason, &details);
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::ChildWorkflowExecutionTimedOut => {
                if let Some(EventAttributes::ChildWorkflowExecutionTimedOutEventAttributes(attrs)) =
                    &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_closed(&decision_id.id);
                    }
                    let error = ActivityError::Timeout(attrs.timeout_type);
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::ChildWorkflowExecutionCanceled => {
                if let Some(EventAttributes::ChildWorkflowExecutionCanceledEventAttributes(attrs)) =
                    &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_closed(&decision_id.id);
                    }
                    // Preserve the child workflow's cancel details symmetrically with
                    // the activity-cancel path.
                    self.record_event_result(
                        initiated_id,
                        event.event_id,
                        Err(ActivityError::Cancelled {
                            details: attrs.details.clone(),
                        }),
                    );
                }
            }
            EventType::ChildWorkflowExecutionTerminated => {
                if let Some(EventAttributes::ChildWorkflowExecutionTerminatedEventAttributes(
                    attrs,
                )) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_child_workflow_closed(&decision_id.id);
                    }
                    let error = ActivityError::execution_failed("Child Workflow Terminated");
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::WorkflowExecutionSignaled => {
                if let Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(attrs)) =
                    &event.attributes
                {
                    let signal_name = attrs.signal_name.clone();
                    let input = attrs.input.clone().unwrap_or_default();
                    self.signals
                        .entry(signal_name)
                        .or_default()
                        .push((event.event_id, input));
                }
            }
            EventType::WorkflowExecutionCancelRequested => {
                // Record the request's history position. Visibility to workflow
                // code is position-gated (the root scope only observes it once the
                // deterministic clock reaches this boundary) and delivery happens
                // at the quiesce point; see `CancelGate`.
                self.cancel_gate.set_requested_at(event.event_id);
            }
            EventType::SignalExternalWorkflowExecutionInitiated => {
                if let Some(
                    EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(attrs),
                ) = &event.attributes
                {
                    // Control is used as ID (set by CommandSink)
                    let signal_id = attrs.control.clone().unwrap_or_default();

                    // Pre-create state machine in Initiated state (for replay)
                    self.decisions_helper
                        .add_initiated_signal_external_workflow(signal_id.clone());

                    let decision_id = DecisionId::new(
                        StateMachineDecisionType::ExternalWorkflowSignal,
                        signal_id,
                    );
                    self.replay_decision_events
                        .insert(decision_id.clone(), event.clone());
                    self.scheduled_event_id_to_decision_id
                        .insert(event.event_id, decision_id);
                }
            }
            EventType::ExternalWorkflowExecutionSignaled => {
                if let Some(EventAttributes::ExternalWorkflowExecutionSignaledEventAttributes(
                    attrs,
                )) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_signal_external_workflow_completed(&decision_id.id);
                    }
                    self.record_event_result(initiated_id, event.event_id, Ok(Vec::new()));
                }
            }
            EventType::SignalExternalWorkflowExecutionFailed => {
                if let Some(
                    EventAttributes::SignalExternalWorkflowExecutionFailedEventAttributes(attrs),
                ) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_signal_external_workflow_failed(&decision_id.id);
                    }
                    let error = ActivityError::execution_failed(format!(
                        "Signal External Workflow Failed: {:?}",
                        attrs.cause
                    ));
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::RequestCancelExternalWorkflowExecutionInitiated => {
                if let Some(
                    EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(
                        attrs,
                    ),
                ) = &event.attributes
                {
                    // Control is used as ID
                    let cancel_id = attrs.control.clone().unwrap_or_default();

                    // Pre-create state machine in Initiated state (for replay)
                    self.decisions_helper
                        .add_initiated_request_cancel_external_workflow(cancel_id.clone());

                    let decision_id = DecisionId::new(
                        StateMachineDecisionType::ExternalWorkflowCancellation,
                        cancel_id,
                    );
                    self.replay_decision_events
                        .insert(decision_id.clone(), event.clone());
                    self.scheduled_event_id_to_decision_id
                        .insert(event.event_id, decision_id);

                    // A child-only request-cancel is durable through the child
                    // workflow's own machine too (Go emits it *from* the child
                    // machine's CanceledAfterStarted state). Route it there so a
                    // machine already in a cancel state (sticky replay after the
                    // decider emitted the request-cancel) advances to
                    // CancellationDecisionSent and does not re-emit the decision on
                    // replay. On a full cache-miss replay the child sits in
                    // `Started` here, so this is a tolerant no-op; the child's
                    // terminal `ChildWorkflowExecutionCanceled` is what ultimately
                    // drives that machine done.
                    if attrs.child_workflow_only {
                        if let Some(child_id) = attrs
                            .workflow_execution
                            .as_ref()
                            .map(|we| we.workflow_id.clone())
                        {
                            let child_decision_id =
                                DecisionId::new(StateMachineDecisionType::ChildWorkflow, child_id);
                            if let Some(child) =
                                self.decisions_helper.get_decision(&child_decision_id)
                            {
                                child.handle_cancel_initiated_event();
                            }
                        }
                    }
                }
            }
            EventType::ExternalWorkflowExecutionCancelRequested => {
                if let Some(
                    EventAttributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(attrs),
                ) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_request_cancel_external_workflow_completed(&decision_id.id);
                    }
                    self.record_event_result(initiated_id, event.event_id, Ok(Vec::new()));
                }
            }
            EventType::RequestCancelExternalWorkflowExecutionFailed => {
                if let Some(
                    EventAttributes::RequestCancelExternalWorkflowExecutionFailedEventAttributes(
                        attrs,
                    ),
                ) = &event.attributes
                {
                    let initiated_id = attrs.initiated_event_id;
                    if let Some(decision_id) =
                        self.scheduled_event_id_to_decision_id.get(&initiated_id)
                    {
                        self.decisions_helper
                            .handle_request_cancel_external_workflow_failed(&decision_id.id);
                    }
                    let error = ActivityError::execution_failed(format!(
                        "Request Cancel External Workflow Failed: {:?}",
                        attrs.cause
                    ));
                    self.record_event_result(initiated_id, event.event_id, Err(error));
                }
            }
            EventType::MarkerRecorded => {
                if let Some(EventAttributes::MarkerRecordedEventAttributes(attrs)) =
                    &event.attributes
                {
                    let marker_name = attrs.marker_name.as_str();

                    if let Some(details) = &attrs.details {
                        match marker_name {
                            crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME => {
                                // Decode side effect marker details through the
                                // configured converter's multi-value framing
                                // (#106, #130).
                                let decoded = decode_side_effect_details(self.converter(), details);
                                if let Ok((side_effect_id, result)) = decoded {
                                    debug!(side_effect_id, "processing side effect marker");
                                    self.side_effect_results.insert(side_effect_id, result);
                                } else {
                                    warn!("failed to decode side effect marker details");
                                }
                            }
                            crabdance_workflow::context::MUTABLE_SIDE_EFFECT_MARKER_NAME => {
                                // Decode mutable side effect marker details
                                // through the configured converter's multi-value
                                // framing (#106, #130).
                                let decoded =
                                    decode_mutable_side_effect_details(self.converter(), details);
                                if let Ok((id, result)) = decoded {
                                    debug!(
                                        id = %id,
                                        "processing mutable side effect marker"
                                    );
                                    self.mutable_side_effects.insert(id, result);
                                } else {
                                    warn!("failed to decode mutable side effect marker details");
                                }
                            }
                            crabdance_workflow::context::VERSION_MARKER_NAME => {
                                // Decode version marker details through the
                                // configured converter's multi-value framing
                                // (#106, #130).
                                let decoded = decode_version_details(self.converter(), details);
                                if let Ok((change_id, version)) = decoded {
                                    debug!(
                                        change_id = %change_id,
                                        version,
                                        "processing version marker"
                                    );
                                    self.change_versions.insert(change_id, version);
                                } else {
                                    warn!("failed to decode version marker details");
                                }
                            }
                            crabdance_workflow::local_activity::LOCAL_ACTIVITY_MARKER_NAME => {
                                // Decode local activity marker details through the
                                // configured converter (symmetric with #99).
                                let decoded =
                                    decode_local_activity_marker_with(self.converter(), details);
                                if let Ok(marker_data) = decoded {
                                    debug!(
                                        activity_id = %marker_data.activity_id,
                                        activity_type = %marker_data.activity_type,
                                        "processing local activity marker"
                                    );
                                    self.local_activity_results
                                        .lock()
                                        .unwrap()
                                        .insert(marker_data.activity_id.clone(), marker_data);
                                } else {
                                    warn!("failed to decode local activity marker details");
                                }
                            }
                            _ => {
                                // Unknown marker type, ignore
                                debug!(marker_name = %marker_name, "unknown marker type");
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Store the result of a scheduled/initiated event along with the id of the
    /// completion event that produced it, so consuming the result can advance
    /// the replay clock to the right history position.
    fn record_event_result(&mut self, key_id: i64, completion_event_id: i64, result: EventResult) {
        self.result_event_ids.insert(key_id, completion_event_id);
        self.event_results.insert(key_id, result);
    }

    /// Advance the replay clock past the completion event that resolved
    /// `key_id` (a scheduled/initiated event id), if known.
    fn advance_clock_past_result(&self, key_id: i64) {
        if let Some(&completion_id) = self.result_event_ids.get(&key_id) {
            self.clock.advance_past(completion_id);
        }
    }

    /// Look up a recorded result by decision type + user-visible id, returning
    /// the scheduled/initiated event id it is keyed under.
    fn find_result(
        &self,
        decision_type: StateMachineDecisionType,
        id: &str,
    ) -> Option<(i64, &EventResult)> {
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == decision_type && decision_id.id == id {
                return self.event_results.get(sched_id).map(|r| (*sched_id, r));
            }
        }
        None
    }

    /// Whether a recorded result for this decision is currently consumable — it
    /// exists and is not held back behind an undelivered cancel request —
    /// without consuming it or advancing the replay clock.
    ///
    /// The sink uses this on an operation's *first* poll (which claims the
    /// decision) to decide whether to yield once before consuming: resolving a
    /// recorded outcome on the same poll that submitted the operation would let
    /// the first-listed branch of a racing combinator (`workflow_select!`) win
    /// before its rivals were ever polled, leaving their recorded schedule
    /// decisions unclaimed — an interleaving the original execution could never
    /// produce (issue #65).
    pub fn has_consumable_result(&self, decision_type: StateMachineDecisionType, id: &str) -> bool {
        let Some((key_id, _)) = self.find_result(decision_type, id) else {
            return false;
        };
        !self.result_is_blocked(key_id)
    }

    /// Whether the result keyed by `key_id` is held back behind an undelivered
    /// cancel request (see [`CancelGate::blocks_result`]). Shared by the peek
    /// ([`has_consumable_result`](Self::has_consumable_result)) and consume
    /// paths so their gating cannot diverge.
    fn result_is_blocked(&self, key_id: i64) -> bool {
        self.result_event_ids
            .get(&key_id)
            .is_some_and(|&completion_id| self.cancel_gate.blocks_result(completion_id))
    }

    /// Fetch a recorded result and advance the replay clock past the history
    /// position where the workflow observed it. The sink uses these `consume_*`
    /// variants when serving workflow awaits; the plain `get_*` accessors are
    /// side-effect-free lookups.
    fn consume_result(
        &self,
        decision_type: StateMachineDecisionType,
        id: &str,
    ) -> Option<EventResult> {
        let (key_id, result) = self.find_result(decision_type, id)?;
        // Hold back a result that post-dates an undelivered cancel request: a
        // re-execution must observe the cancellation (delivered at the quiesce
        // point) before consuming any outcome recorded after it, or it would
        // diverge from the original interleaving (see `CancelGate::blocks_result`).
        if self.result_is_blocked(key_id) {
            return None;
        }
        let result = result.clone();
        self.advance_clock_past_result(key_id);
        Some(result)
    }

    /// Fetch a recorded result and advance the replay clock past its history position.
    pub fn consume_activity_result(&self, activity_id: &str) -> Option<EventResult> {
        self.consume_result(StateMachineDecisionType::Activity, activity_id)
    }

    /// Like [`consume_activity_result`](Self::consume_activity_result), but
    /// only once the replay clock has *reached* the boundary at which the
    /// result was observed. Used by the blocked-activity poll path, which can
    /// be re-polled out-of-band (the retained session-creation future probed by
    /// `SessionInfo::state()`): without the gate, a re-execution's probe would
    /// see the result at an earlier virtual time than the original execution
    /// did and diverge (issue #150).
    pub fn consume_activity_result_if_reached(&self, activity_id: &str) -> Option<EventResult> {
        let (key_id, _) = self.find_result(StateMachineDecisionType::Activity, activity_id)?;
        let completion_id = *self.result_event_ids.get(&key_id)?;
        // A post-cancel result released by cancellation delivery is served
        // regardless of the boundary gate: delivery (at the quiesce point) *is*
        // its deterministic observation point — every re-execution delivers at
        // its own quiesce and then serves released results in the same order.
        // The boundary gate would otherwise deadlock a `wait_for_cancellation`
        // await: its terminal `ActivityTaskCanceled` sits in the current batch,
        // whose boundary is only reached by consuming a result — this result.
        let released_by_delivery = self.cancel_gate.is_delivered()
            && self
                .cancel_gate
                .requested_at_event_id()
                .is_some_and(|requested_at| completion_id > requested_at);
        if !released_by_delivery && !self.clock.reached(completion_id) {
            return None;
        }
        // Hold back a post-cancel result until the cancellation is delivered (see
        // `consume_result`); the blocked-activity poll path re-checks this every
        // poll, so it resolves once delivery + rearm re-drives it.
        if self.cancel_gate.blocks_result(completion_id) {
            return None;
        }
        self.consume_activity_result(activity_id)
    }

    /// Fetch a recorded result and advance the replay clock past its history position.
    pub fn consume_timer_result(&self, timer_id: &str) -> Option<EventResult> {
        self.consume_result(StateMachineDecisionType::Timer, timer_id)
    }

    /// Fetch a recorded result and advance the replay clock past its history position.
    pub fn consume_child_workflow_result(&self, workflow_id: &str) -> Option<EventResult> {
        self.consume_result(StateMachineDecisionType::ChildWorkflow, workflow_id)
    }

    /// Fetch a recorded result and advance the replay clock past its history position.
    pub fn consume_signal_external_workflow_result(&self, signal_id: &str) -> Option<EventResult> {
        self.consume_result(StateMachineDecisionType::ExternalWorkflowSignal, signal_id)
    }

    /// Fetch a recorded result and advance the replay clock past its history position.
    pub fn consume_request_cancel_external_workflow_result(
        &self,
        cancel_id: &str,
    ) -> Option<EventResult> {
        self.consume_result(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            cancel_id,
        )
    }

    /// Fetch a recorded local-activity result and advance the deterministic
    /// clock to the marker's completion time (Go advances replay time from
    /// local-activity markers).
    pub fn consume_local_activity_result(
        &self,
        activity_id: &str,
    ) -> Option<LocalActivityMarkerData> {
        let marker = self.get_local_activity_result(activity_id)?;
        self.clock
            .advance_time(marker.replay_time.timestamp_nanos_opt().unwrap_or(0));
        Some(marker)
    }

    pub fn get_activity_result(&self, activity_id: &str) -> Option<&EventResult> {
        debug!(activity_id = %activity_id, "looking up activity result");
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == StateMachineDecisionType::Activity
                && decision_id.id == activity_id
            {
                let result = self.event_results.get(sched_id);
                debug!(
                    activity_id = %activity_id,
                    has_result = result.is_some(),
                    "found activity result"
                );
                return result;
            }
        }
        debug!(
            activity_id = %activity_id,
            mapped_event_count = self.scheduled_event_id_to_decision_id.len(),
            "activity result not found"
        );
        None
    }

    pub fn get_timer_result(&self, timer_id: &str) -> Option<&EventResult> {
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == StateMachineDecisionType::Timer
                && decision_id.id == timer_id
            {
                return self.event_results.get(sched_id);
            }
        }
        None
    }

    pub fn get_child_workflow_result(&self, workflow_id: &str) -> Option<&EventResult> {
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == StateMachineDecisionType::ChildWorkflow
                && decision_id.id == workflow_id
            {
                return self.event_results.get(sched_id);
            }
        }
        None
    }

    pub fn get_signal_external_workflow_result(&self, signal_id: &str) -> Option<&EventResult> {
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == StateMachineDecisionType::ExternalWorkflowSignal
                && decision_id.id == signal_id
            {
                return self.event_results.get(sched_id);
            }
        }
        None
    }

    /// Get local activity result from replay cache
    ///
    /// Local activities are recorded as markers and their results are cached
    /// for deterministic replay.
    pub fn get_local_activity_result(&self, activity_id: &str) -> Option<LocalActivityMarkerData> {
        debug!(activity_id = %activity_id, "looking up local activity result");
        let result = self
            .local_activity_results
            .lock()
            .unwrap()
            .get(activity_id)
            .cloned();
        debug!(
            activity_id = %activity_id,
            has_result = result.is_some(),
            "local activity result lookup complete"
        );
        result
    }

    pub fn get_request_cancel_external_workflow_result(
        &self,
        cancel_id: &str,
    ) -> Option<&EventResult> {
        for (sched_id, decision_id) in &self.scheduled_event_id_to_decision_id {
            if decision_id.decision_type == StateMachineDecisionType::ExternalWorkflowCancellation
                && decision_id.id == cancel_id
            {
                return self.event_results.get(sched_id);
            }
        }
        None
    }

    /// Check if an activity has already been scheduled (from history replay).
    /// This prevents duplicate schedule decisions during replay when an
    /// activity is in-progress but not yet completed.
    pub fn is_activity_scheduled(&self, activity_id: &str) -> bool {
        for decision_id in self.scheduled_event_id_to_decision_id.values() {
            if decision_id.decision_type == StateMachineDecisionType::Activity
                && decision_id.id == activity_id
            {
                return true;
            }
        }
        false
    }

    /// Check if a timer has already been started (from history replay).
    pub fn is_timer_scheduled(&self, timer_id: &str) -> bool {
        for decision_id in self.scheduled_event_id_to_decision_id.values() {
            if decision_id.decision_type == StateMachineDecisionType::Timer
                && decision_id.id == timer_id
            {
                return true;
            }
        }
        false
    }

    /// Check if a child workflow has already been initiated (from history replay).
    pub fn is_child_workflow_initiated(&self, workflow_id: &str) -> bool {
        for decision_id in self.scheduled_event_id_to_decision_id.values() {
            if decision_id.decision_type == StateMachineDecisionType::ChildWorkflow
                && decision_id.id == workflow_id
            {
                return true;
            }
        }
        false
    }

    /// Get a side effect result by ID
    pub fn get_side_effect_result(&self, side_effect_id: u64) -> Option<&Vec<u8>> {
        self.side_effect_results.get(&side_effect_id)
    }

    /// Get a mutable side effect result by ID
    pub fn get_mutable_side_effect_result(&self, id: &str) -> Option<&Vec<u8>> {
        self.mutable_side_effects.get(id)
    }

    /// Check if we're in replay mode
    pub fn is_replay(&self) -> bool {
        self.is_replay
    }

    /// Set replay mode
    pub fn set_replay_mode(&mut self, is_replay: bool) {
        self.is_replay = is_replay;
    }

    /// Get workflow start time in nanoseconds
    pub fn get_workflow_start_time_nanos(&self) -> Option<i64> {
        self.workflow_start_time_nanos
    }

    /// Get workflow task time (current time) in nanoseconds
    pub fn get_workflow_task_time_nanos(&self) -> Option<i64> {
        self.workflow_task_time_nanos
    }

    /// Get all change versions (used to populate WorkflowContext)
    pub fn get_change_versions(&self) -> HashMap<String, i32> {
        self.change_versions.clone()
    }

    /// The event id of the most recent `DecisionTaskStarted` this engine has
    /// folded — the Go client's `workflowExecutionContextImpl.previousStartedEventID`
    /// (set from `task.GetStartedEventId()`).
    ///
    /// This is the boundary the *next* sticky decision task's incremental history
    /// resumes after (Go validates `history.Events[0].GetEventId() ==
    /// previousStartedEventID + 1` before trusting the cached state), so it is the
    /// intentional value to stamp on a cached entry.
    ///
    /// It is deliberately **not** the id of the last event in the batch: a decision
    /// task's history can carry events beyond its `DecisionTaskStarted` (e.g.
    /// buffered signals folded ahead of the boundary), and advancing the cache past
    /// the started event would make the next task's incremental append look stale.
    /// Grounding the value in the folded `DecisionTaskStarted` boundaries reflects
    /// what was actually processed rather than assuming `events.last()` is it.
    ///
    /// Returns `0` when no decision task has started yet (a first-poll engine),
    /// matching Go's zero-initialized `previousStartedEventID`.
    pub fn last_decision_started_event_id(&self) -> i64 {
        self.decision_task_boundaries
            .last()
            .map(|(event_id, _timestamp)| *event_id)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabdance_proto::shared::*;
    use crabdance_workflow::side_effect_serialization::{
        encode_mutable_side_effect_details, encode_side_effect_details, encode_version_details,
    };
    use crabdance_workflow::state_machine::{
        RequestCancelExternalWorkflowDecisionStateMachine,
        SignalExternalWorkflowDecisionStateMachine,
    };

    fn create_simple_event(event_id: i64, event_type: EventType) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type,
            version: 0,
            task_id: 1,
            attributes: None,
        }
    }

    #[test]
    fn test_replay_empty_history() {
        let mut engine = ReplayEngine::new();
        let result = engine.replay_history(&[]);
        assert!(result.is_ok());
        assert_eq!(engine.last_processed_event_id, 0);
    }

    #[test]
    fn test_workflow_start_captures_time() {
        let mut engine = ReplayEngine::new();
        let event = create_simple_event(1, EventType::WorkflowExecutionStarted);

        engine.replay_history(&[event]).unwrap();

        assert_eq!(engine.workflow_start_time_nanos, Some(1000001000));
        assert_eq!(engine.last_processed_event_id, 1);
    }

    #[test]
    fn test_decision_task_captures_time() {
        let mut engine = ReplayEngine::new();
        let event = create_simple_event(5, EventType::DecisionTaskStarted);

        engine.replay_history(&[event]).unwrap();

        assert_eq!(engine.workflow_task_time_nanos, Some(1000005000));
    }

    #[test]
    fn test_last_decision_started_event_id_is_zero_before_any_task() {
        let engine = ReplayEngine::new();
        assert_eq!(engine.last_decision_started_event_id(), 0);
    }

    #[test]
    fn test_last_decision_started_event_id_tracks_latest_started_boundary() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                create_simple_event(1, EventType::WorkflowExecutionStarted),
                create_simple_event(2, EventType::DecisionTaskScheduled),
                create_simple_event(3, EventType::DecisionTaskStarted),
                create_simple_event(4, EventType::DecisionTaskCompleted),
                create_simple_event(5, EventType::DecisionTaskScheduled),
                create_simple_event(6, EventType::DecisionTaskStarted),
            ])
            .unwrap();

        assert_eq!(engine.last_decision_started_event_id(), 6);
    }

    /// A batch whose events extend past the last `DecisionTaskStarted` (e.g. a
    /// buffered signal folded ahead of the boundary) must not advance the cached
    /// boundary past the started event — otherwise the next sticky task's
    /// incremental append would look stale. This is the case `events.last()` got
    /// wrong.
    #[test]
    fn test_last_decision_started_event_id_ignores_events_past_started() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                create_simple_event(1, EventType::WorkflowExecutionStarted),
                create_simple_event(2, EventType::DecisionTaskScheduled),
                create_simple_event(3, EventType::DecisionTaskStarted),
                create_simple_event(4, EventType::WorkflowExecutionSignaled),
            ])
            .unwrap();

        assert_eq!(engine.last_processed_event_id, 4);
        assert_eq!(
            engine.last_decision_started_event_id(),
            3,
            "boundary stays at the started event, not the trailing signal"
        );
    }

    #[test]
    fn test_signal_accumulation() {
        let mut engine = ReplayEngine::new();

        let signal1 = HistoryEvent {
            event_id: 40,
            timestamp: 1000040000,
            event_type: EventType::WorkflowExecutionSignaled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                Box::new(WorkflowExecutionSignaledEventAttributes {
                    signal_name: "test-signal".to_string(),
                    input: Some(vec![1, 2, 3]),
                    ..Default::default()
                }),
            )),
        };

        let signal2 = HistoryEvent {
            event_id: 41,
            timestamp: 1000041000,
            event_type: EventType::WorkflowExecutionSignaled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                Box::new(WorkflowExecutionSignaledEventAttributes {
                    signal_name: "test-signal".to_string(),
                    input: Some(vec![4, 5, 6]),
                    ..Default::default()
                }),
            )),
        };

        let signal3 = HistoryEvent {
            event_id: 42,
            timestamp: 1000042000,
            event_type: EventType::WorkflowExecutionSignaled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                Box::new(WorkflowExecutionSignaledEventAttributes {
                    signal_name: "other-signal".to_string(),
                    input: Some(vec![7, 8, 9]),
                    ..Default::default()
                }),
            )),
        };

        engine.replay_history(&[signal1, signal2, signal3]).unwrap();

        // Verify signals are accumulated
        assert_eq!(engine.signals.len(), 2);
        assert_eq!(engine.signals.get("test-signal").unwrap().len(), 2);
        assert_eq!(engine.signals.get("other-signal").unwrap().len(), 1);
        assert_eq!(
            engine.signals.get("test-signal").unwrap()[0].1,
            vec![1, 2, 3]
        );
        assert_eq!(
            engine.signals.get("test-signal").unwrap()[1].1,
            vec![4, 5, 6]
        );
    }

    #[test]
    fn test_cancel_requested() {
        let mut engine = ReplayEngine::new();
        assert!(!engine.cancel_gate.is_requested());
        assert!(!engine.cancel_gate.pending_delivery());

        let event = create_simple_event(50, EventType::WorkflowExecutionCancelRequested);
        engine.replay_history(&[event]).unwrap();

        // The gate now records the request at its history position and is awaiting
        // delivery (the worker delivers it at the quiesce point).
        assert!(engine.cancel_gate.is_requested());
        assert!(engine.cancel_gate.pending_delivery());
        // A result recorded after the cancel event is held back until delivery.
        assert!(engine.cancel_gate.blocks_result(51));
        assert!(!engine.cancel_gate.blocks_result(49));
    }

    #[test]
    fn test_side_effect_marker() {
        let mut engine = ReplayEngine::new();

        let details = encode_side_effect_details(&JsonDataConverter, 123, &[11, 22, 33]).unwrap();
        let marker_event = HistoryEvent {
            event_id: 60,
            timestamp: 1000060000,
            event_type: EventType::MarkerRecorded,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                MarkerRecordedEventAttributes {
                    marker_name: crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME.to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: 59,
                    ..Default::default()
                },
            ))),
        };

        engine.replay_history(&[marker_event]).unwrap();

        let result = engine.get_side_effect_result(123);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), &vec![11, 22, 33]);
    }

    #[test]
    fn test_mutable_side_effect_marker() {
        let mut engine = ReplayEngine::new();

        let details =
            encode_mutable_side_effect_details(&JsonDataConverter, "mut-id-1", &[44, 55, 66])
                .unwrap();
        let marker_event = HistoryEvent {
            event_id: 61,
            timestamp: 1000061000,
            event_type: EventType::MarkerRecorded,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                MarkerRecordedEventAttributes {
                    marker_name: crabdance_workflow::context::MUTABLE_SIDE_EFFECT_MARKER_NAME
                        .to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: 59,
                    ..Default::default()
                },
            ))),
        };

        engine.replay_history(&[marker_event]).unwrap();

        let result = engine.get_mutable_side_effect_result("mut-id-1");
        assert!(result.is_some());
        assert_eq!(result.unwrap(), &vec![44, 55, 66]);
    }

    #[test]
    fn test_version_marker() {
        let mut engine = ReplayEngine::new();

        let details = encode_version_details(&JsonDataConverter, "feature-flag-1", 3).unwrap();
        let marker_event = HistoryEvent {
            event_id: 62,
            timestamp: 1000062000,
            event_type: EventType::MarkerRecorded,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                MarkerRecordedEventAttributes {
                    marker_name: crabdance_workflow::context::VERSION_MARKER_NAME.to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: 59,
                    ..Default::default()
                },
            ))),
        };

        engine.replay_history(&[marker_event]).unwrap();

        let versions = engine.get_change_versions();
        assert_eq!(versions.get("feature-flag-1"), Some(&3));
    }

    /// A converter that frames JSON behind a sentinel prefix byte — a fully
    /// custom (non-plain-JSON) converter, so a test can prove replay decode
    /// routes marker details through the configured converter (#105).
    struct FramedConverter;

    impl DataConverter for FramedConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, crabdance_core::EncodingError> {
            let mut out = vec![0xFEu8];
            out.extend(JsonDataConverter.to_payload(value)?);
            Ok(out)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), crabdance_core::EncodingError> {
            let inner = data.strip_prefix(&[0xFEu8]).ok_or_else(|| {
                crabdance_core::EncodingError::Deserialization("missing frame".to_string())
            })?;
            JsonDataConverter.deserialize_payload(inner, f)
        }
    }

    fn marker_event(event_id: i64, marker_name: &str, details: Vec<u8>) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1_000_000_000 + event_id * 1000,
            event_type: EventType::MarkerRecorded,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::MarkerRecordedEventAttributes(Box::new(
                MarkerRecordedEventAttributes {
                    marker_name: marker_name.to_string(),
                    details: Some(details),
                    decision_task_completed_event_id: event_id - 1,
                    ..Default::default()
                },
            ))),
        }
    }

    #[test]
    fn test_side_effect_markers_use_default_multi_value_framing_unless_overridden() {
        // Side-effect / mutable / version markers route through the configured
        // converter's multi-value framing (#130). `FramedConverter` overrides
        // only the single-value `to_payload`/`deserialize_payload`, so it
        // inherits the default Go multi-value framing — its sentinel is NOT
        // applied to marker details, and they replay unchanged (the #106
        // behaviour, now as the trait default rather than hardwired). Local
        // activity markers route through the single-value converter path and
        // are sentinel-framed.
        use crabdance_workflow::local_activity::{
            encode_local_activity_marker, LocalActivityMarkerData, LOCAL_ACTIVITY_MARKER_NAME,
        };

        let converter: Arc<dyn DataConverter> = Arc::new(FramedConverter);

        // Default Go framing — plain multi-value stream, not sentinel-framed.
        let side_effect = encode_side_effect_details(converter.as_ref(), 5, &[9, 9]).unwrap();
        let mutable = encode_mutable_side_effect_details(converter.as_ref(), "mut", &[7]).unwrap();
        let version = encode_version_details(converter.as_ref(), "flag", 2).unwrap();
        assert_ne!(side_effect.first(), Some(&0xFEu8));
        assert_ne!(mutable.first(), Some(&0xFEu8));
        assert_ne!(version.first(), Some(&0xFEu8));

        // Local activity marker is sentinel-framed by the custom converter.
        let la_marker = LocalActivityMarkerData::success(
            "la-1".to_string(),
            "LA".to_string(),
            b"ok".to_vec(),
            chrono::DateTime::from_timestamp(4, 0).unwrap(),
            1,
        );
        let local_activity = encode_local_activity_marker(converter.as_ref(), &la_marker).unwrap();
        assert_eq!(local_activity.first(), Some(&0xFEu8));

        let mut engine = ReplayEngine::new();
        engine.set_converter(converter.clone());
        engine
            .replay_history(&[
                marker_event(
                    60,
                    crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME,
                    side_effect,
                ),
                marker_event(
                    61,
                    crabdance_workflow::context::MUTABLE_SIDE_EFFECT_MARKER_NAME,
                    mutable,
                ),
                marker_event(
                    62,
                    crabdance_workflow::context::VERSION_MARKER_NAME,
                    version,
                ),
                marker_event(63, LOCAL_ACTIVITY_MARKER_NAME, local_activity),
            ])
            .unwrap();

        assert_eq!(engine.get_side_effect_result(5), Some(&vec![9, 9]));
        assert_eq!(engine.get_mutable_side_effect_result("mut"), Some(&vec![7]));
        assert_eq!(engine.get_change_versions().get("flag"), Some(&2));
        let la = engine.get_local_activity_result("la-1").expect("la marker");
        assert_eq!(la.activity_type, "LA");
        assert_eq!(la.result_json, Some(b"ok".to_vec()));
    }

    #[test]
    fn test_go_framed_markers_replay_end_to_end() {
        // Markers written in the Go multi-value framing (#106) replay under the
        // default converter, recovering the original side-effect / mutable /
        // version values.
        let side_effect =
            encode_side_effect_details(&JsonDataConverter, 123, &[11, 22, 33]).unwrap();
        let mutable =
            encode_mutable_side_effect_details(&JsonDataConverter, "mut-id", &[44, 55]).unwrap();
        let version = encode_version_details(&JsonDataConverter, "flag", 3).unwrap();
        // Every marker carries the Go trailing newline.
        assert_eq!(side_effect.last(), Some(&b'\n'));
        assert_eq!(mutable.last(), Some(&b'\n'));
        assert_eq!(version.last(), Some(&b'\n'));
        let la_marker = crabdance_workflow::local_activity::LocalActivityMarkerData::success(
            "la-old".to_string(),
            "LA".to_string(),
            b"r".to_vec(),
            chrono::DateTime::from_timestamp(0, 0).unwrap(),
            0,
        );
        let local_activity = serde_json::to_vec(&la_marker).unwrap();

        // Default engine (no custom converter injected).
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                marker_event(
                    60,
                    crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME,
                    side_effect,
                ),
                marker_event(
                    61,
                    crabdance_workflow::context::MUTABLE_SIDE_EFFECT_MARKER_NAME,
                    mutable,
                ),
                marker_event(
                    62,
                    crabdance_workflow::context::VERSION_MARKER_NAME,
                    version,
                ),
                marker_event(
                    63,
                    crabdance_workflow::local_activity::LOCAL_ACTIVITY_MARKER_NAME,
                    local_activity,
                ),
            ])
            .unwrap();

        assert_eq!(engine.get_side_effect_result(123), Some(&vec![11, 22, 33]));
        assert_eq!(
            engine.get_mutable_side_effect_result("mut-id"),
            Some(&vec![44, 55])
        );
        assert_eq!(engine.get_change_versions().get("flag"), Some(&3));
        let la = engine
            .get_local_activity_result("la-old")
            .expect("la marker");
        assert_eq!(la.result_json, Some(b"r".to_vec()));
    }

    /// A converter that overrides the multi-value marker framing
    /// (`encode_values`/`decode_values`) with a JSON-array envelope — the Rust
    /// analogue of a custom Go `DataConverter.ToData(value...)` (#130).
    struct ArrayFramingConverter;

    impl DataConverter for ArrayFramingConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, crabdance_core::EncodingError> {
            JsonDataConverter.to_payload(value)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), crabdance_core::EncodingError> {
            JsonDataConverter.deserialize_payload(data, f)
        }

        fn encode_values(
            &self,
            values: &[serde_json::Value],
        ) -> Result<Vec<u8>, crabdance_core::EncodingError> {
            serde_json::to_vec(values)
                .map_err(|e| crabdance_core::EncodingError::Serialization(e.to_string()))
        }

        fn decode_values(
            &self,
            data: &[u8],
            count: usize,
        ) -> Result<Vec<serde_json::Value>, crabdance_core::EncodingError> {
            let values: Vec<serde_json::Value> = serde_json::from_slice(data)
                .map_err(|e| crabdance_core::EncodingError::Deserialization(e.to_string()))?;
            if values.len() < count {
                return Err(crabdance_core::EncodingError::Deserialization(format!(
                    "expected {count} encoded values, found {}",
                    values.len()
                )));
            }
            Ok(values.into_iter().take(count).collect())
        }
    }

    #[test]
    fn test_marker_details_replay_through_custom_multi_value_framing() {
        // A converter overriding `encode_values`/`decode_values` controls the
        // marker-details framing end-to-end (#130): markers encoded through it
        // are not in the default Go stream, and the replay engine decodes them
        // through the configured converter.
        let converter: Arc<dyn DataConverter> = Arc::new(ArrayFramingConverter);

        let side_effect = encode_side_effect_details(converter.as_ref(), 5, &[9, 9]).unwrap();
        let mutable = encode_mutable_side_effect_details(converter.as_ref(), "mut", &[7]).unwrap();
        let version = encode_version_details(converter.as_ref(), "flag", 2).unwrap();
        // Custom framing, not the default newline stream.
        assert_eq!(side_effect.first(), Some(&b'['));
        assert_eq!(mutable.first(), Some(&b'['));
        assert_eq!(version.first(), Some(&b'['));

        let events = [
            marker_event(
                60,
                crabdance_workflow::context::SIDE_EFFECT_MARKER_NAME,
                side_effect,
            ),
            marker_event(
                61,
                crabdance_workflow::context::MUTABLE_SIDE_EFFECT_MARKER_NAME,
                mutable,
            ),
            marker_event(
                62,
                crabdance_workflow::context::VERSION_MARKER_NAME,
                version,
            ),
        ];

        let mut engine = ReplayEngine::new();
        engine.set_converter(converter.clone());
        engine.replay_history(&events).unwrap();

        assert_eq!(engine.get_side_effect_result(5), Some(&vec![9, 9]));
        assert_eq!(engine.get_mutable_side_effect_result("mut"), Some(&vec![7]));
        assert_eq!(engine.get_change_versions().get("flag"), Some(&2));

        // The default converter cannot decode the custom framing — proving the
        // replay path above really went through the configured converter.
        let mut default_engine = ReplayEngine::new();
        default_engine.replay_history(&events).unwrap();
        assert_eq!(default_engine.get_side_effect_result(5), None);
        assert_eq!(default_engine.get_mutable_side_effect_result("mut"), None);
        assert_eq!(default_engine.get_change_versions().get("flag"), None);
    }

    #[test]
    fn test_replay_idempotency() {
        let mut engine = ReplayEngine::new();

        let event1 = create_simple_event(1, EventType::WorkflowExecutionStarted);
        let event2 = create_simple_event(2, EventType::DecisionTaskStarted);

        // First replay
        engine
            .replay_history(&[event1.clone(), event2.clone()])
            .unwrap();
        assert_eq!(engine.last_processed_event_id, 2);

        // Replay again - should skip already processed events
        engine.replay_history(&[event1, event2]).unwrap();
        assert_eq!(engine.last_processed_event_id, 2);
    }

    #[test]
    fn test_activity_mapping_and_lookup() {
        let mut engine = ReplayEngine::new();

        let event = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "activity-1".to_string(),
                    activity_type: Some(ActivityType {
                        name: "TestActivity".to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-tasks".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    schedule_to_close_timeout_seconds: Some(60),
                    schedule_to_start_timeout_seconds: Some(30),
                    start_to_close_timeout_seconds: Some(30),
                    heartbeat_timeout_seconds: Some(10),
                    decision_task_completed_event_id: 9,
                    ..Default::default()
                }),
            )),
        };

        assert!(!engine.is_activity_scheduled("activity-1"));
        engine.replay_history(&[event]).unwrap();
        assert!(engine.is_activity_scheduled("activity-1"));
        assert!(!engine.is_activity_scheduled("other-activity"));
    }

    #[test]
    fn test_timer_mapping_and_lookup() {
        let mut engine = ReplayEngine::new();

        let event = HistoryEvent {
            event_id: 20,
            timestamp: 1000020000,
            event_type: EventType::TimerStarted,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::TimerStartedEventAttributes(Box::new(
                TimerStartedEventAttributes {
                    timer_id: "timer-1".to_string(),
                    start_to_fire_timeout_seconds: 10,
                    decision_task_completed_event_id: 19,
                },
            ))),
        };

        assert!(!engine.is_timer_scheduled("timer-1"));
        engine.replay_history(&[event]).unwrap();
        assert!(engine.is_timer_scheduled("timer-1"));
        assert!(!engine.is_timer_scheduled("other-timer"));
    }

    #[test]
    fn test_activity_completed_stores_result() {
        let mut engine = ReplayEngine::new();

        // Schedule activity first
        let scheduled = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "activity-1".to_string(),
                    activity_type: Some(ActivityType {
                        name: "TestActivity".to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-tasks".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    schedule_to_close_timeout_seconds: Some(60),
                    schedule_to_start_timeout_seconds: Some(30),
                    start_to_close_timeout_seconds: Some(30),
                    heartbeat_timeout_seconds: Some(10),
                    decision_task_completed_event_id: 9,
                    ..Default::default()
                }),
            )),
        };

        // Complete activity
        let completed = HistoryEvent {
            event_id: 12,
            timestamp: 1000012000,
            event_type: EventType::ActivityTaskCompleted,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskCompletedEventAttributes(
                Box::new(ActivityTaskCompletedEventAttributes {
                    result: Some(vec![1, 2, 3, 4]),
                    scheduled_event_id: 10,
                    started_event_id: 11,
                    ..Default::default()
                }),
            )),
        };

        engine.replay_history(&[scheduled, completed]).unwrap();

        let result = engine.get_activity_result("activity-1");
        assert!(result.is_some());
        assert_eq!(result.unwrap().as_ref().unwrap(), &vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_activity_failed_stores_error() {
        let mut engine = ReplayEngine::new();

        let scheduled = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "activity-fail".to_string(),
                    activity_type: Some(ActivityType {
                        name: "TestActivity".to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-tasks".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    schedule_to_close_timeout_seconds: Some(60),
                    schedule_to_start_timeout_seconds: Some(30),
                    start_to_close_timeout_seconds: Some(30),
                    heartbeat_timeout_seconds: Some(10),
                    decision_task_completed_event_id: 9,
                    ..Default::default()
                }),
            )),
        };

        let failed = HistoryEvent {
            event_id: 12,
            timestamp: 1000012000,
            event_type: EventType::ActivityTaskFailed,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskFailedEventAttributes(
                Box::new(ActivityTaskFailedEventAttributes {
                    reason: Some("Test failure".to_string()),
                    details: Some(vec![5, 6, 7]),
                    scheduled_event_id: 10,
                    started_event_id: 11,
                    ..Default::default()
                }),
            )),
        };

        engine.replay_history(&[scheduled, failed]).unwrap();

        let result = engine.get_activity_result("activity-fail");
        assert!(result.is_some());
        assert!(result.unwrap().is_err());
    }

    /// An `ActivityTaskTimedOut` event resolves the activity as
    /// `ActivityError::Timeout` carrying the server's timeout type. A HEARTBEAT
    /// timeout is how a dead worker surfaces to the workflow (the failed-session
    /// signal of issue #150).
    #[test]
    fn test_activity_timed_out_stores_typed_timeout_error() {
        let mut engine = ReplayEngine::new();

        let scheduled = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    header: None,
                    activity_id: "activity-timeout".to_string(),
                    activity_type: Some(ActivityType {
                        name: "internalSessionCreationActivity".to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-tasks".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    input: None,
                    schedule_to_close_timeout_seconds: Some(60),
                    schedule_to_start_timeout_seconds: Some(30),
                    start_to_close_timeout_seconds: Some(30),
                    heartbeat_timeout_seconds: Some(5),
                    retry_policy: None,
                    decision_task_completed_event_id: 9,
                }),
            )),
        };

        let timed_out = HistoryEvent {
            event_id: 12,
            timestamp: 1000012000,
            event_type: EventType::ActivityTaskTimedOut,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskTimedOutEventAttributes(
                Box::new(
                    crabdance_proto::shared::ActivityTaskTimedOutEventAttributes {
                        details: None,
                        scheduled_event_id: 10,
                        started_event_id: 11,
                        timeout_type: crabdance_proto::shared::TimeoutType::Heartbeat,
                    },
                ),
            )),
        };

        engine.replay_history(&[scheduled, timed_out]).unwrap();

        let result = engine
            .get_activity_result("activity-timeout")
            .expect("timed-out activity records a result");
        match result {
            Err(ActivityError::Timeout(timeout_type)) => assert_eq!(
                *timeout_type,
                crabdance_proto::shared::TimeoutType::Heartbeat
            ),
            other => panic!("expected a heartbeat timeout error, got {other:?}"),
        }
    }

    /// Replay a `StartChildWorkflowExecutionInitiated` followed by a
    /// `ChildWorkflowExecutionFailed` carrying the given Go-scheme
    /// `(reason, details)` pair, and return the reconstructed result.
    fn replay_child_workflow_failure(
        workflow_id: &str,
        reason: String,
        details: Vec<u8>,
    ) -> EventResult {
        let mut engine = ReplayEngine::new();

        let initiated = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::StartChildWorkflowExecutionInitiated,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(Box::new(
                    StartChildWorkflowExecutionInitiatedEventAttributes {
                        domain: "test-domain".to_string(),
                        workflow_id: workflow_id.to_string(),
                        workflow_type: Some(WorkflowType {
                            name: "ChildWorkflow".to_string(),
                        }),
                        task_list: Some(TaskList {
                            name: "test-tasks".to_string(),
                            kind: TaskListKind::Normal,
                        }),
                        execution_start_to_close_timeout_seconds: 60,
                        task_start_to_close_timeout_seconds: 30,
                        decision_task_completed_event_id: 9,
                        ..Default::default()
                    },
                )),
            ),
        };

        let failed = HistoryEvent {
            event_id: 12,
            timestamp: 1000012000,
            event_type: EventType::ChildWorkflowExecutionFailed,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::ChildWorkflowExecutionFailedEventAttributes(Box::new(
                    ChildWorkflowExecutionFailedEventAttributes {
                        reason: Some(reason),
                        details: Some(details),
                        initiated_event_id: 10,
                        started_event_id: 11,
                        ..Default::default()
                    },
                )),
            ),
        };

        engine.replay_history(&[initiated, failed]).unwrap();

        engine
            .get_child_workflow_result(workflow_id)
            .expect("child workflow result recorded")
            .clone()
    }

    #[test]
    fn test_child_workflow_failed_reconstructs_custom_error() {
        // A custom reason (no `cadenceInternal:` prefix) must survive replay as a
        // typed `Custom` error rather than being flattened into a generic string.
        let original = ActivityError::custom("BizFailure", &serde_json::json!({"k": "v"}));
        let cadence = crate::error_encoding_bridge::activity_error_to_cadence(&original);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        let encoded_details = details.clone();

        let result = replay_child_workflow_failure("child-custom", reason, details);
        match result {
            Err(ActivityError::Custom { reason, details }) => {
                assert_eq!(reason, "BizFailure");
                // The opaque details are preserved byte-for-byte, and still decode
                // back to the value the child workflow supplied.
                assert_eq!(details, encoded_details);
                let decoded: serde_json::Value = serde_json::from_slice(&details).unwrap();
                assert_eq!(decoded, serde_json::json!({"k": "v"}));
            }
            other => panic!("expected Custom error, got {other:?}"),
        }
    }

    #[test]
    fn test_child_workflow_failed_reconstructs_timeout_error() {
        // A timeout-scheme reason must round-trip back to the same typed timeout
        // variant instead of losing the timeout type.
        let original = ActivityError::Timeout(TimeoutType::Heartbeat);
        let cadence = crate::error_encoding_bridge::activity_error_to_cadence(&original);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();

        let result = replay_child_workflow_failure("child-timeout", reason, details);
        match result {
            Err(ActivityError::Timeout(got)) => assert_eq!(got, TimeoutType::Heartbeat),
            other => panic!("expected Timeout error, got {other:?}"),
        }
    }

    #[test]
    fn test_start_child_workflow_failed_resolves_child_result_as_error() {
        // A StartChildWorkflowExecutionFailed after the Initiated event must
        // resolve the child result with the already-started failure (mirroring
        // Go's handleStartChildWorkflowExecutionFailed) and drive the child
        // state machine to a terminal state (#155).
        let mut engine = ReplayEngine::new();

        let initiated = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::StartChildWorkflowExecutionInitiated,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::StartChildWorkflowExecutionInitiatedEventAttributes(Box::new(
                    StartChildWorkflowExecutionInitiatedEventAttributes {
                        domain: "test-domain".to_string(),
                        workflow_id: "child-dup".to_string(),
                        workflow_type: Some(WorkflowType {
                            name: "ChildWorkflow".to_string(),
                        }),
                        decision_task_completed_event_id: 9,
                        ..Default::default()
                    },
                )),
            ),
        };

        let start_failed = HistoryEvent {
            event_id: 11,
            timestamp: 1000011000,
            event_type: EventType::StartChildWorkflowExecutionFailed,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(Box::new(
                    crabdance_proto::shared::StartChildWorkflowExecutionFailedEventAttributes {
                        domain: "test-domain".to_string(),
                        workflow_id: "child-dup".to_string(),
                        workflow_type: Some(WorkflowType {
                            name: "ChildWorkflow".to_string(),
                        }),
                        cause: Some(
                            "CHILD_WORKFLOW_EXECUTION_FAILED_CAUSE_WORKFLOW_ALREADY_RUNNING"
                                .to_string(),
                        ),
                        control: None,
                        initiated_event_id: 10,
                        decision_task_completed_event_id: 9,
                    },
                )),
            ),
        };

        engine.replay_history(&[initiated, start_failed]).unwrap();

        let result = engine
            .get_child_workflow_result("child-dup")
            .expect("start-child failure records a result");
        match result {
            Err(ActivityError::ExecutionFailed(msg)) => {
                let text = msg.to_string();
                assert!(
                    text.contains("already started"),
                    "error should surface the already-started failure, got: {text}"
                );
                assert!(
                    text.contains("WORKFLOW_ALREADY_RUNNING"),
                    "error should keep the recorded cause, got: {text}"
                );
            }
            other => panic!("expected ExecutionFailed error, got {other:?}"),
        }

        // The pre-initiated machine reached a terminal state, mirroring Go's
        // base initiation-failed transition (Initiated -> Completed).
        let decision_id = DecisionId::new(StateMachineDecisionType::ChildWorkflow, "child-dup");
        let machine = engine
            .decisions_helper
            .get_decision(&decision_id)
            .expect("child machine exists");
        assert!(machine.is_done(), "machine state: {:?}", machine.state());
    }

    #[test]
    fn test_activity_canceled_stores_cancelled_error() {
        let mut engine = ReplayEngine::new();

        // Schedule the activity so the state machine and scheduled-event mapping exist.
        let scheduled = HistoryEvent {
            event_id: 10,
            timestamp: 1000010000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: "activity-cancel".to_string(),
                    activity_type: Some(ActivityType {
                        name: "TestActivity".to_string(),
                    }),
                    task_list: Some(TaskList {
                        name: "test-tasks".to_string(),
                        kind: TaskListKind::Normal,
                    }),
                    schedule_to_close_timeout_seconds: Some(60),
                    schedule_to_start_timeout_seconds: Some(30),
                    start_to_close_timeout_seconds: Some(30),
                    heartbeat_timeout_seconds: Some(10),
                    decision_task_completed_event_id: 9,
                    ..Default::default()
                }),
            )),
        };

        // The server accepted the cancel request (drives the cancel-requested transition).
        let cancel_requested = HistoryEvent {
            event_id: 12,
            timestamp: 1000012000,
            event_type: EventType::ActivityTaskCancelRequested,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskCancelRequestedEventAttributes(
                Box::new(ActivityTaskCancelRequestedEventAttributes {
                    activity_id: "activity-cancel".to_string(),
                    decision_task_completed_event_id: 11,
                }),
            )),
        };

        // The terminal ActivityTaskCanceled event carries the cancellation details.
        let canceled = HistoryEvent {
            event_id: 13,
            timestamp: 1000013000,
            event_type: EventType::ActivityTaskCanceled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskCanceledEventAttributes(
                Box::new(ActivityTaskCanceledEventAttributes {
                    details: Some(vec![9, 8, 7]),
                    latest_cancel_requested_event_id: 12,
                    scheduled_event_id: 10,
                    started_event_id: 11,
                    ..Default::default()
                }),
            )),
        };

        engine
            .replay_history(&[scheduled, cancel_requested, canceled])
            .unwrap();

        // The awaiting activity future must observe the recorded cancellation
        // (surfacing as WorkflowError::Cancelled), not a hang or a spurious result,
        // and it must preserve the server-recorded cancel details.
        let result = engine.get_activity_result("activity-cancel");
        assert!(result.is_some());
        assert!(matches!(
            result.unwrap(),
            Err(ActivityError::Cancelled {
                details: Some(d),
            }) if d == &[9, 8, 7]
        ));

        // Consuming the result (as the sink does when serving the await) yields the
        // same cancellation with the same details.
        let consumed = engine.consume_activity_result("activity-cancel");
        assert!(matches!(
            consumed,
            Some(Err(ActivityError::Cancelled {
                details: Some(d),
            })) if d == vec![9, 8, 7]
        ));
    }

    #[test]
    fn test_timer_fired_stores_result() {
        let mut engine = ReplayEngine::new();

        let started = HistoryEvent {
            event_id: 20,
            timestamp: 1000020000,
            event_type: EventType::TimerStarted,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::TimerStartedEventAttributes(Box::new(
                TimerStartedEventAttributes {
                    timer_id: "timer-1".to_string(),
                    start_to_fire_timeout_seconds: 10,
                    decision_task_completed_event_id: 19,
                },
            ))),
        };

        let fired = HistoryEvent {
            event_id: 21,
            timestamp: 1000021000,
            event_type: EventType::TimerFired,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::TimerFiredEventAttributes(Box::new(
                TimerFiredEventAttributes {
                    timer_id: "timer-1".to_string(),
                    started_event_id: 20,
                },
            ))),
        };

        engine.replay_history(&[started, fired]).unwrap();

        let result = engine.get_timer_result("timer-1");
        assert!(result.is_some());
        assert!(result.unwrap().is_ok());
    }

    #[test]
    fn test_timer_canceled_stores_error() {
        let mut engine = ReplayEngine::new();

        let started = HistoryEvent {
            event_id: 20,
            timestamp: 1000020000,
            event_type: EventType::TimerStarted,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::TimerStartedEventAttributes(Box::new(
                TimerStartedEventAttributes {
                    timer_id: "timer-cancel".to_string(),
                    start_to_fire_timeout_seconds: 10,
                    decision_task_completed_event_id: 19,
                },
            ))),
        };

        let canceled = HistoryEvent {
            event_id: 22,
            timestamp: 1000022000,
            event_type: EventType::TimerCanceled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::TimerCanceledEventAttributes(Box::new(
                TimerCanceledEventAttributes {
                    timer_id: "timer-cancel".to_string(),
                    started_event_id: 20,
                    decision_task_completed_event_id: 21,
                    ..Default::default()
                },
            ))),
        };

        engine.replay_history(&[started, canceled]).unwrap();

        let result = engine.get_timer_result("timer-cancel");
        assert!(result.is_some());
        assert!(result.unwrap().is_err());
    }

    #[test]
    fn test_replay_mode_flag() {
        let mut engine = ReplayEngine::new();
        assert!(!engine.is_replay());

        engine.set_replay_mode(true);
        assert!(engine.is_replay());

        engine.set_replay_mode(false);
        assert!(!engine.is_replay());
    }

    fn schedule_activity_decision(activity_id: &str, activity_type: &str) -> Decision {
        Decision {
            decision_type: DecisionType::ScheduleActivityTask,
            attributes: Some(DecisionAttributes::ScheduleActivityTaskDecisionAttributes(
                Box::new(ScheduleActivityTaskDecisionAttributes {
                    activity_id: activity_id.to_string(),
                    activity_type: Some(ActivityType {
                        name: activity_type.to_string(),
                    }),
                    ..Default::default()
                }),
            )),
        }
    }

    fn activity_scheduled_event(event_id: i64, activity_id: &str) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::ActivityTaskScheduled,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskScheduledEventAttributes(
                Box::new(ActivityTaskScheduledEventAttributes {
                    activity_id: activity_id.to_string(),
                    activity_type: Some(ActivityType {
                        name: "TestActivity".to_string(),
                    }),
                    decision_task_completed_event_id: event_id - 1,
                    ..Default::default()
                }),
            )),
        }
    }

    fn activity_completed_event(event_id: i64, scheduled_event_id: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::ActivityTaskCompleted,
            version: 0,
            task_id: 1,
            attributes: Some(EventAttributes::ActivityTaskCompletedEventAttributes(
                Box::new(ActivityTaskCompletedEventAttributes {
                    result: Some(vec![1]),
                    scheduled_event_id,
                    started_event_id: scheduled_event_id + 1,
                    ..Default::default()
                }),
            )),
        }
    }

    #[test]
    fn test_unclaimed_resolved_decisions_are_reported_in_history_order() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                activity_scheduled_event(10, "0"),
                activity_scheduled_event(12, "1"),
                activity_completed_event(14, 10),
                activity_completed_event(15, 12),
            ])
            .unwrap();

        let unclaimed = engine.unclaimed_replay_events();
        assert_eq!(unclaimed.len(), 2);
        assert_eq!(unclaimed[0].event_id, 10);
        assert_eq!(unclaimed[1].event_id, 12);
    }

    #[test]
    fn test_unclaimed_unresolved_decision_is_not_reported() {
        // An in-flight machine (no completion event) may belong to a
        // lazily-submitted future parked in a racing combinator that this
        // replay never polled — it must not be reported as missing.
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[activity_scheduled_event(10, "0")])
            .unwrap();

        assert!(engine.unclaimed_replay_events().is_empty());
    }

    #[test]
    fn test_claimed_replay_decision_is_not_reported() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                activity_scheduled_event(10, "0"),
                activity_completed_event(12, 10),
            ])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &schedule_activity_decision("0", "TestActivity"),
        );

        assert!(engine.unclaimed_replay_events().is_empty());
        assert!(engine.take_replay_attribute_mismatches().is_empty());
    }

    #[test]
    fn test_claim_with_changed_attributes_records_mismatch() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[activity_scheduled_event(10, "0")])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &schedule_activity_decision("0", "OtherActivity"),
        );

        // Claimed (not missing), but the attribute drift is captured.
        assert!(engine.unclaimed_replay_events().is_empty());
        let mismatches = engine.take_replay_attribute_mismatches();
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].0.event_id, 10);
    }

    #[test]
    fn test_claim_input_drift_flagged_only_in_strict_mode() {
        // The recorded activity has no input; the re-emitted decision carries
        // one. Go's isDecisionMatchEvent compares inputs only under strictMode,
        // so the default (non-strict) claim pass must not flag it while a
        // strict engine must.
        let mut decision = schedule_activity_decision("0", "TestActivity");
        if let Some(DecisionAttributes::ScheduleActivityTaskDecisionAttributes(attrs)) =
            &mut decision.attributes
        {
            attrs.input = Some(vec![42]);
        }

        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[activity_scheduled_event(10, "0")])
            .unwrap();
        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &decision,
        );
        assert!(engine.take_replay_attribute_mismatches().is_empty());

        let mut strict_engine = ReplayEngine::new();
        strict_engine.set_replay_strict_mode(true);
        strict_engine
            .replay_history(&[activity_scheduled_event(10, "0")])
            .unwrap();
        strict_engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &decision,
        );
        let mismatches = strict_engine.take_replay_attribute_mismatches();
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].0.event_id, 10);
    }

    #[test]
    fn test_claim_of_unrecorded_decision_is_noop() {
        let mut engine = ReplayEngine::new();
        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &schedule_activity_decision("0", "TestActivity"),
        );
        assert!(engine.unclaimed_replay_events().is_empty());
        assert!(engine.take_replay_attribute_mismatches().is_empty());
    }

    #[test]
    fn test_prepare_decision_task_resets_claims_and_mismatches() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                activity_scheduled_event(10, "0"),
                activity_completed_event(12, 10),
            ])
            .unwrap();
        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::Activity, "0"),
            &schedule_activity_decision("0", "OtherActivity"),
        );
        assert!(engine.unclaimed_replay_events().is_empty());

        engine.prepare_decision_task(3, 0);

        // The recorded machine persists, but the claim and mismatch do not —
        // the next task's re-execution must re-claim it.
        assert_eq!(engine.unclaimed_replay_events().len(), 1);
        assert!(engine.take_replay_attribute_mismatches().is_empty());
    }

    fn signal_external_decision(signal_id: &str, workflow_id: &str, signal_name: &str) -> Decision {
        Decision {
            decision_type: DecisionType::SignalExternalWorkflowExecution,
            attributes: Some(
                DecisionAttributes::SignalExternalWorkflowExecutionDecisionAttributes(Box::new(
                    SignalExternalWorkflowExecutionDecisionAttributes {
                        workflow_execution: Some(WorkflowExecution {
                            workflow_id: workflow_id.to_string(),
                            run_id: String::new(),
                        }),
                        signal_name: signal_name.to_string(),
                        control: Some(signal_id.to_string()),
                        ..Default::default()
                    },
                )),
            ),
        }
    }

    fn signal_initiated_event(
        event_id: i64,
        signal_id: &str,
        workflow_id: &str,
        signal_name: &str,
    ) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::SignalExternalWorkflowExecutionInitiated,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(Box::new(
                    SignalExternalWorkflowExecutionInitiatedEventAttributes {
                        workflow_id: workflow_id.to_string(),
                        signal_name: signal_name.to_string(),
                        decision_task_completed_event_id: event_id - 1,
                        control: Some(signal_id.to_string()),
                        ..Default::default()
                    },
                )),
            ),
        }
    }

    fn signal_signaled_event(event_id: i64, initiated_event_id: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::ExternalWorkflowExecutionSignaled,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::ExternalWorkflowExecutionSignaledEventAttributes(Box::new(
                    ExternalWorkflowExecutionSignaledEventAttributes {
                        initiated_event_id,
                        ..Default::default()
                    },
                )),
            ),
        }
    }

    fn cancel_external_decision(cancel_id: &str, workflow_id: &str) -> Decision {
        Decision {
            decision_type: DecisionType::RequestCancelExternalWorkflowExecution,
            attributes: Some(
                DecisionAttributes::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                    Box::new(RequestCancelExternalWorkflowExecutionDecisionAttributes {
                        workflow_execution: Some(WorkflowExecution {
                            workflow_id: workflow_id.to_string(),
                            run_id: String::new(),
                        }),
                        control: Some(cancel_id.to_string()),
                        ..Default::default()
                    }),
                ),
            ),
        }
    }

    fn cancel_initiated_event(event_id: i64, cancel_id: &str, workflow_id: &str) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::RequestCancelExternalWorkflowExecutionInitiated,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(
                    Box::new(
                        RequestCancelExternalWorkflowExecutionInitiatedEventAttributes {
                            decision_task_completed_event_id: event_id - 1,
                            workflow_execution: Some(WorkflowExecution {
                                workflow_id: workflow_id.to_string(),
                                run_id: String::new(),
                            }),
                            control: Some(cancel_id.to_string()),
                            ..Default::default()
                        },
                    ),
                ),
            ),
        }
    }

    fn cancel_requested_event(event_id: i64, initiated_event_id: i64) -> HistoryEvent {
        HistoryEvent {
            event_id,
            timestamp: 1000000000 + event_id * 1000,
            event_type: EventType::ExternalWorkflowExecutionCancelRequested,
            version: 0,
            task_id: 1,
            attributes: Some(
                EventAttributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(Box::new(
                    ExternalWorkflowExecutionCancelRequestedEventAttributes {
                        initiated_event_id,
                        ..Default::default()
                    },
                )),
            ),
        }
    }

    #[test]
    fn test_signal_external_initiated_precreates_initiated_machine() {
        // An in-flight external signal (initiated, not yet completed) must be
        // absorbed by a pre-created Initiated machine, so re-emitting the same
        // decision is suppressed and no fresh decision is sent to the server.
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[signal_initiated_event(10, "sig-0", "target-wf", "go")])
            .unwrap();

        let id = DecisionId::new(StateMachineDecisionType::ExternalWorkflowSignal, "sig-0");
        assert!(engine.decisions_helper.get_decision(&id).is_some());
        // Pre-created machines are Initiated, not Created, so nothing is pending.
        assert!(engine.decisions_helper.get_pending_decisions().is_empty());

        // Re-emitting the decision is suppressed by the pre-created machine.
        let decision = Box::new(SignalExternalWorkflowDecisionStateMachine::new(
            "sig-0".to_string(),
            SignalExternalWorkflowExecutionDecisionAttributes {
                workflow_execution: Some(WorkflowExecution {
                    workflow_id: "target-wf".to_string(),
                    run_id: String::new(),
                }),
                signal_name: "go".to_string(),
                control: Some("sig-0".to_string()),
                ..Default::default()
            },
        ));
        assert!(!engine.decisions_helper.add_decision(decision));
    }

    #[test]
    fn test_unclaimed_resolved_signal_external_is_reported() {
        // A completed external signal that the current code no longer emits is a
        // missing replay decision.
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                signal_initiated_event(10, "sig-0", "target-wf", "go"),
                signal_signaled_event(12, 10),
            ])
            .unwrap();

        let unclaimed = engine.unclaimed_replay_events();
        assert_eq!(unclaimed.len(), 1);
        assert_eq!(unclaimed[0].event_id, 10);
    }

    #[test]
    fn test_claimed_signal_external_is_not_reported() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                signal_initiated_event(10, "sig-0", "target-wf", "go"),
                signal_signaled_event(12, 10),
            ])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::ExternalWorkflowSignal, "sig-0"),
            &signal_external_decision("sig-0", "target-wf", "go"),
        );

        assert!(engine.unclaimed_replay_events().is_empty());
        assert!(engine.take_replay_attribute_mismatches().is_empty());
    }

    #[test]
    fn test_signal_external_changed_signal_name_records_mismatch() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[signal_initiated_event(10, "sig-0", "target-wf", "go")])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::ExternalWorkflowSignal, "sig-0"),
            &signal_external_decision("sig-0", "target-wf", "stop"),
        );

        assert!(engine.unclaimed_replay_events().is_empty());
        let mismatches = engine.take_replay_attribute_mismatches();
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].0.event_id, 10);
    }

    #[test]
    fn test_signal_external_changed_target_workflow_records_mismatch() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[signal_initiated_event(10, "sig-0", "target-wf", "go")])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(StateMachineDecisionType::ExternalWorkflowSignal, "sig-0"),
            &signal_external_decision("sig-0", "other-wf", "go"),
        );

        assert!(engine.unclaimed_replay_events().is_empty());
        let mismatches = engine.take_replay_attribute_mismatches();
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].0.event_id, 10);
    }

    #[test]
    fn test_cancel_external_initiated_precreates_initiated_machine() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[cancel_initiated_event(10, "cancel-0", "target-wf")])
            .unwrap();

        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            "cancel-0",
        );
        assert!(engine.decisions_helper.get_decision(&id).is_some());
        assert!(engine.decisions_helper.get_pending_decisions().is_empty());

        let decision = Box::new(RequestCancelExternalWorkflowDecisionStateMachine::new(
            "cancel-0".to_string(),
            RequestCancelExternalWorkflowExecutionDecisionAttributes {
                workflow_execution: Some(WorkflowExecution {
                    workflow_id: "target-wf".to_string(),
                    run_id: String::new(),
                }),
                control: Some("cancel-0".to_string()),
                ..Default::default()
            },
        ));
        assert!(!engine.decisions_helper.add_decision(decision));
    }

    #[test]
    fn test_unclaimed_resolved_cancel_external_is_reported() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[
                cancel_initiated_event(10, "cancel-0", "target-wf"),
                cancel_requested_event(12, 10),
            ])
            .unwrap();

        let unclaimed = engine.unclaimed_replay_events();
        assert_eq!(unclaimed.len(), 1);
        assert_eq!(unclaimed[0].event_id, 10);
    }

    #[test]
    fn test_cancel_external_changed_target_workflow_records_mismatch() {
        let mut engine = ReplayEngine::new();
        engine
            .replay_history(&[cancel_initiated_event(10, "cancel-0", "target-wf")])
            .unwrap();

        engine.claim_replay_decision(
            &DecisionId::new(
                StateMachineDecisionType::ExternalWorkflowCancellation,
                "cancel-0",
            ),
            &cancel_external_decision("cancel-0", "other-wf"),
        );

        assert!(engine.unclaimed_replay_events().is_empty());
        let mismatches = engine.take_replay_attribute_mismatches();
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].0.event_id, 10);
    }

    #[test]
    fn test_multiple_signals_same_name() {
        let mut engine = ReplayEngine::new();

        for i in 0..5 {
            let signal = HistoryEvent {
                event_id: 40 + i,
                timestamp: 1000040000 + i * 1000,
                event_type: EventType::WorkflowExecutionSignaled,
                version: 0,
                task_id: 1,
                attributes: Some(EventAttributes::WorkflowExecutionSignaledEventAttributes(
                    Box::new(WorkflowExecutionSignaledEventAttributes {
                        signal_name: "batch-signal".to_string(),
                        input: Some(vec![i as u8]),
                        ..Default::default()
                    }),
                )),
            };
            engine.replay_history(&[signal]).unwrap();
        }

        assert_eq!(engine.signals.get("batch-signal").unwrap().len(), 5);
        for i in 0..5i64 {
            assert_eq!(
                engine.signals.get("batch-signal").unwrap()[i as usize],
                (40 + i, vec![i as u8])
            );
        }
    }
}
