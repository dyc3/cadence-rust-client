//! Decision state machine for workflow execution.
//!
//! This module manages the state of decisions (activities, timers, child workflows, etc.)
//! to ensure deterministic workflow execution and proper event handling.

use crabdance_proto::shared::{
    CancelTimerDecisionAttributes, CancelWorkflowExecutionDecisionAttributes,
    CompleteWorkflowExecutionDecisionAttributes, ContinueAsNewWorkflowExecutionDecisionAttributes,
    Decision as ProtoDecision, DecisionAttributes, DecisionType as ProtoDecisionType,
    FailWorkflowExecutionDecisionAttributes, RecordMarkerDecisionAttributes,
    RequestCancelActivityTaskDecisionAttributes,
    RequestCancelExternalWorkflowExecutionDecisionAttributes,
    ScheduleActivityTaskDecisionAttributes, SignalExternalWorkflowExecutionDecisionAttributes,
    StartChildWorkflowExecutionDecisionAttributes, StartTimerDecisionAttributes,
    UpsertWorkflowSearchAttributesDecisionAttributes, WorkflowExecution,
};
use std::collections::HashMap;

/// Decision states
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionState {
    /// Decision created but not yet sent
    Created,
    /// Decision sent to server
    DecisionSent,
    /// Canceled before being initiated
    CanceledBeforeInitiated,
    /// Decision initiated (server accepted)
    Initiated,
    /// Activity started executing
    Started,
    /// Canceled after initiated but before started
    CanceledAfterInitiated,
    /// Canceled after started
    CanceledAfterStarted,
    /// Cancellation decision sent
    CancellationDecisionSent,
    /// Completed after cancellation was sent
    CompletedAfterCancellationDecisionSent,
    /// Completed successfully
    Completed,
}

/// Decision type identifiers for state machine tracking
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StateMachineDecisionType {
    Activity,
    Timer,
    ChildWorkflow,
    ExternalWorkflowCancellation,
    ExternalWorkflowSignal,
    Marker,
    UpsertSearchAttributes,
    CompleteWorkflow,
    FailWorkflow,
    CancelWorkflow,
    ContinueAsNewWorkflow,
}

/// Decision ID for identifying decisions
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DecisionId {
    pub decision_type: StateMachineDecisionType,
    pub id: String,
}

impl DecisionId {
    pub fn new(decision_type: StateMachineDecisionType, id: impl Into<String>) -> Self {
        Self {
            decision_type,
            id: id.into(),
        }
    }
}

/// Trait for decision state machines
pub trait DecisionStateMachine: Send + Sync {
    /// Get current state
    fn state(&self) -> DecisionState;

    /// Get decision ID
    fn id(&self) -> &DecisionId;

    /// Check if decision is done
    fn is_done(&self) -> bool;

    /// Get the decision to send (if any)
    fn get_decision(&self) -> Option<ProtoDecision>;

    /// Cancel the decision
    fn cancel(&mut self);

    /// Handle events
    fn handle_started_event(&mut self);
    fn handle_cancel_initiated_event(&mut self);
    fn handle_canceled_event(&mut self);
    fn handle_cancel_failed_event(&mut self);
    fn handle_completion_event(&mut self);
    fn handle_initiation_failed_event(&mut self);
    fn handle_initiated_event(&mut self);

    /// Mark decision as sent
    fn handle_decision_sent(&mut self);
}

/// Base state machine implementation
pub struct DecisionStateMachineBase {
    pub id: DecisionId,
    pub state: DecisionState,
    pub history: Vec<String>,
}

impl DecisionStateMachineBase {
    pub fn new(id: DecisionId) -> Self {
        Self {
            id,
            state: DecisionState::Created,
            history: vec!["Created".to_string()],
        }
    }

    pub fn transition_to(&mut self, new_state: DecisionState) {
        self.history.push(format!("{:?}", new_state));
        self.state = new_state;
    }
}

/// Activity decision state machine.
///
/// Mirrors Go's `activityDecisionStateMachine` (`internal_decision_state_machine.go`):
/// the base transition table drives scheduling and cancellation, with activity-specific
/// overrides of `getDecision` (which also emits `RequestCancelActivityTask` from
/// `CanceledAfterInitiated`), `handleDecisionSent` and `handleCancelFailedEvent`.
///
/// Unlike a timer, an activity has no distinct "started" decision state — the base
/// `handleStartedEvent` only records history and leaves the machine in `Initiated`
/// (an `ActivityTaskStarted` event does not change the decision state), so a cancel
/// requested while the activity is running still transitions `Initiated ->
/// CanceledAfterInitiated` and emits `RequestCancelActivityTask`.
pub struct ActivityDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: ScheduleActivityTaskDecisionAttributes,
}

impl ActivityDecisionStateMachine {
    pub fn new(id: String, attributes: ScheduleActivityTaskDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::Activity,
                id,
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for ActivityDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }

    fn id(&self) -> &DecisionId {
        &self.base.id
    }

    fn is_done(&self) -> bool {
        // Mirrors Go's base `isDone`: only the terminal completion states.
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::CompletedAfterCancellationDecisionSent
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        // Mirrors Go's `activityDecisionStateMachine.getDecision`: `Created` schedules
        // the activity; `CanceledAfterInitiated` (a running activity that was cancelled)
        // emits `RequestCancelActivityTask`. Cancelling before the schedule decision is
        // sent moves the machine to `Completed` (see `cancel`), which emits nothing, so a
        // created-then-cancelled activity produces no net decisions.
        match self.base.state {
            DecisionState::Created => Some(ProtoDecision {
                decision_type: ProtoDecisionType::ScheduleActivityTask,
                attributes: Some(DecisionAttributes::ScheduleActivityTaskDecisionAttributes(
                    Box::new(self.attributes.clone()),
                )),
            }),
            DecisionState::CanceledAfterInitiated => Some(ProtoDecision {
                decision_type: ProtoDecisionType::RequestCancelActivityTask,
                attributes: Some(
                    DecisionAttributes::RequestCancelActivityTaskDecisionAttributes(Box::new(
                        RequestCancelActivityTaskDecisionAttributes {
                            activity_id: self.attributes.activity_id.clone(),
                        },
                    )),
                ),
            }),
            _ => None,
        }
    }

    fn cancel(&mut self) {
        // Mirrors Go's `decisionStateMachineBase.cancel`:
        //   Created                        -> Completed               (no decisions ever sent)
        //   DecisionSent                   -> CanceledBeforeInitiated  (await ActivityTaskScheduled)
        //   Initiated                      -> CanceledAfterInitiated   (emits RequestCancelActivityTask)
        //   Completed / already-cancelled  -> no-op (cancelling a finished activity is legal)
        match self.base.state {
            DecisionState::Created => {
                self.base.transition_to(DecisionState::Completed);
            }
            DecisionState::DecisionSent => {
                self.base
                    .transition_to(DecisionState::CanceledBeforeInitiated);
            }
            DecisionState::Initiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            // Completed / CompletedAfterCancellationDecisionSent and the intermediate
            // cancel states are legitimate no-ops (Go treats a repeat cancel as legal).
            _ => {}
        }
    }

    fn handle_started_event(&mut self) {
        // Mirrors Go's base `handleStartedEvent`: an `ActivityTaskStarted` event only
        // appends to history and does not change the decision state (activities have no
        // distinct started decision state; they stay `Initiated`).
    }

    fn handle_cancel_initiated_event(&mut self) {
        // Go's base `handleCancelInitiatedEvent` is valid only from
        // `CancellationDecisionSent`, where it performs no state change — in Go's
        // incremental model the machine already sits there when the event arrives.
        //
        // Extended for this crate's pre-seed replay model: a cache-miss replay of a
        // history whose cancel was *requested* in a prior task (an
        // `ActivityTaskCancelRequested` event with no terminal event yet) folds
        // before workflow code re-runs, so the machine still sits in `Initiated`
        // (or a cancel hold state, if fold order interleaves oddly). Advancing to
        // `CancellationDecisionSent` records the fact the event proves — the cancel
        // decision was already sent — so the re-executing workflow's `cancel()` is
        // a no-op and the `RequestCancelActivityTask` in history is not re-emitted
        // as a duplicate decision.
        if matches!(
            self.base.state,
            DecisionState::Initiated
                | DecisionState::CanceledAfterInitiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base
                .transition_to(DecisionState::CancellationDecisionSent);
        }
    }

    fn handle_canceled_event(&mut self) {
        // Go's base `handleCanceledEvent`: CancellationDecisionSent -> Completed.
        //
        // Extended for this crate's pre-seed replay model (mirrors the timer machine): a
        // full (cache-miss) replay reconstructs the activity only up to `Initiated` from
        // the `ActivityTaskScheduled` event, so a recorded `ActivityTaskCanceled` must
        // also drive it to a terminal, no-decision state. Without this, the re-executing
        // workflow's `cancel()` would move the machine `Initiated -> CanceledAfterInitiated`
        // and wrongly re-emit a `RequestCancelActivityTask` decision already in history.
        if matches!(
            self.base.state,
            DecisionState::CancellationDecisionSent
                | DecisionState::Initiated
                | DecisionState::CanceledAfterInitiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_cancel_failed_event(&mut self) {
        // Mirrors Go's `activityDecisionStateMachine.handleCancelFailedEvent`:
        //   CancellationDecisionSent               -> Initiated (cancel didn't take)
        //   CompletedAfterCancellationDecisionSent -> Completed (base)
        match self.base.state {
            DecisionState::CancellationDecisionSent => {
                self.base.transition_to(DecisionState::Initiated);
            }
            DecisionState::CompletedAfterCancellationDecisionSent => {
                self.base.transition_to(DecisionState::Completed);
            }
            _ => {}
        }
    }

    fn handle_completion_event(&mut self) {
        // Mirrors Go's base `handleCompletionEvent`:
        //   Initiated | CanceledAfterInitiated -> Completed
        //   CancellationDecisionSent           -> CompletedAfterCancellationDecisionSent
        match self.base.state {
            DecisionState::Initiated | DecisionState::CanceledAfterInitiated => {
                self.base.transition_to(DecisionState::Completed);
            }
            DecisionState::CancellationDecisionSent => {
                self.base
                    .transition_to(DecisionState::CompletedAfterCancellationDecisionSent);
            }
            _ => {}
        }
    }

    fn handle_initiation_failed_event(&mut self) {
        // Mirrors Go's base `handleInitiationFailedEvent`.
        if matches!(
            self.base.state,
            DecisionState::Initiated
                | DecisionState::DecisionSent
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiated_event(&mut self) {
        // Mirrors Go's base `handleInitiatedEvent`:
        //   DecisionSent             -> Initiated
        //   CanceledBeforeInitiated  -> CanceledAfterInitiated (an activity cancelled while
        //                               the ScheduleActivityTask was in flight now owes a
        //                               RequestCancelActivityTask)
        match self.base.state {
            DecisionState::DecisionSent => {
                self.base.transition_to(DecisionState::Initiated);
            }
            DecisionState::CanceledBeforeInitiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            _ => {}
        }
    }

    fn handle_decision_sent(&mut self) {
        // Mirrors Go's `activityDecisionStateMachine.handleDecisionSent`:
        //   CanceledAfterInitiated -> CancellationDecisionSent (RequestCancelActivityTask sent)
        //   Created                -> DecisionSent              (ScheduleActivityTask sent)
        match self.base.state {
            DecisionState::CanceledAfterInitiated => {
                self.base
                    .transition_to(DecisionState::CancellationDecisionSent);
            }
            DecisionState::Created => {
                self.base.transition_to(DecisionState::DecisionSent);
            }
            _ => {}
        }
    }
}

/// Timer decision state machine
pub struct TimerDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: StartTimerDecisionAttributes,
    canceled: bool,
}

impl TimerDecisionStateMachine {
    pub fn new(id: String, attributes: StartTimerDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::Timer,
                id,
            )),
            attributes,
            canceled: false,
        }
    }
}

impl DecisionStateMachine for TimerDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }

    fn id(&self) -> &DecisionId {
        &self.base.id
    }

    fn is_done(&self) -> bool {
        // Mirrors Go's `timerDecisionStateMachine.isDone`: a timer is done once it
        // completes *or* is cancelled. The `canceled` flag makes the timer future
        // resolve as soon as cancellation is requested, even though the machine may
        // still owe a `CancelTimer` decision.
        self.base.state == DecisionState::Completed || self.canceled
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        // Mirrors Go's `timerDecisionStateMachine.getDecision`: only two states emit
        // a decision — `Created` starts the timer, `CanceledAfterInitiated` cancels a
        // started timer. Cancelling before the `StartTimer` decision is sent moves the
        // machine to `Completed` (see `cancel`), which emits nothing, so a
        // created-then-cancelled timer produces no net decisions.
        match self.base.state {
            DecisionState::Created => Some(ProtoDecision {
                decision_type: ProtoDecisionType::StartTimer,
                attributes: Some(DecisionAttributes::StartTimerDecisionAttributes(Box::new(
                    self.attributes.clone(),
                ))),
            }),
            DecisionState::CanceledAfterInitiated => Some(ProtoDecision {
                decision_type: ProtoDecisionType::CancelTimer,
                attributes: Some(DecisionAttributes::CancelTimerDecisionAttributes(Box::new(
                    CancelTimerDecisionAttributes {
                        timer_id: self.attributes.timer_id.clone(),
                    },
                ))),
            }),
            _ => None,
        }
    }

    fn cancel(&mut self) {
        // Mirrors Go's `decisionStateMachineBase.cancel` (via the timer override that
        // sets `canceled`):
        //   Created                        -> Completed              (no decisions ever sent)
        //   DecisionSent                   -> CanceledBeforeInitiated (await TimerStarted)
        //   Initiated                      -> CanceledAfterInitiated  (emits CancelTimer)
        //   Completed / already-cancelled  -> no-op (cancelling a finished timer is legal)
        self.canceled = true;
        match self.base.state {
            DecisionState::Created => {
                self.base.transition_to(DecisionState::Completed);
            }
            DecisionState::DecisionSent => {
                self.base
                    .transition_to(DecisionState::CanceledBeforeInitiated);
            }
            DecisionState::Initiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            // Completed / CompletedAfterCancellationDecisionSent and the intermediate
            // cancel states are legitimate no-ops (Go treats a repeat cancel as legal).
            _ => {}
        }
    }

    fn handle_started_event(&mut self) {
        // Timers have no started event (Go's base `handleStartedEvent` only appends
        // to history and does not change state).
    }

    fn handle_cancel_initiated_event(&mut self) {
        // Go's base `handleCancelInitiatedEvent` performs no state change (it is only
        // valid from `CancellationDecisionSent`); timers never observe a distinct
        // cancel-initiated history event, so this is a no-op.
    }

    fn handle_canceled_event(&mut self) {
        // Go's base `handleCanceledEvent`: CancellationDecisionSent -> Completed.
        //
        // Extended for this crate's pre-seed replay model: a full (cache-miss) replay
        // reconstructs the timer only up to `Initiated` from the `TimerStarted` event,
        // so a recorded `TimerCanceled` must also drive it to a terminal, no-decision
        // state. Without this, the re-executing workflow's `cancel()` would move the
        // machine `Initiated -> CanceledAfterInitiated` and wrongly re-emit a
        // `CancelTimer` decision that is already in history.
        self.canceled = true;
        if matches!(
            self.base.state,
            DecisionState::CancellationDecisionSent
                | DecisionState::Initiated
                | DecisionState::CanceledAfterInitiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_cancel_failed_event(&mut self) {
        // Mirrors Go's `timerDecisionStateMachine.handleCancelFailedEvent`:
        //   CancellationDecisionSent               -> Initiated (cancel didn't take; timer lives on)
        //   CompletedAfterCancellationDecisionSent -> Completed
        match self.base.state {
            DecisionState::CancellationDecisionSent => {
                self.base.transition_to(DecisionState::Initiated);
            }
            DecisionState::CompletedAfterCancellationDecisionSent => {
                self.base.transition_to(DecisionState::Completed);
            }
            _ => {}
        }
    }

    fn handle_completion_event(&mut self) {
        // Mirrors Go's base `handleCompletionEvent` (timer fired):
        //   Initiated | CanceledAfterInitiated -> Completed
        //   CancellationDecisionSent           -> CompletedAfterCancellationDecisionSent
        match self.base.state {
            DecisionState::Initiated | DecisionState::CanceledAfterInitiated => {
                self.base.transition_to(DecisionState::Completed);
            }
            DecisionState::CancellationDecisionSent => {
                self.base
                    .transition_to(DecisionState::CompletedAfterCancellationDecisionSent);
            }
            _ => {}
        }
    }

    fn handle_initiation_failed_event(&mut self) {
        // Mirrors Go's base `handleInitiationFailedEvent`.
        if matches!(
            self.base.state,
            DecisionState::Initiated
                | DecisionState::DecisionSent
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiated_event(&mut self) {
        // Mirrors Go's base `handleInitiatedEvent`:
        //   DecisionSent             -> Initiated
        //   CanceledBeforeInitiated  -> CanceledAfterInitiated (a timer cancelled while the
        //                               StartTimer was in flight now owes a CancelTimer)
        match self.base.state {
            DecisionState::DecisionSent => {
                self.base.transition_to(DecisionState::Initiated);
            }
            DecisionState::CanceledBeforeInitiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            _ => {}
        }
    }

    fn handle_decision_sent(&mut self) {
        // Mirrors Go's `timerDecisionStateMachine.handleDecisionSent`:
        //   CanceledAfterInitiated -> CancellationDecisionSent (the CancelTimer was sent)
        //   Created                -> DecisionSent              (the StartTimer was sent)
        match self.base.state {
            DecisionState::CanceledAfterInitiated => {
                self.base
                    .transition_to(DecisionState::CancellationDecisionSent);
            }
            DecisionState::Created => {
                self.base.transition_to(DecisionState::DecisionSent);
            }
            _ => {}
        }
    }
}

/// Child workflow decision state machine
pub struct ChildWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: StartChildWorkflowExecutionDecisionAttributes,
}

impl ChildWorkflowDecisionStateMachine {
    pub fn new(id: String, attributes: StartChildWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::ChildWorkflow,
                id,
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for ChildWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }

    fn id(&self) -> &DecisionId {
        &self.base.id
    }

    fn is_done(&self) -> bool {
        // Mirrors Go's base `isDone`: only the terminal completion states. The
        // in-flight cancel states (CanceledBeforeInitiated / CanceledAfterInitiated
        // / CanceledAfterStarted) are *not* done — a cancelled child still owes a
        // RequestCancelExternalWorkflowExecution decision and its terminal event.
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::CompletedAfterCancellationDecisionSent
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        // Mirrors Go's `childWorkflowDecisionStateMachine.getDecision`:
        //   Created              -> StartChildWorkflowExecution
        //   CanceledAfterStarted -> child-only RequestCancelExternalWorkflowExecution
        // (built from the stored start attributes; run id left empty so the server
        // targets the child by workflow id, ChildWorkflowOnly=true).
        match self.base.state {
            DecisionState::Created => Some(ProtoDecision {
                decision_type: ProtoDecisionType::StartChildWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::StartChildWorkflowExecutionDecisionAttributes(Box::new(
                        self.attributes.clone(),
                    )),
                ),
            }),
            DecisionState::CanceledAfterStarted => Some(ProtoDecision {
                decision_type: ProtoDecisionType::RequestCancelExternalWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                        Box::new(RequestCancelExternalWorkflowExecutionDecisionAttributes {
                            domain: self.attributes.domain.clone(),
                            workflow_execution: Some(WorkflowExecution {
                                workflow_id: self.attributes.workflow_id.clone(),
                                run_id: String::new(),
                            }),
                            control: None,
                            child_workflow_only: true,
                        }),
                    ),
                ),
            }),
            _ => None,
        }
    }

    fn cancel(&mut self) {
        // Mirrors Go's `childWorkflowDecisionStateMachine.cancel` (the Started
        // override plus the base transitions):
        //   Created      -> Completed               (start decision never emitted; drop it)
        //   DecisionSent -> CanceledBeforeInitiated (await StartChildWorkflowExecutionInitiated)
        //   Initiated    -> CanceledAfterInitiated  (hold; forwarded once the child starts)
        //   Started      -> CanceledAfterStarted    (emits RequestCancelExternalWorkflowExecution)
        //   otherwise    -> no-op (repeat/late cancel is legal)
        match self.base.state {
            DecisionState::Created => {
                self.base.transition_to(DecisionState::Completed);
            }
            DecisionState::DecisionSent => {
                self.base
                    .transition_to(DecisionState::CanceledBeforeInitiated);
            }
            DecisionState::Initiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            DecisionState::Started => {
                self.base.transition_to(DecisionState::CanceledAfterStarted);
            }
            _ => {}
        }
    }

    fn handle_started_event(&mut self) {
        // Mirrors Go's `childWorkflowDecisionStateMachine.handleStartedEvent`:
        //   Initiated              -> Started
        //   CanceledAfterInitiated -> CanceledAfterStarted (v0.18.4 hold-and-forward:
        //     a cancel that landed before the started event is forwarded once the
        //     child starts, emitting the request-cancel decision from Started).
        match self.base.state {
            DecisionState::Initiated => {
                self.base.transition_to(DecisionState::Started);
            }
            DecisionState::CanceledAfterInitiated => {
                self.base.transition_to(DecisionState::CanceledAfterStarted);
            }
            _ => {}
        }
    }

    fn handle_cancel_initiated_event(&mut self) {
        // The server accepted the child-only RequestCancelExternalWorkflowExecution.
        // Go reaches CancellationDecisionSent via handleDecisionSent from
        // CanceledAfterStarted; this crate's pre-seed replay model drives it from the
        // folded RequestCancelExternalWorkflowExecutionInitiated event instead, so
        // accept CanceledAfterStarted (and tolerate CanceledAfterInitiated).
        //
        // `Started` is also accepted: a cache-miss replay of a history whose cancel
        // was requested in a *prior* task folds this event while the machine still
        // sits in `Started` (the fold runs before the re-executing workflow's
        // cancel()). The event proves the cancel decision was already sent, so
        // recording CancellationDecisionSent here keeps the re-execution's cancel()
        // a no-op instead of re-emitting the request-cancel decision.
        if matches!(
            self.base.state,
            DecisionState::Started
                | DecisionState::CanceledAfterInitiated
                | DecisionState::CanceledAfterStarted
        ) {
            self.base
                .transition_to(DecisionState::CancellationDecisionSent);
        }
    }

    fn handle_canceled_event(&mut self) {
        // Go's `childWorkflowDecisionStateMachine.handleCanceledEvent`:
        //   Started -> Completed; else base (CancellationDecisionSent -> Completed).
        //
        // Extended for this crate's pre-seed replay model (mirrors the activity/timer
        // machines): a full (cache-miss) replay reconstructs the child only up to
        // Initiated from StartChildWorkflowExecutionInitiated, so a recorded
        // ChildWorkflowExecutionCanceled must drive whatever in-flight cancel state
        // the machine is in to a terminal, no-decision state. Without this, the
        // re-executing workflow's cancel() would resurrect a
        // RequestCancelExternalWorkflowExecution decision already in history.
        if matches!(
            self.base.state,
            DecisionState::CancellationDecisionSent
                | DecisionState::Initiated
                | DecisionState::Started
                | DecisionState::CanceledAfterInitiated
                | DecisionState::CanceledAfterStarted
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_cancel_failed_event(&mut self) {
        // Mirrors Go's `childWorkflowDecisionStateMachine.handleCancelFailedEvent`:
        //   CancellationDecisionSent -> Started (the cancel didn't take; child lives on).
        if self.base.state == DecisionState::CancellationDecisionSent {
            self.base.transition_to(DecisionState::Started);
        }
    }

    fn handle_completion_event(&mut self) {
        if matches!(
            self.base.state,
            DecisionState::Initiated
                | DecisionState::Started
                | DecisionState::CanceledAfterStarted
                | DecisionState::CancellationDecisionSent
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiation_failed_event(&mut self) {
        // Mirrors Go's decisionStateMachineBase.handleInitiationFailedEvent:
        // the failed event follows the Initiated event in history
        // (StartChildWorkflowExecutionInitiated then
        // StartChildWorkflowExecutionFailed), so the machine is normally in
        // Initiated — not just DecisionSent — when it arrives.
        if matches!(
            self.base.state,
            DecisionState::DecisionSent
                | DecisionState::Initiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiated_event(&mut self) {
        // Mirrors Go's base `handleInitiatedEvent`:
        //   DecisionSent            -> Initiated
        //   CanceledBeforeInitiated -> CanceledAfterInitiated (a child cancelled while
        //                              StartChildWorkflowExecution was in flight)
        match self.base.state {
            DecisionState::DecisionSent => {
                self.base.transition_to(DecisionState::Initiated);
            }
            DecisionState::CanceledBeforeInitiated => {
                self.base
                    .transition_to(DecisionState::CanceledAfterInitiated);
            }
            _ => {}
        }
    }

    fn handle_decision_sent(&mut self) {
        // Mirrors Go's `childWorkflowDecisionStateMachine.handleDecisionSent`:
        //   CanceledAfterStarted -> CancellationDecisionSent (request-cancel was sent)
        //   Created              -> DecisionSent (StartChildWorkflowExecution was sent)
        // The CanceledAfterStarted arm is what stops a request-cancel emitted on one
        // task from being re-emitted on the next (it is no longer in a get_decision
        // state), mirroring the activity/timer overrides.
        match self.base.state {
            DecisionState::CanceledAfterStarted => {
                self.base
                    .transition_to(DecisionState::CancellationDecisionSent);
            }
            DecisionState::Created => {
                self.base.transition_to(DecisionState::DecisionSent);
            }
            _ => {}
        }
    }
}

/// Complete workflow decision state machine
pub struct CompleteWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: CompleteWorkflowExecutionDecisionAttributes,
}

impl CompleteWorkflowDecisionStateMachine {
    pub fn new(attributes: CompleteWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::CompleteWorkflow,
                "complete",
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for CompleteWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        self.base.state == DecisionState::Completed
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::CompleteWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::CompleteWorkflowExecutionDecisionAttributes(Box::new(
                        self.attributes.clone(),
                    )),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {}
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {}
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {}
    fn handle_initiation_failed_event(&mut self) {}
    fn handle_initiated_event(&mut self) {}

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Fail workflow decision state machine
pub struct FailWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: FailWorkflowExecutionDecisionAttributes,
}

impl FailWorkflowDecisionStateMachine {
    pub fn new(attributes: FailWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::FailWorkflow,
                "fail",
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for FailWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        self.base.state == DecisionState::Completed
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::FailWorkflowExecution,
                attributes: Some(DecisionAttributes::FailWorkflowExecutionDecisionAttributes(
                    Box::new(self.attributes.clone()),
                )),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {}
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {}
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {}
    fn handle_initiation_failed_event(&mut self) {}
    fn handle_initiated_event(&mut self) {}

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Cancel workflow decision state machine.
///
/// Mirrors [`FailWorkflowDecisionStateMachine`]: a synchronous close decision
/// emitting `CancelWorkflowExecution` from `Created`. Selected (instead of the
/// fail machine) when the workflow's terminal error `is_cancelled()`, matching
/// Go's close-decision selection in `completeWorkflow`.
pub struct CancelWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: CancelWorkflowExecutionDecisionAttributes,
}

impl CancelWorkflowDecisionStateMachine {
    pub fn new(attributes: CancelWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::CancelWorkflow,
                "cancel",
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for CancelWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        self.base.state == DecisionState::Completed
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::CancelWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::CancelWorkflowExecutionDecisionAttributes(Box::new(
                        self.attributes.clone(),
                    )),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {}
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {}
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {}
    fn handle_initiation_failed_event(&mut self) {}
    fn handle_initiated_event(&mut self) {}

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Continue as new workflow decision state machine
pub struct ContinueAsNewWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: ContinueAsNewWorkflowExecutionDecisionAttributes,
}

impl ContinueAsNewWorkflowDecisionStateMachine {
    pub fn new(attributes: ContinueAsNewWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::ContinueAsNewWorkflow,
                "continue_as_new",
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for ContinueAsNewWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        self.base.state == DecisionState::Completed
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::ContinueAsNewWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::ContinueAsNewWorkflowExecutionDecisionAttributes(Box::new(
                        self.attributes.clone(),
                    )),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {}
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {}
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {}
    fn handle_initiation_failed_event(&mut self) {}
    fn handle_initiated_event(&mut self) {}

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Signal external workflow decision state machine
pub struct SignalExternalWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: SignalExternalWorkflowExecutionDecisionAttributes,
}

impl SignalExternalWorkflowDecisionStateMachine {
    pub fn new(id: String, attributes: SignalExternalWorkflowExecutionDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::ExternalWorkflowSignal,
                id,
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for SignalExternalWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::CanceledBeforeInitiated
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::SignalExternalWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::SignalExternalWorkflowExecutionDecisionAttributes(
                        Box::new(self.attributes.clone()),
                    ),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base
                .transition_to(DecisionState::CanceledBeforeInitiated);
        }
    }
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {
        // Not applicable for signal
    }
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {
        if matches!(
            self.base.state,
            DecisionState::Initiated | DecisionState::DecisionSent
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }
    fn handle_initiation_failed_event(&mut self) {
        // Mirrors Go's decisionStateMachineBase.handleInitiationFailedEvent:
        // the failed event follows the Initiated event in history, so the
        // machine is normally in Initiated when it arrives.
        if matches!(
            self.base.state,
            DecisionState::DecisionSent
                | DecisionState::Initiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }
    fn handle_initiated_event(&mut self) {
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Initiated);
        }
    }

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Request cancel external workflow decision state machine
pub struct RequestCancelExternalWorkflowDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: RequestCancelExternalWorkflowExecutionDecisionAttributes,
}

impl RequestCancelExternalWorkflowDecisionStateMachine {
    pub fn new(
        id: String,
        attributes: RequestCancelExternalWorkflowExecutionDecisionAttributes,
    ) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::ExternalWorkflowCancellation,
                id,
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for RequestCancelExternalWorkflowDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }
    fn id(&self) -> &DecisionId {
        &self.base.id
    }
    fn is_done(&self) -> bool {
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::CanceledBeforeInitiated
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::RequestCancelExternalWorkflowExecution,
                attributes: Some(
                    DecisionAttributes::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                        Box::new(self.attributes.clone()),
                    ),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base
                .transition_to(DecisionState::CanceledBeforeInitiated);
        }
    }
    fn handle_started_event(&mut self) {}
    fn handle_cancel_initiated_event(&mut self) {}
    fn handle_canceled_event(&mut self) {}
    fn handle_cancel_failed_event(&mut self) {}
    fn handle_completion_event(&mut self) {
        if matches!(
            self.base.state,
            DecisionState::Initiated | DecisionState::DecisionSent
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }
    fn handle_initiation_failed_event(&mut self) {
        // Mirrors Go's decisionStateMachineBase.handleInitiationFailedEvent:
        // the failed event follows the Initiated event in history, so the
        // machine is normally in Initiated when it arrives.
        if matches!(
            self.base.state,
            DecisionState::DecisionSent
                | DecisionState::Initiated
                | DecisionState::CanceledBeforeInitiated
        ) {
            self.base.transition_to(DecisionState::Completed);
        }
    }
    fn handle_initiated_event(&mut self) {
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Initiated);
        }
    }

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
        }
    }
}

/// Marker decision state machine for side effects and versioning
pub struct MarkerDecisionStateMachine {
    base: DecisionStateMachineBase,
    #[expect(dead_code)]
    marker_name: String,
    attributes: RecordMarkerDecisionAttributes,
}

impl MarkerDecisionStateMachine {
    pub fn new(id: String, attributes: RecordMarkerDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::Marker,
                id,
            )),
            marker_name: attributes.marker_name.clone(),
            attributes,
        }
    }
}

impl DecisionStateMachine for MarkerDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }

    fn id(&self) -> &DecisionId {
        &self.base.id
    }

    fn is_done(&self) -> bool {
        // Markers are synchronous - they're done immediately after being sent
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::DecisionSent
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        // Markers are recorded immediately in Created state
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::RecordMarker,
                attributes: Some(DecisionAttributes::RecordMarkerDecisionAttributes(
                    Box::new(self.attributes.clone()),
                )),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {
        // Markers cannot be cancelled
    }

    fn handle_started_event(&mut self) {
        // Markers don't have started events
    }

    fn handle_cancel_initiated_event(&mut self) {
        // Markers cannot be cancelled
    }

    fn handle_canceled_event(&mut self) {
        // Markers cannot be cancelled
    }

    fn handle_cancel_failed_event(&mut self) {
        // Markers cannot be cancelled
    }

    fn handle_completion_event(&mut self) {
        // Markers complete immediately
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiation_failed_event(&mut self) {
        // Markers don't fail initiation
    }

    fn handle_initiated_event(&mut self) {
        // Markers complete immediately after being initiated
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
            // Markers complete immediately since they're synchronous
            self.base.transition_to(DecisionState::Completed);
        }
    }
}

/// State machine for an upsert-search-attributes decision.
///
/// Like a marker, this decision is synchronous: it is emitted immediately and
/// considered complete once sent (it has no server-side lifecycle to await).
pub struct UpsertSearchAttributesDecisionStateMachine {
    base: DecisionStateMachineBase,
    attributes: UpsertWorkflowSearchAttributesDecisionAttributes,
}

impl UpsertSearchAttributesDecisionStateMachine {
    pub fn new(id: String, attributes: UpsertWorkflowSearchAttributesDecisionAttributes) -> Self {
        Self {
            base: DecisionStateMachineBase::new(DecisionId::new(
                StateMachineDecisionType::UpsertSearchAttributes,
                id,
            )),
            attributes,
        }
    }
}

impl DecisionStateMachine for UpsertSearchAttributesDecisionStateMachine {
    fn state(&self) -> DecisionState {
        self.base.state
    }

    fn id(&self) -> &DecisionId {
        &self.base.id
    }

    fn is_done(&self) -> bool {
        matches!(
            self.base.state,
            DecisionState::Completed | DecisionState::DecisionSent
        )
    }

    fn get_decision(&self) -> Option<ProtoDecision> {
        if self.base.state == DecisionState::Created {
            Some(ProtoDecision {
                decision_type: ProtoDecisionType::UpsertWorkflowSearchAttributes,
                attributes: Some(
                    DecisionAttributes::UpsertWorkflowSearchAttributesDecisionAttributes(Box::new(
                        self.attributes.clone(),
                    )),
                ),
            })
        } else {
            None
        }
    }

    fn cancel(&mut self) {}

    fn handle_started_event(&mut self) {}

    fn handle_cancel_initiated_event(&mut self) {}

    fn handle_canceled_event(&mut self) {}

    fn handle_cancel_failed_event(&mut self) {}

    fn handle_completion_event(&mut self) {
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_initiation_failed_event(&mut self) {}

    fn handle_initiated_event(&mut self) {
        if self.base.state == DecisionState::DecisionSent {
            self.base.transition_to(DecisionState::Completed);
        }
    }

    fn handle_decision_sent(&mut self) {
        if self.base.state == DecisionState::Created {
            self.base.transition_to(DecisionState::DecisionSent);
            self.base.transition_to(DecisionState::Completed);
        }
    }
}

/// Decision helper for managing multiple decisions
pub struct DecisionsHelper {
    decisions: HashMap<DecisionId, Box<dyn DecisionStateMachine>>,
    ordered_decisions: Vec<DecisionId>,
}

impl DecisionsHelper {
    pub fn new() -> Self {
        Self {
            decisions: HashMap::new(),
            ordered_decisions: Vec::new(),
        }
    }

    /// Add a decision. Returns true if added, false if duplicate.
    pub fn add_decision(&mut self, decision: Box<dyn DecisionStateMachine>) -> bool {
        let id = decision.id().clone();

        // Prevent duplicate decisions with same ID
        if self.decisions.contains_key(&id) {
            return false;
        }

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, decision);
        true
    }

    /// Get all decisions that need to be sent
    pub fn get_pending_decisions(&self) -> Vec<ProtoDecision> {
        self.ordered_decisions
            .iter()
            .filter_map(|id| self.decisions.get(id))
            .filter_map(|d| d.get_decision())
            .collect()
    }

    /// Get a decision by ID
    pub fn get_decision(&mut self, id: &DecisionId) -> Option<&mut Box<dyn DecisionStateMachine>> {
        self.decisions.get_mut(id)
    }

    /// Mark all created decisions as sent
    pub fn mark_decisions_sent(&mut self) {
        for id in &self.ordered_decisions {
            if let Some(decision) = self.decisions.get_mut(id) {
                // `Created` machines just sent their schedule/start decision;
                // `CanceledAfterInitiated`/`CanceledAfterStarted` machines just
                // sent their cancel decision (`RequestCancelActivityTask`,
                // `CancelTimer`, child request-cancel) and must advance to
                // `CancellationDecisionSent` so a later decision task does not
                // re-emit the same cancel (Go marks each emitted decision sent).
                if matches!(
                    decision.state(),
                    DecisionState::Created
                        | DecisionState::CanceledAfterInitiated
                        | DecisionState::CanceledAfterStarted
                ) {
                    decision.handle_decision_sent();
                }
            }
        }
    }

    /// Check if all decisions are done
    pub fn all_done(&self) -> bool {
        self.decisions.values().all(|d| d.is_done())
    }

    /// Handle activity scheduled event
    pub fn handle_activity_scheduled(&mut self, _scheduled_event_id: i64, activity_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiated_event();
        }
    }

    /// Handle activity started event
    pub fn handle_activity_started(&mut self, activity_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_started_event();
        }
    }

    /// Handle activity completed/failed event
    pub fn handle_activity_closed(&mut self, activity_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_completion_event();
        }
    }

    /// Handle an `ActivityTaskCancelRequested` history event (the server accepted a
    /// `RequestCancelActivityTask` decision). Mirrors Go's
    /// `handleActivityTaskCancelRequested`.
    pub fn handle_activity_cancel_requested(&mut self, activity_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_cancel_initiated_event();
        }
    }

    /// Handle an `ActivityTaskCanceled` history event. Mirrors Go's
    /// `handleActivityTaskCanceled`; the activity machine's `handle_canceled_event`
    /// drives the pre-seeded (replay) machine to a terminal, no-decision state.
    pub fn handle_activity_canceled(&mut self, activity_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_canceled_event();
        }
    }

    /// Handle timer started event
    pub fn handle_timer_started(&mut self, timer_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Timer, timer_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiated_event();
        }
    }

    /// Handle timer fired event
    pub fn handle_timer_fired(&mut self, timer_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Timer, timer_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_completion_event();
        }
    }

    /// Handle timer canceled event
    pub fn handle_timer_canceled(&mut self, timer_id: &str) {
        let id = DecisionId::new(StateMachineDecisionType::Timer, timer_id.to_string());
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_canceled_event();
        }
    }

    /// Handle child workflow initiated event
    pub fn handle_child_workflow_initiated(&mut self, workflow_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ChildWorkflow,
            workflow_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiated_event();
        }
    }

    /// Handle child workflow started event
    pub fn handle_child_workflow_started(&mut self, workflow_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ChildWorkflow,
            workflow_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_started_event();
        }
    }

    /// Handle a `StartChildWorkflowExecutionFailed` event (the child could not
    /// be started, e.g. its workflow id was already running). Mirrors Go's
    /// `decisionsHelper.handleStartChildWorkflowExecutionFailed`.
    pub fn handle_child_workflow_initiation_failed(&mut self, workflow_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ChildWorkflow,
            workflow_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiation_failed_event();
        }
    }

    /// Handle child workflow completed/failed/canceled/timed_out event
    pub fn handle_child_workflow_closed(&mut self, workflow_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ChildWorkflow,
            workflow_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_completion_event();
        }
    }

    pub fn complete_workflow_execution(&mut self, result: Vec<u8>) {
        let attrs = CompleteWorkflowExecutionDecisionAttributes {
            result: Some(result),
        };
        let decision = Box::new(CompleteWorkflowDecisionStateMachine::new(attrs));
        self.add_decision(decision);
    }

    pub fn fail_workflow_execution(&mut self, reason: String, details: Vec<u8>) {
        let attrs = FailWorkflowExecutionDecisionAttributes {
            reason: Some(reason),
            details: Some(details),
        };
        let decision = Box::new(FailWorkflowDecisionStateMachine::new(attrs));
        self.add_decision(decision);
    }

    /// Emit a `CancelWorkflowExecution` close decision. Selected when the
    /// workflow's terminal error `is_cancelled()` (Go's close-decision
    /// selection), carrying the cancellation details.
    pub fn cancel_workflow_execution(&mut self, details: Option<Vec<u8>>) {
        let attrs = CancelWorkflowExecutionDecisionAttributes { details };
        let decision = Box::new(CancelWorkflowDecisionStateMachine::new(attrs));
        self.add_decision(decision);
    }

    pub fn continue_as_new_workflow_execution(
        &mut self,
        attributes: ContinueAsNewWorkflowExecutionDecisionAttributes,
    ) {
        let decision = Box::new(ContinueAsNewWorkflowDecisionStateMachine::new(attributes));
        self.add_decision(decision);
    }

    pub fn signal_external_workflow_execution(
        &mut self,
        id: String,
        attributes: SignalExternalWorkflowExecutionDecisionAttributes,
    ) {
        let decision = Box::new(SignalExternalWorkflowDecisionStateMachine::new(
            id, attributes,
        ));
        self.add_decision(decision);
    }

    pub fn request_cancel_external_workflow_execution(
        &mut self,
        id: String,
        attributes: RequestCancelExternalWorkflowExecutionDecisionAttributes,
    ) {
        let decision = Box::new(RequestCancelExternalWorkflowDecisionStateMachine::new(
            id, attributes,
        ));
        self.add_decision(decision);
    }

    pub fn handle_signal_external_workflow_initiated(&mut self, signal_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowSignal,
            signal_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiated_event();
        }
    }

    pub fn handle_signal_external_workflow_completed(&mut self, signal_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowSignal,
            signal_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_completion_event();
        }
    }

    pub fn handle_signal_external_workflow_failed(&mut self, signal_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowSignal,
            signal_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiation_failed_event();
        }
    }

    pub fn handle_request_cancel_external_workflow_initiated(&mut self, cancel_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            cancel_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiated_event();
        }
    }

    pub fn handle_request_cancel_external_workflow_completed(&mut self, cancel_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            cancel_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_completion_event();
        }
    }

    pub fn handle_request_cancel_external_workflow_failed(&mut self, cancel_id: &str) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            cancel_id.to_string(),
        );
        if let Some(decision) = self.decisions.get_mut(&id) {
            decision.handle_initiation_failed_event();
        }
    }

    /// Add a decision from history replay (already initiated).
    /// Used during replay to pre-populate state machines before workflow code runs.
    /// This prevents duplicate schedule decisions during replay.
    pub fn add_initiated_activity(&mut self, activity_id: String) {
        let id = DecisionId::new(StateMachineDecisionType::Activity, activity_id.clone());
        if self.decisions.contains_key(&id) {
            return; // Already exists
        }

        // Create with minimal attributes (not needed for replay)
        let attrs = ScheduleActivityTaskDecisionAttributes {
            activity_id: activity_id.clone(),
            activity_type: None,
            task_list: None,
            input: None,
            schedule_to_close_timeout_seconds: None,
            schedule_to_start_timeout_seconds: None,
            start_to_close_timeout_seconds: None,
            heartbeat_timeout_seconds: None,
            retry_policy: None,
            header: None,
        };
        let mut sm = ActivityDecisionStateMachine::new(activity_id, attrs);

        // Transition to Initiated state (matching history)
        sm.base.transition_to(DecisionState::DecisionSent);
        sm.base.transition_to(DecisionState::Initiated);

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, Box::new(sm));
    }

    /// Add a timer from history replay (already started).
    pub fn add_initiated_timer(&mut self, timer_id: String) {
        let id = DecisionId::new(StateMachineDecisionType::Timer, timer_id.clone());
        if self.decisions.contains_key(&id) {
            return; // Already exists
        }

        // Create with default attributes (not needed for replay)
        let attrs = StartTimerDecisionAttributes {
            timer_id: timer_id.clone(),
            start_to_fire_timeout_seconds: 0,
        };
        let mut sm = TimerDecisionStateMachine::new(timer_id, attrs);

        // Transition to Initiated state (matching history)
        sm.base.transition_to(DecisionState::DecisionSent);
        sm.base.transition_to(DecisionState::Initiated);

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, Box::new(sm));
    }

    /// Add a child workflow from history replay (already initiated).
    pub fn add_initiated_child_workflow(&mut self, workflow_id: String) {
        let id = DecisionId::new(StateMachineDecisionType::ChildWorkflow, workflow_id.clone());
        if self.decisions.contains_key(&id) {
            return; // Already exists
        }

        // Create with minimal attributes (not needed for replay)
        let attrs = StartChildWorkflowExecutionDecisionAttributes {
            domain: String::new(),
            workflow_id: workflow_id.clone(),
            workflow_type: None,
            task_list: None,
            input: None,
            execution_start_to_close_timeout_seconds: None,
            task_start_to_close_timeout_seconds: None,
            retry_policy: None,
            cron_schedule: None,
            header: None,
            memo: None,
            search_attributes: None,
            workflow_id_reuse_policy: None,
            parent_close_policy: None,
            control: None,
            decision_task_completed_event_id: 0,
        };
        let mut sm = ChildWorkflowDecisionStateMachine::new(workflow_id, attrs);

        // Transition to Initiated state (matching history)
        sm.base.transition_to(DecisionState::DecisionSent);
        sm.base.transition_to(DecisionState::Initiated);

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, Box::new(sm));
    }

    /// Add a signal-external-workflow decision from history replay (already initiated).
    ///
    /// Keyed by `control` (the deterministic signal id), so an in-flight signal
    /// recorded in history is absorbed by this pre-created machine when the
    /// workflow re-emits it, instead of being re-sent to the server.
    pub fn add_initiated_signal_external_workflow(&mut self, signal_id: String) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowSignal,
            signal_id.clone(),
        );
        if self.decisions.contains_key(&id) {
            return; // Already exists
        }

        // Create with minimal attributes (not needed for replay)
        let attrs = SignalExternalWorkflowExecutionDecisionAttributes {
            domain: String::new(),
            workflow_execution: None,
            signal_name: String::new(),
            input: None,
            control: Some(signal_id.clone()),
            child_workflow_only: false,
        };
        let mut sm = SignalExternalWorkflowDecisionStateMachine::new(signal_id, attrs);

        // Transition to Initiated state (matching history)
        sm.base.transition_to(DecisionState::DecisionSent);
        sm.base.transition_to(DecisionState::Initiated);

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, Box::new(sm));
    }

    /// Add a request-cancel-external-workflow decision from history replay
    /// (already initiated). Keyed by `control` (the deterministic cancellation
    /// id), mirroring `add_initiated_signal_external_workflow`.
    pub fn add_initiated_request_cancel_external_workflow(&mut self, cancel_id: String) {
        let id = DecisionId::new(
            StateMachineDecisionType::ExternalWorkflowCancellation,
            cancel_id.clone(),
        );
        if self.decisions.contains_key(&id) {
            return; // Already exists
        }

        // Create with minimal attributes (not needed for replay)
        let attrs = RequestCancelExternalWorkflowExecutionDecisionAttributes {
            domain: String::new(),
            workflow_execution: None,
            control: Some(cancel_id.clone()),
            child_workflow_only: false,
        };
        let mut sm = RequestCancelExternalWorkflowDecisionStateMachine::new(cancel_id, attrs);

        // Transition to Initiated state (matching history)
        sm.base.transition_to(DecisionState::DecisionSent);
        sm.base.transition_to(DecisionState::Initiated);

        self.ordered_decisions.push(id.clone());
        self.decisions.insert(id, Box::new(sm));
    }

    /// Record a side effect marker in workflow history
    pub fn record_side_effect_marker(&mut self, side_effect_id: u64, result: Vec<u8>) {
        let marker_id = format!(
            "{}_{}",
            crate::context::SIDE_EFFECT_MARKER_NAME,
            side_effect_id
        );
        let attrs = RecordMarkerDecisionAttributes {
            marker_name: crate::context::SIDE_EFFECT_MARKER_NAME.to_string(),
            details: Some(result),
            header: None,
        };
        let decision = Box::new(MarkerDecisionStateMachine::new(marker_id, attrs));
        self.add_decision(decision);
    }

    /// Record a mutable side effect marker in workflow history
    pub fn record_mutable_side_effect_marker(&mut self, id: &str, result: Vec<u8>) {
        let marker_id = format!("{}_{}", crate::context::MUTABLE_SIDE_EFFECT_MARKER_NAME, id);
        let attrs = RecordMarkerDecisionAttributes {
            marker_name: crate::context::MUTABLE_SIDE_EFFECT_MARKER_NAME.to_string(),
            details: Some(result),
            header: None,
        };
        let decision = Box::new(MarkerDecisionStateMachine::new(marker_id, attrs));
        self.add_decision(decision);
    }
}

impl Default for DecisionsHelper {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod timer_state_machine_tests {
    use super::*;

    fn new_timer() -> TimerDecisionStateMachine {
        TimerDecisionStateMachine::new(
            "timer-1".to_string(),
            StartTimerDecisionAttributes {
                timer_id: "timer-1".to_string(),
                start_to_fire_timeout_seconds: 10,
            },
        )
    }

    fn decision_type(sm: &TimerDecisionStateMachine) -> Option<ProtoDecisionType> {
        sm.get_decision().map(|d| d.decision_type)
    }

    /// A freshly created timer offers the `StartTimer` decision.
    #[test]
    fn test_created_offers_start_timer() {
        let sm = new_timer();
        assert_eq!(sm.state(), DecisionState::Created);
        assert_eq!(decision_type(&sm), Some(ProtoDecisionType::StartTimer));
        assert!(!sm.is_done());
    }

    /// AC #1: cancelling before the `StartTimer` decision is sent (`Created`)
    /// moves straight to `Completed` and emits *no* decision — no net timer
    /// decisions. Mirrors Go's `Created --cancel--> Completed`.
    #[test]
    fn test_cancel_in_created_yields_no_decision() {
        let mut sm = new_timer();
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert_eq!(decision_type(&sm), None);
        assert!(sm.is_done());
    }

    /// AC #2/#4: a started (Initiated) timer that is cancelled reaches
    /// `CanceledAfterInitiated` and emits a `CancelTimer` decision; once that
    /// decision is sent it moves to `CancellationDecisionSent`, and the
    /// `TimerCanceled` history event completes it.
    #[test]
    fn test_cancel_after_initiated_emits_cancel_timer() {
        let mut sm = new_timer();
        sm.handle_decision_sent(); // Created -> DecisionSent
        assert_eq!(sm.state(), DecisionState::DecisionSent);
        sm.handle_initiated_event(); // DecisionSent -> Initiated (TimerStarted)
        assert_eq!(sm.state(), DecisionState::Initiated);
        assert_eq!(decision_type(&sm), None); // a started timer emits nothing on its own

        sm.cancel(); // Initiated -> CanceledAfterInitiated
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(decision_type(&sm), Some(ProtoDecisionType::CancelTimer));
        assert!(sm.is_done()); // canceled flag set

        sm.handle_decision_sent(); // CanceledAfterInitiated -> CancellationDecisionSent
        assert_eq!(sm.state(), DecisionState::CancellationDecisionSent);
        assert_eq!(decision_type(&sm), None);

        sm.handle_canceled_event(); // TimerCanceled -> Completed
        assert_eq!(sm.state(), DecisionState::Completed);
    }

    /// Cancelling after the `StartTimer` is sent but before `TimerStarted`
    /// (`DecisionSent`) parks in `CanceledBeforeInitiated`; when `TimerStarted`
    /// later arrives it advances to `CanceledAfterInitiated` and only then emits
    /// the `CancelTimer` decision. Mirrors Go's base transitions.
    #[test]
    fn test_cancel_before_initiated_defers_cancel_timer() {
        let mut sm = new_timer();
        sm.handle_decision_sent(); // Created -> DecisionSent
        sm.cancel(); // DecisionSent -> CanceledBeforeInitiated
        assert_eq!(sm.state(), DecisionState::CanceledBeforeInitiated);
        assert_eq!(decision_type(&sm), None);

        sm.handle_initiated_event(); // CanceledBeforeInitiated -> CanceledAfterInitiated
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(decision_type(&sm), Some(ProtoDecisionType::CancelTimer));
    }

    /// A timer that fires normally: Created -> DecisionSent -> Initiated ->
    /// Completed via the `TimerFired` (completion) event.
    #[test]
    fn test_timer_fires_to_completion() {
        let mut sm = new_timer();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.handle_completion_event(); // TimerFired
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
        assert_eq!(decision_type(&sm), None);
    }

    /// Mirrors Go's `handleCancelFailedEvent`: a failed cancel from
    /// `CancellationDecisionSent` reverts the timer to `Initiated` (it lives on).
    #[test]
    fn test_cancel_failed_reverts_to_initiated() {
        let mut sm = new_timer();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.cancel(); // -> CanceledAfterInitiated
        sm.handle_decision_sent(); // -> CancellationDecisionSent
        sm.handle_cancel_failed_event(); // -> Initiated
        assert_eq!(sm.state(), DecisionState::Initiated);
    }

    /// A timer that fires after its cancel decision was sent completes through the
    /// `CompletedAfterCancellationDecisionSent` state (Go's completion transition).
    #[test]
    fn test_completion_after_cancellation_decision_sent() {
        let mut sm = new_timer();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.cancel();
        sm.handle_decision_sent(); // -> CancellationDecisionSent
        sm.handle_completion_event(); // TimerFired race -> CompletedAfterCancellationDecisionSent
        assert_eq!(
            sm.state(),
            DecisionState::CompletedAfterCancellationDecisionSent
        );
    }

    /// Full-replay seeding: `add_initiated_timer` reconstructs the machine to
    /// `Initiated`, and a recorded `TimerCanceled` (`handle_timer_canceled`) drives
    /// it to a terminal, no-decision state so a re-executing `cancel()` cannot
    /// re-emit a `CancelTimer` decision already in history.
    #[test]
    fn test_replay_seeded_timer_canceled_is_terminal() {
        let mut helper = DecisionsHelper::new();
        helper.add_initiated_timer("timer-1".to_string());
        let id = DecisionId::new(StateMachineDecisionType::Timer, "timer-1");
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::Initiated
        );

        helper.handle_timer_canceled("timer-1");
        let sm = helper.get_decision(&id).unwrap();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
        assert!(sm.get_decision().is_none());

        // A re-executing workflow's cancel() on the seeded machine is a no-op:
        // it must not resurrect a CancelTimer decision.
        sm.cancel();
        assert!(sm.get_decision().is_none());
        assert!(helper.get_pending_decisions().is_empty());
    }

    /// Cancelling a fired (Completed) timer is a legal no-op, not a re-cancel.
    #[test]
    fn test_cancel_after_completed_is_noop() {
        let mut sm = new_timer();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.handle_completion_event();
        assert_eq!(sm.state(), DecisionState::Completed);
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert_eq!(decision_type(&sm), None);
    }
}

#[cfg(test)]
mod activity_state_machine_tests {
    //! Mirrors Go's `activityDecisionStateMachine` cancel transition table
    //! (`internal_decision_state_machine.go`), the activity analogue of the timer
    //! tests above.
    use super::*;

    fn new_activity() -> ActivityDecisionStateMachine {
        ActivityDecisionStateMachine::new(
            "activity-1".to_string(),
            ScheduleActivityTaskDecisionAttributes {
                activity_id: "activity-1".to_string(),
                ..Default::default()
            },
        )
    }

    fn decision_type(sm: &ActivityDecisionStateMachine) -> Option<ProtoDecisionType> {
        sm.get_decision().map(|d| d.decision_type)
    }

    /// A freshly created activity offers the `ScheduleActivityTask` decision.
    #[test]
    fn test_created_offers_schedule_activity() {
        let sm = new_activity();
        assert_eq!(sm.state(), DecisionState::Created);
        assert_eq!(
            decision_type(&sm),
            Some(ProtoDecisionType::ScheduleActivityTask)
        );
        assert!(!sm.is_done());
    }

    /// AC #2: cancelling before the `ScheduleActivityTask` decision is sent (`Created`)
    /// moves straight to `Completed` and emits *no* decision — no net activity
    /// decisions. Mirrors Go's `Created --cancel--> Completed`.
    #[test]
    fn test_cancel_in_created_yields_no_decision() {
        let mut sm = new_activity();
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert_eq!(decision_type(&sm), None);
        assert!(sm.is_done());
    }

    /// AC #1: a started (Initiated) activity that is cancelled reaches
    /// `CanceledAfterInitiated` and emits a `RequestCancelActivityTask` decision; once
    /// that decision is sent it moves to `CancellationDecisionSent`, and the
    /// `ActivityTaskCanceled` history event completes it. An `ActivityTaskStarted`
    /// event (via `handle_started_event`) does not change the decision state.
    #[test]
    fn test_cancel_after_initiated_emits_request_cancel() {
        let mut sm = new_activity();
        sm.handle_decision_sent(); // Created -> DecisionSent
        assert_eq!(sm.state(), DecisionState::DecisionSent);
        sm.handle_initiated_event(); // DecisionSent -> Initiated (ActivityTaskScheduled)
        assert_eq!(sm.state(), DecisionState::Initiated);
        sm.handle_started_event(); // ActivityTaskStarted: no decision-state change
        assert_eq!(sm.state(), DecisionState::Initiated);
        assert_eq!(decision_type(&sm), None); // a running activity emits nothing on its own

        sm.cancel(); // Initiated -> CanceledAfterInitiated
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(
            decision_type(&sm),
            Some(ProtoDecisionType::RequestCancelActivityTask)
        );

        sm.handle_decision_sent(); // CanceledAfterInitiated -> CancellationDecisionSent
        assert_eq!(sm.state(), DecisionState::CancellationDecisionSent);
        assert_eq!(decision_type(&sm), None);

        sm.handle_canceled_event(); // ActivityTaskCanceled -> Completed
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
    }

    /// Cancelling after the `ScheduleActivityTask` is sent but before
    /// `ActivityTaskScheduled` (`DecisionSent`) parks in `CanceledBeforeInitiated`; when
    /// the initiated event later arrives it advances to `CanceledAfterInitiated` and only
    /// then emits the `RequestCancelActivityTask` decision. Mirrors Go's base transitions.
    #[test]
    fn test_cancel_before_initiated_defers_request_cancel() {
        let mut sm = new_activity();
        sm.handle_decision_sent(); // Created -> DecisionSent
        sm.cancel(); // DecisionSent -> CanceledBeforeInitiated
        assert_eq!(sm.state(), DecisionState::CanceledBeforeInitiated);
        assert_eq!(decision_type(&sm), None);

        sm.handle_initiated_event(); // CanceledBeforeInitiated -> CanceledAfterInitiated
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(
            decision_type(&sm),
            Some(ProtoDecisionType::RequestCancelActivityTask)
        );
    }

    /// An activity that completes normally: Created -> DecisionSent -> Initiated ->
    /// Completed via the `ActivityTaskCompleted` (completion) event.
    #[test]
    fn test_activity_completes_normally() {
        let mut sm = new_activity();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.handle_completion_event(); // ActivityTaskCompleted
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
        assert_eq!(decision_type(&sm), None);
    }

    /// Mirrors Go's `activityDecisionStateMachine.handleCancelFailedEvent`: a failed
    /// cancel from `CancellationDecisionSent` reverts the activity to `Initiated`.
    #[test]
    fn test_cancel_failed_reverts_to_initiated() {
        let mut sm = new_activity();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.cancel(); // -> CanceledAfterInitiated
        sm.handle_decision_sent(); // -> CancellationDecisionSent
        sm.handle_cancel_failed_event(); // -> Initiated
        assert_eq!(sm.state(), DecisionState::Initiated);
    }

    /// An activity that completes after its cancel decision was sent moves through the
    /// `CompletedAfterCancellationDecisionSent` state (Go's completion transition).
    #[test]
    fn test_completion_after_cancellation_decision_sent() {
        let mut sm = new_activity();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.cancel();
        sm.handle_decision_sent(); // -> CancellationDecisionSent
        sm.handle_completion_event(); // completion race -> CompletedAfterCancellationDecisionSent
        assert_eq!(
            sm.state(),
            DecisionState::CompletedAfterCancellationDecisionSent
        );
        assert!(sm.is_done());
    }

    /// AC #4: full-replay seeding. `add_initiated_activity` reconstructs the machine to
    /// `Initiated`, and a recorded `ActivityTaskCanceled` (`handle_activity_canceled`)
    /// drives it to a terminal, no-decision state so a re-executing `cancel()` cannot
    /// re-emit a `RequestCancelActivityTask` decision already in history.
    #[test]
    fn test_replay_seeded_activity_canceled_is_terminal() {
        let mut helper = DecisionsHelper::new();
        helper.add_initiated_activity("activity-1".to_string());
        let id = DecisionId::new(StateMachineDecisionType::Activity, "activity-1");
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::Initiated
        );

        helper.handle_activity_canceled("activity-1");
        let sm = helper.get_decision(&id).unwrap();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
        assert!(sm.get_decision().is_none());

        // A re-executing workflow's cancel() on the seeded machine is a no-op:
        // it must not resurrect a RequestCancelActivityTask decision.
        sm.cancel();
        assert!(sm.get_decision().is_none());
        assert!(helper.get_pending_decisions().is_empty());
    }

    /// Cancelling a completed activity is a legal no-op, not a re-cancel.
    #[test]
    fn test_cancel_after_completed_is_noop() {
        let mut sm = new_activity();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.handle_completion_event();
        assert_eq!(sm.state(), DecisionState::Completed);
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert_eq!(decision_type(&sm), None);
    }

    /// Regression test for #80. Sticky-replay advance: when the activity machine
    /// already exists in `DecisionSent` (a sticky worker replaying the task that
    /// emitted `ScheduleActivityTask`), the `add_initiated_activity` pre-seed is a
    /// no-op, so replay must also call `handle_activity_scheduled` to advance
    /// `DecisionSent -> Initiated`. Only then does a subsequent `cancel()` take the
    /// `Initiated -> CanceledAfterInitiated` transition and emit a
    /// `RequestCancelActivityTask`, rather than the wrong `DecisionSent ->
    /// CanceledBeforeInitiated` path.
    #[test]
    fn test_sticky_replay_advances_activity_to_initiated() {
        let mut helper = DecisionsHelper::new();

        // A sticky worker already holds the machine in DecisionSent from the
        // decision task that emitted ScheduleActivityTask.
        let mut sm = new_activity();
        sm.handle_decision_sent(); // Created -> DecisionSent
        assert_eq!(sm.state(), DecisionState::DecisionSent);
        assert!(helper.add_decision(Box::new(sm)));

        let id = DecisionId::new(StateMachineDecisionType::Activity, "activity-1");

        // The pre-seed is a no-op on an existing machine: it stays DecisionSent.
        helper.add_initiated_activity("activity-1".to_string());
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::DecisionSent
        );

        // Replaying ActivityTaskScheduled advances DecisionSent -> Initiated.
        helper.handle_activity_scheduled(10, "activity-1");
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::Initiated
        );

        // A cancel now reaches CanceledAfterInitiated and emits the cancel decision.
        let sm = helper.get_decision(&id).unwrap();
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(
            sm.get_decision().map(|d| d.decision_type),
            Some(ProtoDecisionType::RequestCancelActivityTask)
        );
    }

    /// Regression test for #80, child-workflow variant. A sticky-replay machine
    /// stuck in `DecisionSent` must be advanced to `Initiated` on
    /// `StartChildWorkflowExecutionInitiated` (via `handle_child_workflow_initiated`),
    /// since the `add_initiated_child_workflow` pre-seed no-ops for an existing
    /// machine. Only then does `cancel()` reach `CanceledAfterInitiated`.
    #[test]
    fn test_sticky_replay_advances_child_workflow_to_initiated() {
        let mut helper = DecisionsHelper::new();

        // A sticky worker already holds the machine in DecisionSent from the
        // decision task that emitted StartChildWorkflowExecution.
        let attrs = StartChildWorkflowExecutionDecisionAttributes {
            workflow_id: "child-1".to_string(),
            ..Default::default()
        };
        let mut sm = ChildWorkflowDecisionStateMachine::new("child-1".to_string(), attrs);
        sm.handle_decision_sent(); // Created -> DecisionSent
        assert_eq!(sm.state(), DecisionState::DecisionSent);
        assert!(helper.add_decision(Box::new(sm)));

        let id = DecisionId::new(StateMachineDecisionType::ChildWorkflow, "child-1");

        // The pre-seed is a no-op on an existing machine: it stays DecisionSent.
        helper.add_initiated_child_workflow("child-1".to_string());
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::DecisionSent
        );

        // Replaying StartChildWorkflowExecutionInitiated advances it to Initiated.
        helper.handle_child_workflow_initiated("child-1");
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::Initiated
        );

        // A cancel now reaches CanceledAfterInitiated instead of the wrong
        // CanceledBeforeInitiated path.
        let sm = helper.get_decision(&id).unwrap();
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
    }
}

#[cfg(test)]
mod child_workflow_state_machine_tests {
    //! Mirrors Go's `childWorkflowDecisionStateMachine` cancel transition table
    //! (`internal_decision_state_machine.go`), including the v0.18.4 pre-start
    //! race fix (no start decision if cancelled in `Created`; hold-and-forward if
    //! cancelled between the start decision and the started event).
    use super::*;

    fn new_child() -> ChildWorkflowDecisionStateMachine {
        ChildWorkflowDecisionStateMachine::new(
            "child-1".to_string(),
            StartChildWorkflowExecutionDecisionAttributes {
                domain: "test-domain".to_string(),
                workflow_id: "child-1".to_string(),
                ..Default::default()
            },
        )
    }

    fn decision_type(sm: &ChildWorkflowDecisionStateMachine) -> Option<ProtoDecisionType> {
        sm.get_decision().map(|d| d.decision_type)
    }

    /// A freshly created child offers the `StartChildWorkflowExecution` decision.
    #[test]
    fn test_created_offers_start_child() {
        let sm = new_child();
        assert_eq!(sm.state(), DecisionState::Created);
        assert_eq!(
            decision_type(&sm),
            Some(ProtoDecisionType::StartChildWorkflowExecution)
        );
        assert!(!sm.is_done());
    }

    /// Cancelling in `Created` (start decision never emitted) drops the machine
    /// straight to `Completed` and emits *no* decisions at all — Go's base
    /// `Created -> Completed`, net zero, matching the workflow side's fail-fast.
    #[test]
    fn test_cancel_in_created_yields_no_decisions() {
        let mut sm = new_child();
        sm.cancel();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert_eq!(decision_type(&sm), None);
        assert!(sm.is_done());
    }

    /// Pre-start race (hold-and-forward): a cancel in `DecisionSent` (the
    /// StartChildWorkflowExecution was sent but the child is not yet initiated)
    /// emits no decision; it advances to `CanceledAfterInitiated` on the
    /// initiated event, still emits nothing, then to `CanceledAfterStarted` on
    /// the started event, and only *then* emits the child-only
    /// `RequestCancelExternalWorkflowExecution`.
    #[test]
    fn test_cancel_in_decision_sent_holds_then_forwards_on_started() {
        let mut sm = new_child();
        sm.handle_decision_sent(); // Created -> DecisionSent
        sm.cancel(); // DecisionSent -> CanceledBeforeInitiated
        assert_eq!(sm.state(), DecisionState::CanceledBeforeInitiated);
        assert_eq!(decision_type(&sm), None);

        sm.handle_initiated_event(); // -> CanceledAfterInitiated (still no decision)
        assert_eq!(sm.state(), DecisionState::CanceledAfterInitiated);
        assert_eq!(decision_type(&sm), None);

        sm.handle_started_event(); // -> CanceledAfterStarted (now forwards the cancel)
        assert_eq!(sm.state(), DecisionState::CanceledAfterStarted);
        match sm.get_decision() {
            Some(d) => {
                assert_eq!(
                    d.decision_type,
                    ProtoDecisionType::RequestCancelExternalWorkflowExecution
                );
                match d.attributes {
                    Some(
                        DecisionAttributes::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                            a,
                        ),
                    ) => {
                        assert_eq!(a.domain, "test-domain");
                        assert!(a.child_workflow_only);
                        assert_eq!(
                            a.workflow_execution.map(|we| we.workflow_id),
                            Some("child-1".to_string())
                        );
                    }
                    other => panic!("unexpected attributes: {other:?}"),
                }
            }
            None => panic!("expected a request-cancel decision from CanceledAfterStarted"),
        }
    }

    /// Cancelling a running (Started) child emits the child-only request-cancel
    /// immediately; once that decision is sent it moves to
    /// `CancellationDecisionSent`, and the `ChildWorkflowExecutionCanceled`
    /// history event completes it.
    #[test]
    fn test_cancel_after_started_emits_request_cancel() {
        let mut sm = new_child();
        sm.handle_decision_sent(); // Created -> DecisionSent
        sm.handle_initiated_event(); // -> Initiated
        sm.handle_started_event(); // -> Started
        assert_eq!(sm.state(), DecisionState::Started);
        assert_eq!(decision_type(&sm), None);

        sm.cancel(); // Started -> CanceledAfterStarted
        assert_eq!(sm.state(), DecisionState::CanceledAfterStarted);
        assert_eq!(
            decision_type(&sm),
            Some(ProtoDecisionType::RequestCancelExternalWorkflowExecution)
        );

        sm.handle_decision_sent(); // -> CancellationDecisionSent
        assert_eq!(sm.state(), DecisionState::CancellationDecisionSent);
        assert_eq!(decision_type(&sm), None);

        sm.handle_canceled_event(); // ChildWorkflowExecutionCanceled -> Completed
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
    }

    /// Mirrors Go's `handleCancelFailedEvent`: a failed cancel from
    /// `CancellationDecisionSent` reverts the child to `Started` (it lives on).
    #[test]
    fn test_cancel_failed_reverts_to_started() {
        let mut sm = new_child();
        sm.handle_decision_sent();
        sm.handle_initiated_event();
        sm.handle_started_event();
        sm.cancel(); // -> CanceledAfterStarted
        sm.handle_decision_sent(); // -> CancellationDecisionSent
        sm.handle_cancel_failed_event(); // -> Started
        assert_eq!(sm.state(), DecisionState::Started);
    }

    /// Full-replay seeding: `add_initiated_child_workflow` reconstructs the
    /// machine to `Initiated`; a recorded `ChildWorkflowExecutionCanceled`
    /// (`handle_child_workflow_closed` -> completion, terminal) drives it done so
    /// a re-executing `cancel()` cannot re-emit a request-cancel already in
    /// history.
    #[test]
    fn test_replay_seeded_child_canceled_is_terminal() {
        let mut helper = DecisionsHelper::new();
        helper.add_initiated_child_workflow("child-1".to_string());
        let id = DecisionId::new(StateMachineDecisionType::ChildWorkflow, "child-1");
        assert_eq!(
            helper.get_decision(&id).unwrap().state(),
            DecisionState::Initiated
        );

        // Drive Initiated -> Started, then the canceled event to terminal.
        helper.handle_child_workflow_started("child-1");
        helper.handle_child_workflow_closed("child-1");
        let sm = helper.get_decision(&id).unwrap();
        assert_eq!(sm.state(), DecisionState::Completed);
        assert!(sm.is_done());
        assert!(sm.get_decision().is_none());

        // A re-executing workflow's cancel() on the seeded machine is a no-op.
        sm.cancel();
        assert!(sm.get_decision().is_none());
        assert!(helper.get_pending_decisions().is_empty());
    }
}
