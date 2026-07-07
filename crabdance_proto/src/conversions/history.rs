//! Conversions for workflow history and events.
//!
//! # One-way by design: pb -> api only
//!
//! This module intentionally implements only the pb -> api direction for
//! `HistoryEvent` and its attribute types (issue #92). Workflow history is
//! produced solely by the Cadence server: the worker *consumes* histories
//! (from `PollForDecisionTask` / `GetWorkflowExecutionHistory` responses or
//! from CLI JSON dumps via the replayer's loaders) and never serializes
//! api-model history back to proto — even the JSON replay loaders (#66)
//! build api-model events directly, without round-tripping through proto.
//!
//! Do not add an api -> pb direction speculatively; add it only when a
//! concrete consumer appears (e.g. a history-writing test server or a
//! history re-encoding tool), and then only for the attribute types that
//! consumer actually needs.

use crate::generated as pb;
use crate::shared as api_types;
use std::convert::TryFrom;

use super::helpers::*;

// ============================================================================
// History Conversions
// ============================================================================

/// Convert protobuf History to API History
pub(super) fn pb_history_to_api(h: pb::History) -> api_types::History {
    api_types::History {
        events: h.events.into_iter().map(pb_history_event_to_api).collect(),
    }
}

/// Convert protobuf HistoryEvent to API HistoryEvent
fn pb_history_event_to_api(e: pb::HistoryEvent) -> api_types::HistoryEvent {
    api_types::HistoryEvent {
        event_id: e.event_id,
        timestamp: e.event_time.map(|t| t.seconds).unwrap_or(0),
        event_type: pb_attributes_to_event_type(&e.attributes),
        version: e.version,
        task_id: e.task_id,
        attributes: e.attributes.and_then(pb_attributes_to_api_attributes),
    }
}

/// Convert protobuf Attributes to API EventAttributes
fn pb_attributes_to_api_attributes(
    attr: pb::history_event::Attributes,
) -> Option<api_types::EventAttributes> {
    use api_types::EventAttributes as ApiAttr;
    use pb::history_event::Attributes;

    match attr {
        Attributes::WorkflowExecutionStartedEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionStartedEventAttributes(Box::new(a.into())),
        ),
        Attributes::DecisionTaskScheduledEventAttributes(a) => Some(
            ApiAttr::DecisionTaskScheduledEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskScheduledEventAttributes(a) => Some(
            ApiAttr::ActivityTaskScheduledEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskStartedEventAttributes(a) => Some(
            ApiAttr::ActivityTaskStartedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskCompletedEventAttributes(a) => Some(
            ApiAttr::ActivityTaskCompletedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskFailedEventAttributes(a) => Some(
            ApiAttr::ActivityTaskFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskTimedOutEventAttributes(a) => Some(
            ApiAttr::ActivityTaskTimedOutEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskCancelRequestedEventAttributes(a) => Some(
            ApiAttr::ActivityTaskCancelRequestedEventAttributes(Box::new(a.into())),
        ),
        Attributes::RequestCancelActivityTaskFailedEventAttributes(a) => Some(
            ApiAttr::RequestCancelActivityTaskFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ActivityTaskCanceledEventAttributes(a) => Some(
            ApiAttr::ActivityTaskCanceledEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionCompletedEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionCompletedEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionFailedEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionTimedOutEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionTimedOutEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionContinuedAsNewEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionContinuedAsNewEventAttributes(Box::new(a.into())),
        ),
        Attributes::DecisionTaskStartedEventAttributes(a) => Some(
            ApiAttr::DecisionTaskStartedEventAttributes(Box::new(a.into())),
        ),
        Attributes::DecisionTaskCompletedEventAttributes(a) => Some(
            ApiAttr::DecisionTaskCompletedEventAttributes(Box::new(a.into())),
        ),
        Attributes::DecisionTaskTimedOutEventAttributes(a) => Some(
            ApiAttr::DecisionTaskTimedOutEventAttributes(Box::new(a.into())),
        ),
        Attributes::DecisionTaskFailedEventAttributes(a) => Some(
            ApiAttr::DecisionTaskFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::TimerStartedEventAttributes(a) => {
            Some(ApiAttr::TimerStartedEventAttributes(Box::new(a.into())))
        }
        Attributes::TimerFiredEventAttributes(a) => {
            Some(ApiAttr::TimerFiredEventAttributes(Box::new(a.into())))
        }
        Attributes::TimerCanceledEventAttributes(a) => {
            Some(ApiAttr::TimerCanceledEventAttributes(Box::new(a.into())))
        }
        Attributes::CancelTimerFailedEventAttributes(a) => Some(
            ApiAttr::CancelTimerFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionCancelRequestedEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionCancelRequestedEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionCanceledEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionCanceledEventAttributes(Box::new(a.into())),
        ),
        Attributes::MarkerRecordedEventAttributes(a) => {
            Some(ApiAttr::MarkerRecordedEventAttributes(Box::new(a.into())))
        }
        Attributes::WorkflowExecutionSignaledEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionSignaledEventAttributes(Box::new(a.into())),
        ),
        Attributes::WorkflowExecutionTerminatedEventAttributes(a) => Some(
            ApiAttr::WorkflowExecutionTerminatedEventAttributes(Box::new(a.into())),
        ),
        Attributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(a) => Some(
            ApiAttr::SignalExternalWorkflowExecutionInitiatedEventAttributes(Box::new(a.into())),
        ),
        Attributes::SignalExternalWorkflowExecutionFailedEventAttributes(a) => {
            Some(ApiAttr::SignalExternalWorkflowExecutionFailedEventAttributes(Box::new(a.into())))
        }
        Attributes::ExternalWorkflowExecutionSignaledEventAttributes(a) => Some(
            ApiAttr::ExternalWorkflowExecutionSignaledEventAttributes(Box::new(a.into())),
        ),
        Attributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(a) => Some(
            ApiAttr::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(Box::new(
                a.into(),
            )),
        ),
        Attributes::RequestCancelExternalWorkflowExecutionFailedEventAttributes(a) => Some(
            ApiAttr::RequestCancelExternalWorkflowExecutionFailedEventAttributes(Box::new(
                a.into(),
            )),
        ),
        Attributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(a) => Some(
            ApiAttr::ExternalWorkflowExecutionCancelRequestedEventAttributes(Box::new(a.into())),
        ),
        Attributes::StartChildWorkflowExecutionInitiatedEventAttributes(a) => {
            Some(ApiAttr::StartChildWorkflowExecutionInitiatedEventAttributes(Box::new(a.into())))
        }
        Attributes::StartChildWorkflowExecutionFailedEventAttributes(a) => Some(
            ApiAttr::StartChildWorkflowExecutionFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionStartedEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionStartedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionCompletedEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionCompletedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionFailedEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionFailedEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionCanceledEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionCanceledEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionTimedOutEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionTimedOutEventAttributes(Box::new(a.into())),
        ),
        Attributes::ChildWorkflowExecutionTerminatedEventAttributes(a) => Some(
            ApiAttr::ChildWorkflowExecutionTerminatedEventAttributes(Box::new(a.into())),
        ),
        Attributes::UpsertWorkflowSearchAttributesEventAttributes(a) => Some(
            ApiAttr::UpsertWorkflowSearchAttributesEventAttributes(Box::new(a.into())),
        ),
    }
}

// ============================================================================
// Event Attribute Conversions
// ============================================================================

impl From<pb::WorkflowExecutionStartedEventAttributes>
    for api_types::WorkflowExecutionStartedEventAttributes
{
    fn from(pb: pb::WorkflowExecutionStartedEventAttributes) -> Self {
        let initiator = continue_as_new_initiator_from_pb(pb.initiator);

        let parent_execution_info = pb.parent_execution_info;
        let parent_workflow_domain = parent_execution_info
            .as_ref()
            .map(|info| info.domain_name.clone())
            .filter(|name| !name.is_empty());

        api_types::WorkflowExecutionStartedEventAttributes {
            workflow_type: pb.workflow_type.map(Into::into),
            parent_workflow_execution: parent_execution_info
                .and_then(|info| info.workflow_execution)
                .map(Into::into),
            parent_workflow_domain,
            task_list: pb.task_list.map(Into::into),
            input: payload_to_bytes(pb.input).unwrap_or_default(),
            execution_start_to_close_timeout_seconds: duration_to_seconds(
                pb.execution_start_to_close_timeout,
            )
            .unwrap_or(0),
            task_start_to_close_timeout_seconds: duration_to_seconds(
                pb.task_start_to_close_timeout,
            )
            .unwrap_or(0),
            identity: pb.identity,
            continued_execution_run_id: if pb.continued_execution_run_id.is_empty() {
                None
            } else {
                Some(pb.continued_execution_run_id)
            },
            initiator,
            continued_failure_details: failure_to_details(pb.continued_failure),
            last_completion_result: payload_to_bytes(pb.last_completion_result),
            original_execution_run_id: if pb.original_execution_run_id.is_empty() {
                None
            } else {
                Some(pb.original_execution_run_id)
            },
            first_execution_run_id: if pb.first_execution_run_id.is_empty() {
                None
            } else {
                Some(pb.first_execution_run_id)
            },
            retry_policy: pb.retry_policy.map(Into::into),
            attempt: pb.attempt,
            expiration_timestamp: pb.expiration_time.and_then(timestamp_to_nanos),
            cron_schedule: Some(pb.cron_schedule).filter(|s| !s.is_empty()),
            first_decision_task_backoff_seconds: duration_to_seconds(
                pb.first_decision_task_backoff,
            )
            .unwrap_or(0),
            memo: pb.memo.map(pb_memo_to_api),
            search_attributes: pb.search_attributes.map(pb_search_attributes_to_api),
            header: pb.header.map(pb_header_to_api),
        }
    }
}

impl From<pb::ActivityTaskScheduledEventAttributes>
    for api_types::ActivityTaskScheduledEventAttributes
{
    fn from(pb: pb::ActivityTaskScheduledEventAttributes) -> Self {
        api_types::ActivityTaskScheduledEventAttributes {
            activity_id: pb.activity_id,
            activity_type: pb.activity_type.map(Into::into),
            task_list: pb.task_list.map(Into::into),
            input: payload_to_bytes(pb.input),
            schedule_to_close_timeout_seconds: duration_to_seconds(pb.schedule_to_close_timeout),
            schedule_to_start_timeout_seconds: duration_to_seconds(pb.schedule_to_start_timeout),
            start_to_close_timeout_seconds: duration_to_seconds(pb.start_to_close_timeout),
            heartbeat_timeout_seconds: duration_to_seconds(pb.heartbeat_timeout),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            retry_policy: pb.retry_policy.map(Into::into),
            header: pb.header.map(pb_header_to_api),
        }
    }
}

impl From<pb::ActivityTaskStartedEventAttributes>
    for api_types::ActivityTaskStartedEventAttributes
{
    fn from(pb: pb::ActivityTaskStartedEventAttributes) -> Self {
        api_types::ActivityTaskStartedEventAttributes {
            scheduled_event_id: pb.scheduled_event_id,
            identity: pb.identity,
            request_id: pb.request_id,
            attempt: pb.attempt,
            last_failure_details: failure_to_details(pb.last_failure),
        }
    }
}

impl From<pb::ActivityTaskCompletedEventAttributes>
    for api_types::ActivityTaskCompletedEventAttributes
{
    fn from(pb: pb::ActivityTaskCompletedEventAttributes) -> Self {
        api_types::ActivityTaskCompletedEventAttributes {
            result: payload_to_bytes(pb.result),
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            identity: pb.identity,
        }
    }
}

impl From<pb::ActivityTaskFailedEventAttributes> for api_types::ActivityTaskFailedEventAttributes {
    fn from(pb: pb::ActivityTaskFailedEventAttributes) -> Self {
        api_types::ActivityTaskFailedEventAttributes {
            reason: pb.failure.as_ref().map(|f| f.reason.clone()),
            details: pb.failure.as_ref().map(|f| f.details.clone()),
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            identity: pb.identity,
        }
    }
}

impl From<pb::ActivityTaskTimedOutEventAttributes>
    for api_types::ActivityTaskTimedOutEventAttributes
{
    fn from(pb: pb::ActivityTaskTimedOutEventAttributes) -> Self {
        use api_types::TimeoutType;

        let timeout_type = match pb.timeout_type {
            1 => TimeoutType::StartToClose,
            2 => TimeoutType::ScheduleToStart,
            3 => TimeoutType::ScheduleToClose,
            4 => TimeoutType::Heartbeat,
            _ => TimeoutType::StartToClose, // Default fallback
        };

        api_types::ActivityTaskTimedOutEventAttributes {
            details: payload_to_bytes(pb.details),
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            timeout_type,
        }
    }
}

impl From<pb::ActivityTaskCancelRequestedEventAttributes>
    for api_types::ActivityTaskCancelRequestedEventAttributes
{
    fn from(pb: pb::ActivityTaskCancelRequestedEventAttributes) -> Self {
        api_types::ActivityTaskCancelRequestedEventAttributes {
            activity_id: pb.activity_id,
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

impl From<pb::ActivityTaskCanceledEventAttributes>
    for api_types::ActivityTaskCanceledEventAttributes
{
    fn from(pb: pb::ActivityTaskCanceledEventAttributes) -> Self {
        api_types::ActivityTaskCanceledEventAttributes {
            details: payload_to_bytes(pb.details),
            latest_cancel_requested_event_id: pb.latest_cancel_requested_event_id,
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            identity: pb.identity,
        }
    }
}

impl From<pb::DecisionTaskScheduledEventAttributes>
    for api_types::DecisionTaskScheduledEventAttributes
{
    fn from(pb: pb::DecisionTaskScheduledEventAttributes) -> Self {
        api_types::DecisionTaskScheduledEventAttributes {
            task_list: pb.task_list.map(Into::into),
            start_to_close_timeout_seconds: duration_to_seconds(pb.start_to_close_timeout)
                .unwrap_or(0),
            attempt: pb.attempt,
        }
    }
}

impl From<pb::WorkflowExecutionCompletedEventAttributes>
    for api_types::WorkflowExecutionCompletedEventAttributes
{
    fn from(pb: pb::WorkflowExecutionCompletedEventAttributes) -> Self {
        api_types::WorkflowExecutionCompletedEventAttributes {
            result: payload_to_bytes(pb.result),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

impl From<pb::WorkflowExecutionFailedEventAttributes>
    for api_types::WorkflowExecutionFailedEventAttributes
{
    fn from(pb: pb::WorkflowExecutionFailedEventAttributes) -> Self {
        api_types::WorkflowExecutionFailedEventAttributes {
            reason: pb.failure.as_ref().map(|f| f.reason.clone()),
            details: failure_to_details(pb.failure),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

impl From<pb::WorkflowExecutionTimedOutEventAttributes>
    for api_types::WorkflowExecutionTimedOutEventAttributes
{
    fn from(pb: pb::WorkflowExecutionTimedOutEventAttributes) -> Self {
        use api_types::TimeoutType;
        let timeout_type = match pb.timeout_type {
            1 => TimeoutType::StartToClose,
            _ => TimeoutType::StartToClose, // Default fallback
        };
        api_types::WorkflowExecutionTimedOutEventAttributes {
            timeout_type: Some(timeout_type),
        }
    }
}

/// Narrowing is intentional (issue #171). The wire
/// `WorkflowExecutionContinuedAsNewEventAttributes` carries ~15 fields
/// (workflow_type, task_list, input, the timeouts, failure,
/// last_completion_result, header, memo, search_attributes, ...), but the only
/// consumer of a ContinuedAsNew *close* event is the workflow-result resolver,
/// which reads `new_execution_run_id` to follow the continue-as-new / cron /
/// retry chain to its terminal run and fetch that run's result. This mirrors the
/// Go client, whose `GetWorkflowResult` path reads solely
/// `GetNewExecutionRunId()` for this event
/// (`internal/internal_workflow_client.go`); the other fields describe the *new*
/// run's configuration and are instead read off the new run's
/// `WorkflowExecutionStarted` event. Carrying them here would be dead weight, so
/// they are dropped. The `test_continued_as_new_drops_new_run_config_fields`
/// test pins exactly which field survives so the drop stays explicit.
impl From<pb::WorkflowExecutionContinuedAsNewEventAttributes>
    for api_types::WorkflowExecutionContinuedAsNewEventAttributes
{
    fn from(pb: pb::WorkflowExecutionContinuedAsNewEventAttributes) -> Self {
        api_types::WorkflowExecutionContinuedAsNewEventAttributes {
            new_execution_run_id: pb.new_execution_run_id,
        }
    }
}

impl From<pb::WorkflowExecutionCanceledEventAttributes>
    for api_types::WorkflowExecutionCanceledEventAttributes
{
    fn from(pb: pb::WorkflowExecutionCanceledEventAttributes) -> Self {
        api_types::WorkflowExecutionCanceledEventAttributes {
            details: payload_to_bytes(pb.details),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            identity: String::new(), // Not present in protobuf
        }
    }
}

impl From<pb::DecisionTaskStartedEventAttributes>
    for api_types::DecisionTaskStartedEventAttributes
{
    fn from(pb: pb::DecisionTaskStartedEventAttributes) -> Self {
        api_types::DecisionTaskStartedEventAttributes {
            scheduled_event_id: pb.scheduled_event_id,
            identity: pb.identity,
            request_id: pb.request_id,
        }
    }
}

impl From<pb::DecisionTaskCompletedEventAttributes>
    for api_types::DecisionTaskCompletedEventAttributes
{
    fn from(pb: pb::DecisionTaskCompletedEventAttributes) -> Self {
        api_types::DecisionTaskCompletedEventAttributes {
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            identity: pb.identity,
            binary_checksum: pb.binary_checksum,
        }
    }
}

impl From<pb::TimerStartedEventAttributes> for api_types::TimerStartedEventAttributes {
    fn from(pb: pb::TimerStartedEventAttributes) -> Self {
        api_types::TimerStartedEventAttributes {
            timer_id: pb.timer_id,
            start_to_fire_timeout_seconds: duration_to_seconds(pb.start_to_fire_timeout)
                .unwrap_or(0) as i64,
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

impl From<pb::TimerFiredEventAttributes> for api_types::TimerFiredEventAttributes {
    fn from(pb: pb::TimerFiredEventAttributes) -> Self {
        api_types::TimerFiredEventAttributes {
            timer_id: pb.timer_id,
            started_event_id: pb.started_event_id,
        }
    }
}

impl From<pb::MarkerRecordedEventAttributes> for api_types::MarkerRecordedEventAttributes {
    fn from(pb: pb::MarkerRecordedEventAttributes) -> Self {
        api_types::MarkerRecordedEventAttributes {
            marker_name: pb.marker_name,
            details: payload_to_bytes(pb.details),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            header: pb.header.map(pb_header_to_api),
        }
    }
}

impl From<pb::SignalExternalWorkflowExecutionInitiatedEventAttributes>
    for api_types::SignalExternalWorkflowExecutionInitiatedEventAttributes
{
    fn from(pb: pb::SignalExternalWorkflowExecutionInitiatedEventAttributes) -> Self {
        api_types::SignalExternalWorkflowExecutionInitiatedEventAttributes {
            workflow_id: pb
                .workflow_execution
                .as_ref()
                .map(|we| we.workflow_id.clone())
                .unwrap_or_default(),
            run_id: pb
                .workflow_execution
                .as_ref()
                .map(|we| we.run_id.clone())
                .filter(|s| !s.is_empty()),
            signal_name: pb.signal_name,
            input: payload_to_bytes(pb.input),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
            child_workflow_only: pb.child_workflow_only,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
        }
    }
}

impl From<pb::SignalExternalWorkflowExecutionFailedEventAttributes>
    for api_types::SignalExternalWorkflowExecutionFailedEventAttributes
{
    fn from(pb: pb::SignalExternalWorkflowExecutionFailedEventAttributes) -> Self {
        let cause_enum = pb::SignalExternalWorkflowExecutionFailedCause::try_from(pb.cause)
            .unwrap_or(pb::SignalExternalWorkflowExecutionFailedCause::Invalid);

        api_types::SignalExternalWorkflowExecutionFailedEventAttributes {
            cause: Some(cause_enum.as_str_name().to_string()),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            initiated_event_id: pb.initiated_event_id,
            workflow_execution: pb.workflow_execution.map(Into::into),
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
        }
    }
}

impl From<pb::ExternalWorkflowExecutionSignaledEventAttributes>
    for api_types::ExternalWorkflowExecutionSignaledEventAttributes
{
    fn from(pb: pb::ExternalWorkflowExecutionSignaledEventAttributes) -> Self {
        api_types::ExternalWorkflowExecutionSignaledEventAttributes {
            initiated_event_id: pb.initiated_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
            workflow_execution: pb.workflow_execution.map(Into::into),
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
        }
    }
}

impl From<pb::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes>
    for api_types::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes
{
    fn from(pb: pb::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes) -> Self {
        api_types::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes {
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
            workflow_execution: pb.workflow_execution.map(Into::into),
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
            child_workflow_only: pb.child_workflow_only,
        }
    }
}

impl From<pb::RequestCancelExternalWorkflowExecutionFailedEventAttributes>
    for api_types::RequestCancelExternalWorkflowExecutionFailedEventAttributes
{
    fn from(pb: pb::RequestCancelExternalWorkflowExecutionFailedEventAttributes) -> Self {
        let cause_enum = pb::CancelExternalWorkflowExecutionFailedCause::try_from(pb.cause)
            .unwrap_or(pb::CancelExternalWorkflowExecutionFailedCause::Invalid);

        api_types::RequestCancelExternalWorkflowExecutionFailedEventAttributes {
            cause: Some(cause_enum.as_str_name().to_string()),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            initiated_event_id: pb.initiated_event_id,
            workflow_execution: pb.workflow_execution.map(Into::into),
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
        }
    }
}

impl From<pb::StartChildWorkflowExecutionInitiatedEventAttributes>
    for api_types::StartChildWorkflowExecutionInitiatedEventAttributes
{
    fn from(pb: pb::StartChildWorkflowExecutionInitiatedEventAttributes) -> Self {
        let workflow_id_reuse_policy = reuse_policy_from_pb(pb.workflow_id_reuse_policy);
        let parent_close_policy = parent_close_policy_from_pb(pb.parent_close_policy);

        api_types::StartChildWorkflowExecutionInitiatedEventAttributes {
            domain: pb.domain,
            workflow_id: pb.workflow_id,
            workflow_type: pb.workflow_type.map(Into::into),
            task_list: pb.task_list.map(Into::into),
            input: payload_to_bytes(pb.input),
            execution_start_to_close_timeout_seconds: duration_to_seconds(
                pb.execution_start_to_close_timeout,
            )
            .unwrap_or(0),
            task_start_to_close_timeout_seconds: duration_to_seconds(
                pb.task_start_to_close_timeout,
            )
            .unwrap_or(0),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            workflow_id_reuse_policy,
            retry_policy: pb.retry_policy.map(Into::into),
            cron_schedule: Some(pb.cron_schedule).filter(|s| !s.is_empty()),
            header: pb.header.map(pb_header_to_api),
            parent_close_policy,
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
        }
    }
}

impl From<pb::ChildWorkflowExecutionStartedEventAttributes>
    for api_types::ChildWorkflowExecutionStartedEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionStartedEventAttributes) -> Self {
        api_types::ChildWorkflowExecutionStartedEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            initiated_event_id: pb.initiated_event_id,
        }
    }
}

impl From<pb::ChildWorkflowExecutionCompletedEventAttributes>
    for api_types::ChildWorkflowExecutionCompletedEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionCompletedEventAttributes) -> Self {
        api_types::ChildWorkflowExecutionCompletedEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            result: payload_to_bytes(pb.result),
            initiated_event_id: pb.initiated_event_id,
            started_event_id: pb.started_event_id,
        }
    }
}

impl From<pb::ChildWorkflowExecutionFailedEventAttributes>
    for api_types::ChildWorkflowExecutionFailedEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionFailedEventAttributes) -> Self {
        api_types::ChildWorkflowExecutionFailedEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            reason: pb.failure.as_ref().map(|f| f.reason.clone()),
            details: failure_to_details(pb.failure),
            initiated_event_id: pb.initiated_event_id,
            started_event_id: pb.started_event_id,
        }
    }
}

impl From<pb::ChildWorkflowExecutionCanceledEventAttributes>
    for api_types::ChildWorkflowExecutionCanceledEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionCanceledEventAttributes) -> Self {
        api_types::ChildWorkflowExecutionCanceledEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            details: payload_to_bytes(pb.details),
            initiated_event_id: pb.initiated_event_id,
            started_event_id: pb.started_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
        }
    }
}

impl From<pb::ChildWorkflowExecutionTimedOutEventAttributes>
    for api_types::ChildWorkflowExecutionTimedOutEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionTimedOutEventAttributes) -> Self {
        use api_types::TimeoutType;
        let timeout_type = match pb.timeout_type {
            1 => TimeoutType::StartToClose,
            2 => TimeoutType::ScheduleToStart,
            3 => TimeoutType::ScheduleToClose,
            4 => TimeoutType::Heartbeat,
            _ => TimeoutType::StartToClose,
        };

        api_types::ChildWorkflowExecutionTimedOutEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            timeout_type,
            initiated_event_id: pb.initiated_event_id,
            started_event_id: pb.started_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
        }
    }
}

impl From<pb::ChildWorkflowExecutionTerminatedEventAttributes>
    for api_types::ChildWorkflowExecutionTerminatedEventAttributes
{
    fn from(pb: pb::ChildWorkflowExecutionTerminatedEventAttributes) -> Self {
        api_types::ChildWorkflowExecutionTerminatedEventAttributes {
            workflow_execution: pb.workflow_execution.map(Into::into),
            workflow_type: pb.workflow_type.map(Into::into),
            initiated_event_id: pb.initiated_event_id,
            started_event_id: pb.started_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
        }
    }
}

impl From<pb::TimerCanceledEventAttributes> for api_types::TimerCanceledEventAttributes {
    fn from(pb: pb::TimerCanceledEventAttributes) -> Self {
        api_types::TimerCanceledEventAttributes {
            timer_id: pb.timer_id,
            started_event_id: pb.started_event_id,
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            identity: pb.identity,
        }
    }
}

impl From<pb::UpsertWorkflowSearchAttributesEventAttributes>
    for api_types::UpsertWorkflowSearchAttributesEventAttributes
{
    fn from(pb: pb::UpsertWorkflowSearchAttributesEventAttributes) -> Self {
        api_types::UpsertWorkflowSearchAttributesEventAttributes {
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            search_attributes: pb.search_attributes.map(pb_search_attributes_to_api),
        }
    }
}

impl From<pb::WorkflowExecutionCancelRequestedEventAttributes>
    for api_types::WorkflowExecutionCancelRequestedEventAttributes
{
    fn from(pb: pb::WorkflowExecutionCancelRequestedEventAttributes) -> Self {
        let external_workflow_execution = pb
            .external_execution_info
            .as_ref()
            .and_then(|info| info.workflow_execution.clone())
            .map(Into::into);
        // Proto folds Thrift's `externalInitiatedEventId` +
        // `externalWorkflowExecution` pair into `ExternalExecutionInfo`.
        let external_initiated_event_id = pb
            .external_execution_info
            .as_ref()
            .map(|info| info.initiated_id)
            .unwrap_or(0);

        api_types::WorkflowExecutionCancelRequestedEventAttributes {
            cause: Some(pb.cause).filter(|c| !c.is_empty()),
            external_initiated_event_id,
            external_workflow_execution,
            identity: pb.identity,
        }
    }
}

impl From<pb::WorkflowExecutionSignaledEventAttributes>
    for api_types::WorkflowExecutionSignaledEventAttributes
{
    fn from(pb: pb::WorkflowExecutionSignaledEventAttributes) -> Self {
        api_types::WorkflowExecutionSignaledEventAttributes {
            signal_name: pb.signal_name,
            input: payload_to_bytes(pb.input),
            identity: pb.identity,
        }
    }
}

impl From<pb::ExternalWorkflowExecutionCancelRequestedEventAttributes>
    for api_types::ExternalWorkflowExecutionCancelRequestedEventAttributes
{
    fn from(pb: pb::ExternalWorkflowExecutionCancelRequestedEventAttributes) -> Self {
        api_types::ExternalWorkflowExecutionCancelRequestedEventAttributes {
            initiated_event_id: pb.initiated_event_id,
            domain: if pb.domain.is_empty() {
                None
            } else {
                Some(pb.domain)
            },
            workflow_execution: pb.workflow_execution.map(Into::into),
        }
    }
}

impl From<pb::DecisionTaskTimedOutEventAttributes>
    for api_types::DecisionTaskTimedOutEventAttributes
{
    fn from(pb: pb::DecisionTaskTimedOutEventAttributes) -> Self {
        use api_types::TimeoutType;

        let timeout_type = match pb.timeout_type {
            1 => TimeoutType::StartToClose,
            2 => TimeoutType::ScheduleToStart,
            3 => TimeoutType::ScheduleToClose,
            4 => TimeoutType::Heartbeat,
            _ => TimeoutType::StartToClose, // Default fallback
        };

        let cause = pb::DecisionTaskTimedOutCause::try_from(pb.cause)
            .unwrap_or(pb::DecisionTaskTimedOutCause::Invalid);

        api_types::DecisionTaskTimedOutEventAttributes {
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            timeout_type,
            base_run_id: Some(pb.base_run_id).filter(|s| !s.is_empty()),
            new_run_id: Some(pb.new_run_id).filter(|s| !s.is_empty()),
            fork_event_version: pb.fork_event_version,
            reason: Some(pb.reason).filter(|s| !s.is_empty()),
            cause: Some(cause.as_str_name().to_string()),
            request_id: Some(pb.request_id).filter(|s| !s.is_empty()),
        }
    }
}

impl From<pb::DecisionTaskFailedEventAttributes> for api_types::DecisionTaskFailedEventAttributes {
    fn from(pb: pb::DecisionTaskFailedEventAttributes) -> Self {
        let cause = pb::DecisionTaskFailedCause::try_from(pb.cause)
            .unwrap_or(pb::DecisionTaskFailedCause::Invalid);

        api_types::DecisionTaskFailedEventAttributes {
            scheduled_event_id: pb.scheduled_event_id,
            started_event_id: pb.started_event_id,
            cause: Some(cause.as_str_name().to_string()),
            reason: pb.failure.as_ref().map(|f| f.reason.clone()),
            details: pb.failure.as_ref().map(|f| f.details.clone()),
            identity: pb.identity,
            base_run_id: Some(pb.base_run_id).filter(|s| !s.is_empty()),
            new_run_id: Some(pb.new_run_id).filter(|s| !s.is_empty()),
            fork_event_version: pb.fork_event_version,
            binary_checksum: pb.binary_checksum,
            request_id: Some(pb.request_id).filter(|s| !s.is_empty()),
        }
    }
}

impl From<pb::RequestCancelActivityTaskFailedEventAttributes>
    for api_types::RequestCancelActivityTaskFailedEventAttributes
{
    fn from(pb: pb::RequestCancelActivityTaskFailedEventAttributes) -> Self {
        api_types::RequestCancelActivityTaskFailedEventAttributes {
            activity_id: pb.activity_id,
            cause: Some(pb.cause).filter(|s| !s.is_empty()),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

impl From<pb::CancelTimerFailedEventAttributes> for api_types::CancelTimerFailedEventAttributes {
    fn from(pb: pb::CancelTimerFailedEventAttributes) -> Self {
        api_types::CancelTimerFailedEventAttributes {
            timer_id: pb.timer_id,
            cause: Some(pb.cause).filter(|s| !s.is_empty()),
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
            identity: pb.identity,
        }
    }
}

impl From<pb::WorkflowExecutionTerminatedEventAttributes>
    for api_types::WorkflowExecutionTerminatedEventAttributes
{
    fn from(pb: pb::WorkflowExecutionTerminatedEventAttributes) -> Self {
        api_types::WorkflowExecutionTerminatedEventAttributes {
            reason: Some(pb.reason).filter(|s| !s.is_empty()),
            details: payload_to_bytes(pb.details),
            identity: pb.identity,
        }
    }
}

impl From<pb::StartChildWorkflowExecutionFailedEventAttributes>
    for api_types::StartChildWorkflowExecutionFailedEventAttributes
{
    fn from(pb: pb::StartChildWorkflowExecutionFailedEventAttributes) -> Self {
        let cause = pb::ChildWorkflowExecutionFailedCause::try_from(pb.cause)
            .unwrap_or(pb::ChildWorkflowExecutionFailedCause::Invalid);

        api_types::StartChildWorkflowExecutionFailedEventAttributes {
            domain: pb.domain,
            workflow_id: pb.workflow_id,
            workflow_type: pb.workflow_type.map(Into::into),
            cause: Some(cause.as_str_name().to_string()),
            control: if pb.control.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&pb.control).into_owned())
            },
            initiated_event_id: pb.initiated_event_id,
            decision_task_completed_event_id: pb.decision_task_completed_event_id,
        }
    }
}

// ============================================================================
// Event Type Mapping
// ============================================================================

/// Determine EventType from protobuf history_event::Attributes oneof
fn pb_attributes_to_event_type(
    attr: &Option<pb::history_event::Attributes>,
) -> api_types::EventType {
    use pb::history_event::Attributes;

    match attr {
        Some(Attributes::WorkflowExecutionStartedEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionStarted
        }
        Some(Attributes::WorkflowExecutionCompletedEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionCompleted
        }
        Some(Attributes::WorkflowExecutionFailedEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionFailed
        }
        Some(Attributes::WorkflowExecutionTimedOutEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionTimedOut
        }
        Some(Attributes::WorkflowExecutionContinuedAsNewEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionContinuedAsNew
        }
        Some(Attributes::DecisionTaskScheduledEventAttributes(_)) => {
            api_types::EventType::DecisionTaskScheduled
        }
        Some(Attributes::DecisionTaskStartedEventAttributes(_)) => {
            api_types::EventType::DecisionTaskStarted
        }
        Some(Attributes::DecisionTaskCompletedEventAttributes(_)) => {
            api_types::EventType::DecisionTaskCompleted
        }
        Some(Attributes::DecisionTaskTimedOutEventAttributes(_)) => {
            api_types::EventType::DecisionTaskTimedOut
        }
        Some(Attributes::DecisionTaskFailedEventAttributes(_)) => {
            api_types::EventType::DecisionTaskFailed
        }
        Some(Attributes::ActivityTaskScheduledEventAttributes(_)) => {
            api_types::EventType::ActivityTaskScheduled
        }
        Some(Attributes::ActivityTaskStartedEventAttributes(_)) => {
            api_types::EventType::ActivityTaskStarted
        }
        Some(Attributes::ActivityTaskCompletedEventAttributes(_)) => {
            api_types::EventType::ActivityTaskCompleted
        }
        Some(Attributes::ActivityTaskFailedEventAttributes(_)) => {
            api_types::EventType::ActivityTaskFailed
        }
        Some(Attributes::ActivityTaskTimedOutEventAttributes(_)) => {
            api_types::EventType::ActivityTaskTimedOut
        }
        Some(Attributes::ActivityTaskCancelRequestedEventAttributes(_)) => {
            api_types::EventType::ActivityTaskCancelRequested
        }
        Some(Attributes::RequestCancelActivityTaskFailedEventAttributes(_)) => {
            api_types::EventType::RequestCancelActivityTaskFailed
        }
        Some(Attributes::ActivityTaskCanceledEventAttributes(_)) => {
            api_types::EventType::ActivityTaskCanceled
        }
        Some(Attributes::TimerStartedEventAttributes(_)) => api_types::EventType::TimerStarted,
        Some(Attributes::TimerFiredEventAttributes(_)) => api_types::EventType::TimerFired,
        Some(Attributes::TimerCanceledEventAttributes(_)) => api_types::EventType::TimerCanceled,
        Some(Attributes::CancelTimerFailedEventAttributes(_)) => {
            api_types::EventType::CancelTimerFailed
        }
        Some(Attributes::WorkflowExecutionCancelRequestedEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionCancelRequested
        }
        Some(Attributes::WorkflowExecutionCanceledEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionCanceled
        }
        Some(Attributes::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(_)) => {
            api_types::EventType::RequestCancelExternalWorkflowExecutionInitiated
        }
        Some(Attributes::RequestCancelExternalWorkflowExecutionFailedEventAttributes(_)) => {
            api_types::EventType::RequestCancelExternalWorkflowExecutionFailed
        }
        Some(Attributes::ExternalWorkflowExecutionCancelRequestedEventAttributes(_)) => {
            api_types::EventType::ExternalWorkflowExecutionCancelRequested
        }
        Some(Attributes::MarkerRecordedEventAttributes(_)) => api_types::EventType::MarkerRecorded,
        Some(Attributes::WorkflowExecutionSignaledEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionSignaled
        }
        Some(Attributes::WorkflowExecutionTerminatedEventAttributes(_)) => {
            api_types::EventType::WorkflowExecutionTerminated
        }
        Some(Attributes::SignalExternalWorkflowExecutionInitiatedEventAttributes(_)) => {
            api_types::EventType::SignalExternalWorkflowExecutionInitiated
        }
        Some(Attributes::SignalExternalWorkflowExecutionFailedEventAttributes(_)) => {
            api_types::EventType::SignalExternalWorkflowExecutionFailed
        }
        Some(Attributes::ExternalWorkflowExecutionSignaledEventAttributes(_)) => {
            api_types::EventType::ExternalWorkflowExecutionSignaled
        }
        Some(Attributes::UpsertWorkflowSearchAttributesEventAttributes(_)) => {
            api_types::EventType::UpsertWorkflowSearchAttributes
        }
        Some(Attributes::StartChildWorkflowExecutionInitiatedEventAttributes(_)) => {
            api_types::EventType::StartChildWorkflowExecutionInitiated
        }
        Some(Attributes::StartChildWorkflowExecutionFailedEventAttributes(_)) => {
            api_types::EventType::StartChildWorkflowExecutionFailed
        }
        Some(Attributes::ChildWorkflowExecutionStartedEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionStarted
        }
        Some(Attributes::ChildWorkflowExecutionCompletedEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionCompleted
        }
        Some(Attributes::ChildWorkflowExecutionFailedEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionFailed
        }
        Some(Attributes::ChildWorkflowExecutionTimedOutEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionTimedOut
        }
        Some(Attributes::ChildWorkflowExecutionCanceledEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionCanceled
        }
        Some(Attributes::ChildWorkflowExecutionTerminatedEventAttributes(_)) => {
            api_types::EventType::ChildWorkflowExecutionTerminated
        }
        // No attributes present, or an attribute type this client does not model
        // (e.g. an unknown / newer server event type). Surface it explicitly
        // instead of silently mislabeling it as `WorkflowExecutionStarted`.
        _ => api_types::EventType::Unknown,
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn test_workflow_execution_completed_conversion() {
        let pb = pb::WorkflowExecutionCompletedEventAttributes {
            result: Some(pb::Payload {
                data: b"test_result".to_vec(),
            }),
            decision_task_completed_event_id: 123,
        };

        let api: api_types::WorkflowExecutionCompletedEventAttributes = pb.into();

        assert_eq!(api.result, Some(b"test_result".to_vec()));
        assert_eq!(api.decision_task_completed_event_id, 123);
    }

    #[test]
    fn test_timer_started_conversion() {
        let pb = pb::TimerStartedEventAttributes {
            timer_id: "timer-1".to_string(),
            start_to_fire_timeout: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            decision_task_completed_event_id: 456,
        };

        let api: api_types::TimerStartedEventAttributes = pb.into();

        assert_eq!(api.timer_id, "timer-1");
        assert_eq!(api.start_to_fire_timeout_seconds, 5);
        assert_eq!(api.decision_task_completed_event_id, 456);
    }

    #[test]
    fn test_marker_recorded_conversion() {
        let mut header_fields = HashMap::new();
        header_fields.insert(
            "key1".to_string(),
            pb::Payload {
                data: b"val1".to_vec(),
            },
        );

        let pb = pb::MarkerRecordedEventAttributes {
            marker_name: "test-marker".to_string(),
            details: Some(pb::Payload {
                data: b"details".to_vec(),
            }),
            decision_task_completed_event_id: 789,
            header: Some(pb::Header {
                fields: header_fields,
            }),
        };

        let api: api_types::MarkerRecordedEventAttributes = pb.into();

        assert_eq!(api.marker_name, "test-marker");
        assert_eq!(api.details, Some(b"details".to_vec()));
        assert_eq!(api.decision_task_completed_event_id, 789);

        let header = api.header.unwrap();
        assert_eq!(header.fields.get("key1").unwrap(), &b"val1".to_vec());
    }

    /// The propagation `header` on the started / activity-scheduled events maps
    /// pb → api (issue #39): the worker reads it to seed the workflow's
    /// propagation context and to mirror the scheduling decision's header.
    #[test]
    fn test_started_and_activity_scheduled_header_conversion() {
        let mut header_fields = HashMap::new();
        header_fields.insert(
            "traceparent".to_string(),
            pb::Payload {
                data: b"00-abc-def-01".to_vec(),
            },
        );
        let pb_header = pb::Header {
            fields: header_fields,
        };

        let started = pb::WorkflowExecutionStartedEventAttributes {
            header: Some(pb_header.clone()),
            ..Default::default()
        };
        let api: api_types::WorkflowExecutionStartedEventAttributes = started.into();
        assert_eq!(
            api.header.unwrap().fields.get("traceparent"),
            Some(&b"00-abc-def-01".to_vec())
        );

        let scheduled = pb::ActivityTaskScheduledEventAttributes {
            header: Some(pb_header),
            ..Default::default()
        };
        let api: api_types::ActivityTaskScheduledEventAttributes = scheduled.into();
        assert_eq!(
            api.header.unwrap().fields.get("traceparent"),
            Some(&b"00-abc-def-01".to_vec())
        );
    }

    #[test]
    fn test_start_child_workflow_initiated_conversion() {
        let pb = pb::StartChildWorkflowExecutionInitiatedEventAttributes {
            domain: "test-domain".to_string(),
            workflow_id: "child-wf-1".to_string(),
            workflow_type: Some(pb::WorkflowType {
                name: "ChildType".to_string(),
            }),
            task_list: Some(pb::TaskList {
                name: "child-task-list".to_string(),
                kind: 0,
            }),
            input: Some(pb::Payload {
                data: b"input".to_vec(),
            }),
            execution_start_to_close_timeout: Some(prost_types::Duration {
                seconds: 100,
                nanos: 0,
            }),
            task_start_to_close_timeout: Some(prost_types::Duration {
                seconds: 200,
                nanos: 0,
            }),
            decision_task_completed_event_id: 321,
            // Wire discriminants (see generated `WorkflowIdReusePolicy`/`ParentClosePolicy`):
            // RejectDuplicate is wire 3, RequestCancel is wire 2 — NOT the domain ordinals.
            workflow_id_reuse_policy: pb::WorkflowIdReusePolicy::RejectDuplicate as i32,
            cron_schedule: "0 * * * *".to_string(),
            parent_close_policy: pb::ParentClosePolicy::RequestCancel as i32,
            control: b"control-data".to_vec(),
            ..Default::default()
        };

        let api: api_types::StartChildWorkflowExecutionInitiatedEventAttributes = pb.into();

        assert_eq!(api.domain, "test-domain");
        assert_eq!(api.workflow_id, "child-wf-1");
        assert_eq!(api.workflow_type.unwrap().name, "ChildType");
        assert_eq!(api.task_list.unwrap().name, "child-task-list");
        assert_eq!(api.input, Some(b"input".to_vec()));
        assert_eq!(api.execution_start_to_close_timeout_seconds, 100);
        assert_eq!(api.task_start_to_close_timeout_seconds, 200);
        assert_eq!(
            api.workflow_id_reuse_policy,
            Some(api_types::WorkflowIdReusePolicy::RejectDuplicate)
        );
        assert_eq!(api.cron_schedule, Some("0 * * * *".to_string()));
        assert_eq!(
            api.parent_close_policy,
            Some(api_types::ParentClosePolicy::RequestCancel)
        );
        assert_eq!(api.control, Some("control-data".to_string()));
    }

    #[test]
    fn test_cancel_requested_maps_external_execution_info() {
        let pb = pb::WorkflowExecutionCancelRequestedEventAttributes {
            cause: "operator".to_string(),
            identity: "cli".to_string(),
            external_execution_info: Some(pb::ExternalExecutionInfo {
                workflow_execution: Some(pb::WorkflowExecution {
                    workflow_id: "ext-wf".to_string(),
                    run_id: "ext-run".to_string(),
                }),
                initiated_id: 42,
            }),
            ..Default::default()
        };

        let api: api_types::WorkflowExecutionCancelRequestedEventAttributes = pb.into();

        assert_eq!(api.cause, Some("operator".to_string()));
        assert_eq!(api.external_initiated_event_id, 42);
        let ext = api.external_workflow_execution.unwrap();
        assert_eq!(ext.workflow_id, "ext-wf");
        assert_eq!(ext.run_id, "ext-run");
        assert_eq!(api.identity, "cli");
    }

    #[test]
    fn test_cancel_requested_without_external_info_defaults_to_zero() {
        let pb = pb::WorkflowExecutionCancelRequestedEventAttributes {
            identity: "cli".to_string(),
            ..Default::default()
        };

        let api: api_types::WorkflowExecutionCancelRequestedEventAttributes = pb.into();

        assert_eq!(api.cause, None);
        assert_eq!(api.external_initiated_event_id, 0);
        assert_eq!(api.external_workflow_execution, None);
    }

    #[test]
    fn test_attributes_to_event_type() {
        // Test a few event type mappings
        let attr = Some(
            pb::history_event::Attributes::WorkflowExecutionStartedEventAttributes(
                pb::WorkflowExecutionStartedEventAttributes::default(),
            ),
        );
        assert_eq!(
            pb_attributes_to_event_type(&attr),
            api_types::EventType::WorkflowExecutionStarted
        );

        let attr = Some(
            pb::history_event::Attributes::ActivityTaskFailedEventAttributes(
                pb::ActivityTaskFailedEventAttributes::default(),
            ),
        );
        assert_eq!(
            pb_attributes_to_event_type(&attr),
            api_types::EventType::ActivityTaskFailed
        );

        let attr = Some(pb::history_event::Attributes::TimerFiredEventAttributes(
            pb::TimerFiredEventAttributes::default(),
        ));
        assert_eq!(
            pb_attributes_to_event_type(&attr),
            api_types::EventType::TimerFired
        );
    }

    /// Every history-event attribute type this client models must map to a
    /// distinct, non-default `EventType`, and previously-missing types must not
    /// silently collapse into `WorkflowExecutionStarted`.
    #[test]
    fn test_previously_missing_attributes_map_to_correct_event_type() {
        use pb::history_event::Attributes;

        let cases: Vec<(Attributes, api_types::EventType)> = vec![
            (
                Attributes::DecisionTaskTimedOutEventAttributes(Default::default()),
                api_types::EventType::DecisionTaskTimedOut,
            ),
            (
                Attributes::DecisionTaskFailedEventAttributes(Default::default()),
                api_types::EventType::DecisionTaskFailed,
            ),
            (
                Attributes::RequestCancelActivityTaskFailedEventAttributes(Default::default()),
                api_types::EventType::RequestCancelActivityTaskFailed,
            ),
            (
                Attributes::CancelTimerFailedEventAttributes(Default::default()),
                api_types::EventType::CancelTimerFailed,
            ),
            (
                Attributes::WorkflowExecutionTerminatedEventAttributes(Default::default()),
                api_types::EventType::WorkflowExecutionTerminated,
            ),
            (
                Attributes::StartChildWorkflowExecutionFailedEventAttributes(Default::default()),
                api_types::EventType::StartChildWorkflowExecutionFailed,
            ),
        ];

        for (attr, expected) in cases {
            assert_eq!(pb_attributes_to_event_type(&Some(attr)), expected);
        }
    }

    /// An event with no attributes (or an attribute type this client does not
    /// model) must surface as `EventType::Unknown`, never as the default
    /// `WorkflowExecutionStarted`.
    #[test]
    fn test_unknown_attributes_surface_distinctly() {
        assert_eq!(
            pb_attributes_to_event_type(&None),
            api_types::EventType::Unknown
        );
    }

    /// Previously-missing attribute types must round-trip through the full
    /// `HistoryEvent` conversion, carrying their payload instead of dropping to
    /// `None`.
    #[test]
    fn test_previously_missing_attributes_round_trip() {
        use pb::history_event::Attributes;

        // DecisionTaskFailed carries a failure and reset run linkage.
        let event = pb::HistoryEvent {
            event_id: 7,
            attributes: Some(Attributes::DecisionTaskFailedEventAttributes(
                pb::DecisionTaskFailedEventAttributes {
                    scheduled_event_id: 3,
                    started_event_id: 4,
                    cause: pb::DecisionTaskFailedCause::UnhandledDecision as i32,
                    failure: Some(pb::Failure {
                        reason: "boom".to_string(),
                        details: b"stack".to_vec(),
                    }),
                    identity: "worker-1".to_string(),
                    new_run_id: "run-2".to_string(),
                    binary_checksum: "abc123".to_string(),
                    ..Default::default()
                },
            )),
            ..Default::default()
        };

        let api = pb_history_event_to_api(event);
        assert_eq!(api.event_type, api_types::EventType::DecisionTaskFailed);
        match api.attributes {
            Some(api_types::EventAttributes::DecisionTaskFailedEventAttributes(a)) => {
                assert_eq!(a.scheduled_event_id, 3);
                assert_eq!(a.started_event_id, 4);
                assert_eq!(
                    a.cause.as_deref(),
                    Some("DECISION_TASK_FAILED_CAUSE_UNHANDLED_DECISION")
                );
                assert_eq!(a.reason.as_deref(), Some("boom"));
                assert_eq!(a.details, Some(b"stack".to_vec()));
                assert_eq!(a.identity, "worker-1");
                assert_eq!(a.new_run_id.as_deref(), Some("run-2"));
                assert_eq!(a.binary_checksum, "abc123");
            }
            other => panic!("expected DecisionTaskFailed attributes, got {other:?}"),
        }

        // WorkflowExecutionTerminated carries reason/details/identity.
        let event = pb::HistoryEvent {
            attributes: Some(Attributes::WorkflowExecutionTerminatedEventAttributes(
                pb::WorkflowExecutionTerminatedEventAttributes {
                    reason: "terminated".to_string(),
                    details: Some(pb::Payload {
                        data: b"why".to_vec(),
                    }),
                    identity: "admin".to_string(),
                },
            )),
            ..Default::default()
        };
        let api = pb_history_event_to_api(event);
        assert_eq!(
            api.event_type,
            api_types::EventType::WorkflowExecutionTerminated
        );
        match api.attributes {
            Some(api_types::EventAttributes::WorkflowExecutionTerminatedEventAttributes(a)) => {
                assert_eq!(a.reason.as_deref(), Some("terminated"));
                assert_eq!(a.details, Some(b"why".to_vec()));
                assert_eq!(a.identity, "admin");
            }
            other => panic!("expected WorkflowExecutionTerminated attributes, got {other:?}"),
        }

        // StartChildWorkflowExecutionFailed carries the failure cause.
        let event = pb::HistoryEvent {
            attributes: Some(
                Attributes::StartChildWorkflowExecutionFailedEventAttributes(
                    pb::StartChildWorkflowExecutionFailedEventAttributes {
                        domain: "d".to_string(),
                        workflow_id: "child-1".to_string(),
                        cause: pb::ChildWorkflowExecutionFailedCause::WorkflowAlreadyRunning as i32,
                        initiated_event_id: 9,
                        decision_task_completed_event_id: 8,
                        ..Default::default()
                    },
                ),
            ),
            ..Default::default()
        };
        let api = pb_history_event_to_api(event);
        assert_eq!(
            api.event_type,
            api_types::EventType::StartChildWorkflowExecutionFailed
        );
        match api.attributes {
            Some(api_types::EventAttributes::StartChildWorkflowExecutionFailedEventAttributes(
                a,
            )) => {
                assert_eq!(a.workflow_id, "child-1");
                assert_eq!(
                    a.cause.as_deref(),
                    Some("CHILD_WORKFLOW_EXECUTION_FAILED_CAUSE_WORKFLOW_ALREADY_RUNNING")
                );
                assert_eq!(a.initiated_event_id, 9);
            }
            other => panic!("expected StartChildWorkflowExecutionFailed attributes, got {other:?}"),
        }
    }

    /// Replay regression for issue #159: a child workflow's reuse/parent-close policies
    /// must survive the full encode → wire → decode loop unchanged. This mirrors how the
    /// top-level start path is exercised end-to-end, but deterministically: the child
    /// decision path (`decision.rs`) encodes these enums with the very helpers used here
    /// (`reuse_policy_to_pb` / `parent_close_policy_to_pb`), so feeding their output back
    /// through the history-event decode proves encode and decode agree on the wire
    /// contract — no shifted or scrambled discriminants.
    #[test]
    fn test_child_workflow_policies_survive_replay_roundtrip() {
        for reuse in [
            api_types::WorkflowIdReusePolicy::AllowDuplicateFailedOnly,
            api_types::WorkflowIdReusePolicy::AllowDuplicate,
            api_types::WorkflowIdReusePolicy::RejectDuplicate,
            api_types::WorkflowIdReusePolicy::TerminateIfRunning,
        ] {
            for parent in [
                api_types::ParentClosePolicy::Terminate,
                api_types::ParentClosePolicy::RequestCancel,
                api_types::ParentClosePolicy::Abandon,
            ] {
                // Encode exactly as the child-workflow decision path does.
                let pb = pb::StartChildWorkflowExecutionInitiatedEventAttributes {
                    workflow_id: "child".to_string(),
                    workflow_id_reuse_policy: reuse_policy_to_pb(Some(reuse)),
                    parent_close_policy: parent_close_policy_to_pb(Some(parent)),
                    ..Default::default()
                };

                let api: api_types::StartChildWorkflowExecutionInitiatedEventAttributes = pb.into();

                assert_eq!(
                    api.workflow_id_reuse_policy,
                    Some(reuse),
                    "reuse policy {reuse:?} must survive the replay round-trip"
                );
                assert_eq!(
                    api.parent_close_policy,
                    Some(parent),
                    "parent close policy {parent:?} must survive the replay round-trip"
                );
            }
        }
    }

    /// Issue #171: the ContinuedAsNew *close* event intentionally narrows to just
    /// `new_execution_run_id`. Construct a fully-populated wire event and assert
    /// that the single surviving field carries through — the other ~14 fields are
    /// dropped by design (see the doc comment on the `From` impl). If a field is
    /// ever added to the domain struct, this test must be updated deliberately.
    #[test]
    fn test_continued_as_new_drops_new_run_config_fields() {
        let pb = pb::WorkflowExecutionContinuedAsNewEventAttributes {
            new_execution_run_id: "next-run".to_string(),
            workflow_type: Some(pb::WorkflowType {
                name: "wf".to_string(),
            }),
            task_list: Some(pb::TaskList {
                name: "tl".to_string(),
                kind: 0,
            }),
            input: Some(pb::Payload {
                data: b"input".to_vec(),
            }),
            execution_start_to_close_timeout: Some(prost_types::Duration {
                seconds: 100,
                nanos: 0,
            }),
            task_start_to_close_timeout: Some(prost_types::Duration {
                seconds: 10,
                nanos: 0,
            }),
            decision_task_completed_event_id: 42,
            backoff_start_interval: Some(prost_types::Duration {
                seconds: 5,
                nanos: 0,
            }),
            initiator: pb::ContinueAsNewInitiator::CronSchedule as i32,
            failure: Some(pb::Failure {
                reason: "boom".to_string(),
                details: b"stack".to_vec(),
            }),
            last_completion_result: Some(pb::Payload {
                data: b"last".to_vec(),
            }),
            header: Some(pb::Header {
                fields: HashMap::from([(
                    "traceparent".to_string(),
                    pb::Payload {
                        data: b"00-abc".to_vec(),
                    },
                )]),
            }),
            memo: Some(pb::Memo {
                fields: HashMap::from([(
                    "memo-key".to_string(),
                    pb::Payload {
                        data: b"memo-val".to_vec(),
                    },
                )]),
            }),
            search_attributes: Some(pb::SearchAttributes {
                indexed_fields: HashMap::from([(
                    "sa-key".to_string(),
                    pb::Payload {
                        data: b"sa-val".to_vec(),
                    },
                )]),
            }),
            ..Default::default()
        };

        let api: api_types::WorkflowExecutionContinuedAsNewEventAttributes = pb.into();

        // The single field the resolver needs, to follow the chain, survives.
        assert_eq!(api.new_execution_run_id, "next-run");
        // The domain struct has exactly one field; this equality pins that the
        // conversion carries nothing else. Adding a field forces revisiting this.
        assert_eq!(
            api,
            api_types::WorkflowExecutionContinuedAsNewEventAttributes {
                new_execution_run_id: "next-run".to_string(),
            }
        );
    }

    /// Issue #188: exhaustive `(Attributes, EventType)` table. Every history-event
    /// attribute variant maps to its own `EventType`; a transposed arm (e.g.
    /// swapping `ChildWorkflowExecutionFailed`/`TimedOut`) would compile clean
    /// under the function's wildcard but is caught here.
    ///
    /// Cross-check with `tests/event_type_discriminants.rs`: both this table and
    /// that test cover the full contiguous Thrift discriminant range `0..=41`
    /// (42 event types). The `_assert_attributes_exhaustive` guard below is
    /// compiler-enforced (no wildcard), so adding a wire attribute variant fails
    /// to compile until this table gains its row — and adding the paired
    /// `EventType` variant breaks the discriminants test's own exhaustiveness
    /// guard. The two therefore cannot drift apart.
    #[test]
    fn test_pb_attributes_to_event_type_full_table() {
        use api_types::EventType as E;
        use pb::history_event::Attributes as A;

        // (attributes variant with default payload, expected EventType)
        let table: Vec<(A, E)> = vec![
            (
                A::WorkflowExecutionStartedEventAttributes(Default::default()),
                E::WorkflowExecutionStarted,
            ),
            (
                A::WorkflowExecutionCompletedEventAttributes(Default::default()),
                E::WorkflowExecutionCompleted,
            ),
            (
                A::WorkflowExecutionFailedEventAttributes(Default::default()),
                E::WorkflowExecutionFailed,
            ),
            (
                A::WorkflowExecutionTimedOutEventAttributes(Default::default()),
                E::WorkflowExecutionTimedOut,
            ),
            (
                A::DecisionTaskScheduledEventAttributes(Default::default()),
                E::DecisionTaskScheduled,
            ),
            (
                A::DecisionTaskStartedEventAttributes(Default::default()),
                E::DecisionTaskStarted,
            ),
            (
                A::DecisionTaskCompletedEventAttributes(Default::default()),
                E::DecisionTaskCompleted,
            ),
            (
                A::DecisionTaskTimedOutEventAttributes(Default::default()),
                E::DecisionTaskTimedOut,
            ),
            (
                A::DecisionTaskFailedEventAttributes(Default::default()),
                E::DecisionTaskFailed,
            ),
            (
                A::ActivityTaskScheduledEventAttributes(Default::default()),
                E::ActivityTaskScheduled,
            ),
            (
                A::ActivityTaskStartedEventAttributes(Default::default()),
                E::ActivityTaskStarted,
            ),
            (
                A::ActivityTaskCompletedEventAttributes(Default::default()),
                E::ActivityTaskCompleted,
            ),
            (
                A::ActivityTaskFailedEventAttributes(Default::default()),
                E::ActivityTaskFailed,
            ),
            (
                A::ActivityTaskTimedOutEventAttributes(Default::default()),
                E::ActivityTaskTimedOut,
            ),
            (
                A::TimerStartedEventAttributes(Default::default()),
                E::TimerStarted,
            ),
            (
                A::TimerFiredEventAttributes(Default::default()),
                E::TimerFired,
            ),
            (
                A::ActivityTaskCancelRequestedEventAttributes(Default::default()),
                E::ActivityTaskCancelRequested,
            ),
            (
                A::RequestCancelActivityTaskFailedEventAttributes(Default::default()),
                E::RequestCancelActivityTaskFailed,
            ),
            (
                A::ActivityTaskCanceledEventAttributes(Default::default()),
                E::ActivityTaskCanceled,
            ),
            (
                A::TimerCanceledEventAttributes(Default::default()),
                E::TimerCanceled,
            ),
            (
                A::CancelTimerFailedEventAttributes(Default::default()),
                E::CancelTimerFailed,
            ),
            (
                A::MarkerRecordedEventAttributes(Default::default()),
                E::MarkerRecorded,
            ),
            (
                A::WorkflowExecutionSignaledEventAttributes(Default::default()),
                E::WorkflowExecutionSignaled,
            ),
            (
                A::WorkflowExecutionTerminatedEventAttributes(Default::default()),
                E::WorkflowExecutionTerminated,
            ),
            (
                A::WorkflowExecutionCancelRequestedEventAttributes(Default::default()),
                E::WorkflowExecutionCancelRequested,
            ),
            (
                A::WorkflowExecutionCanceledEventAttributes(Default::default()),
                E::WorkflowExecutionCanceled,
            ),
            (
                A::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(
                    Default::default(),
                ),
                E::RequestCancelExternalWorkflowExecutionInitiated,
            ),
            (
                A::RequestCancelExternalWorkflowExecutionFailedEventAttributes(Default::default()),
                E::RequestCancelExternalWorkflowExecutionFailed,
            ),
            (
                A::ExternalWorkflowExecutionCancelRequestedEventAttributes(Default::default()),
                E::ExternalWorkflowExecutionCancelRequested,
            ),
            (
                A::WorkflowExecutionContinuedAsNewEventAttributes(Default::default()),
                E::WorkflowExecutionContinuedAsNew,
            ),
            (
                A::StartChildWorkflowExecutionInitiatedEventAttributes(Default::default()),
                E::StartChildWorkflowExecutionInitiated,
            ),
            (
                A::StartChildWorkflowExecutionFailedEventAttributes(Default::default()),
                E::StartChildWorkflowExecutionFailed,
            ),
            (
                A::ChildWorkflowExecutionStartedEventAttributes(Default::default()),
                E::ChildWorkflowExecutionStarted,
            ),
            (
                A::ChildWorkflowExecutionCompletedEventAttributes(Default::default()),
                E::ChildWorkflowExecutionCompleted,
            ),
            (
                A::ChildWorkflowExecutionFailedEventAttributes(Default::default()),
                E::ChildWorkflowExecutionFailed,
            ),
            (
                A::ChildWorkflowExecutionCanceledEventAttributes(Default::default()),
                E::ChildWorkflowExecutionCanceled,
            ),
            (
                A::ChildWorkflowExecutionTimedOutEventAttributes(Default::default()),
                E::ChildWorkflowExecutionTimedOut,
            ),
            (
                A::ChildWorkflowExecutionTerminatedEventAttributes(Default::default()),
                E::ChildWorkflowExecutionTerminated,
            ),
            (
                A::SignalExternalWorkflowExecutionInitiatedEventAttributes(Default::default()),
                E::SignalExternalWorkflowExecutionInitiated,
            ),
            (
                A::SignalExternalWorkflowExecutionFailedEventAttributes(Default::default()),
                E::SignalExternalWorkflowExecutionFailed,
            ),
            (
                A::ExternalWorkflowExecutionSignaledEventAttributes(Default::default()),
                E::ExternalWorkflowExecutionSignaled,
            ),
            (
                A::UpsertWorkflowSearchAttributesEventAttributes(Default::default()),
                E::UpsertWorkflowSearchAttributes,
            ),
        ];

        for (attr, expected) in &table {
            assert_eq!(
                pb_attributes_to_event_type(&Some(attr.clone())),
                *expected,
                "attribute {attr:?} must map to {expected:?}",
            );
        }

        // The table must cover every Thrift discriminant 0..=41 exactly once: no
        // gaps (a missing event type), no duplicates (a transposed/copy-pasted
        // arm). This pins the table to the same range the discriminants test pins
        // to Thrift, so the two stay in lock-step.
        let mut covered: Vec<i32> = table.iter().map(|(_, e)| *e as i32).collect();
        covered.sort_unstable();
        let expected_range: Vec<i32> = (0..=41).collect();
        assert_eq!(
            covered, expected_range,
            "table must cover Thrift EventType discriminants 0..=41 exactly once",
        );
    }

    /// Compiler-enforced exhaustiveness guard for issue #188: adding a wire
    /// attribute variant fails to compile here (no wildcard arm), forcing the
    /// table above — and the paired `EventType` — to be updated in the same
    /// change. Never referenced at runtime; it exists purely for the type check.
    #[allow(dead_code)]
    fn _assert_attributes_exhaustive(a: &pb::history_event::Attributes) {
        use pb::history_event::Attributes as A;
        match a {
            A::WorkflowExecutionStartedEventAttributes(_)
            | A::WorkflowExecutionCompletedEventAttributes(_)
            | A::WorkflowExecutionFailedEventAttributes(_)
            | A::WorkflowExecutionTimedOutEventAttributes(_)
            | A::DecisionTaskScheduledEventAttributes(_)
            | A::DecisionTaskStartedEventAttributes(_)
            | A::DecisionTaskCompletedEventAttributes(_)
            | A::DecisionTaskTimedOutEventAttributes(_)
            | A::DecisionTaskFailedEventAttributes(_)
            | A::ActivityTaskScheduledEventAttributes(_)
            | A::ActivityTaskStartedEventAttributes(_)
            | A::ActivityTaskCompletedEventAttributes(_)
            | A::ActivityTaskFailedEventAttributes(_)
            | A::ActivityTaskTimedOutEventAttributes(_)
            | A::TimerStartedEventAttributes(_)
            | A::TimerFiredEventAttributes(_)
            | A::ActivityTaskCancelRequestedEventAttributes(_)
            | A::RequestCancelActivityTaskFailedEventAttributes(_)
            | A::ActivityTaskCanceledEventAttributes(_)
            | A::TimerCanceledEventAttributes(_)
            | A::CancelTimerFailedEventAttributes(_)
            | A::MarkerRecordedEventAttributes(_)
            | A::WorkflowExecutionSignaledEventAttributes(_)
            | A::WorkflowExecutionTerminatedEventAttributes(_)
            | A::WorkflowExecutionCancelRequestedEventAttributes(_)
            | A::WorkflowExecutionCanceledEventAttributes(_)
            | A::RequestCancelExternalWorkflowExecutionInitiatedEventAttributes(_)
            | A::RequestCancelExternalWorkflowExecutionFailedEventAttributes(_)
            | A::ExternalWorkflowExecutionCancelRequestedEventAttributes(_)
            | A::WorkflowExecutionContinuedAsNewEventAttributes(_)
            | A::StartChildWorkflowExecutionInitiatedEventAttributes(_)
            | A::StartChildWorkflowExecutionFailedEventAttributes(_)
            | A::ChildWorkflowExecutionStartedEventAttributes(_)
            | A::ChildWorkflowExecutionCompletedEventAttributes(_)
            | A::ChildWorkflowExecutionFailedEventAttributes(_)
            | A::ChildWorkflowExecutionCanceledEventAttributes(_)
            | A::ChildWorkflowExecutionTimedOutEventAttributes(_)
            | A::ChildWorkflowExecutionTerminatedEventAttributes(_)
            | A::SignalExternalWorkflowExecutionInitiatedEventAttributes(_)
            | A::SignalExternalWorkflowExecutionFailedEventAttributes(_)
            | A::ExternalWorkflowExecutionSignaledEventAttributes(_)
            | A::UpsertWorkflowSearchAttributesEventAttributes(_) => {}
        }
    }

    /// Issue #190: an unknown wire `cause` on `SignalExternalWorkflowExecutionFailed`
    /// falls back to the `Invalid` sentinel string rather than panicking, mirroring
    /// the `DecisionTaskFailedCause` fallback pattern.
    #[test]
    fn test_signal_external_failed_unknown_cause_defaults_to_invalid() {
        let pb = pb::SignalExternalWorkflowExecutionFailedEventAttributes {
            cause: 9999, // no such wire variant
            initiated_event_id: 3,
            decision_task_completed_event_id: 2,
            ..Default::default()
        };
        let api: api_types::SignalExternalWorkflowExecutionFailedEventAttributes = pb.into();
        assert_eq!(
            api.cause.as_deref(),
            Some(pb::SignalExternalWorkflowExecutionFailedCause::Invalid.as_str_name())
        );

        // A known wire cause still maps to its own name.
        let pb = pb::SignalExternalWorkflowExecutionFailedEventAttributes {
            cause: pb::SignalExternalWorkflowExecutionFailedCause::UnknownExternalWorkflowExecution
                as i32,
            ..Default::default()
        };
        let api: api_types::SignalExternalWorkflowExecutionFailedEventAttributes = pb.into();
        assert_eq!(
            api.cause.as_deref(),
            Some(
                pb::SignalExternalWorkflowExecutionFailedCause::UnknownExternalWorkflowExecution
                    .as_str_name()
            )
        );
    }

    /// Issue #190: unknown wire `cause` on `RequestCancelExternalWorkflowExecutionFailed`
    /// falls back to the `Invalid` sentinel string.
    #[test]
    fn test_cancel_external_failed_unknown_cause_defaults_to_invalid() {
        let pb = pb::RequestCancelExternalWorkflowExecutionFailedEventAttributes {
            cause: 9999, // no such wire variant
            initiated_event_id: 3,
            decision_task_completed_event_id: 2,
            ..Default::default()
        };
        let api: api_types::RequestCancelExternalWorkflowExecutionFailedEventAttributes = pb.into();
        assert_eq!(
            api.cause.as_deref(),
            Some(pb::CancelExternalWorkflowExecutionFailedCause::Invalid.as_str_name())
        );
    }
}
