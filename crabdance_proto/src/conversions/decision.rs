//! Conversions for decision task operations

use crate::generated as pb;
use crate::shared as api_types;
use crate::workflow_service as api;

use super::helpers::*;

// ============================================================================
// Poll for Decision Task
// ============================================================================

impl From<api::PollForDecisionTaskRequest> for pb::PollForDecisionTaskRequest {
    fn from(req: api::PollForDecisionTaskRequest) -> Self {
        pb::PollForDecisionTaskRequest {
            domain: req.domain,
            task_list: req.task_list.map(Into::into),
            identity: req.identity,
            binary_checksum: req.binary_checksum,
        }
    }
}

impl From<pb::PollForDecisionTaskResponse> for api::PollForDecisionTaskResponse {
    fn from(resp: pb::PollForDecisionTaskResponse) -> Self {
        api::PollForDecisionTaskResponse {
            task_token: resp.task_token,
            workflow_execution: resp.workflow_execution.map(Into::into),
            workflow_type: resp.workflow_type.map(Into::into),
            previous_started_event_id: resp.previous_started_event_id.unwrap_or(0),
            started_event_id: resp.started_event_id,
            attempt: resp.attempt as i32,
            backlog_count_hint: resp.backlog_count_hint,
            history: resp.history.map(super::history::pb_history_to_api),
            next_page_token: Some(resp.next_page_token),
            query: resp.query.map(super::workflow::pb_workflow_query_to_api),
            workflow_execution_task_list: resp.workflow_execution_task_list.map(Into::into),
            scheduled_timestamp: resp.scheduled_time.and_then(timestamp_to_nanos),
            started_timestamp: resp.started_time.and_then(timestamp_to_nanos),
            queries: Some(
                resp.queries
                    .into_iter()
                    .map(|(k, v)| (k, super::workflow::pb_workflow_query_to_api(v)))
                    .collect(),
            ),
            next_event_id: resp.next_event_id,
            total_history_bytes: resp.total_history_bytes,
        }
    }
}

// ============================================================================
// Respond Decision Task Completed
// ============================================================================

impl From<api::RespondDecisionTaskCompletedRequest> for pb::RespondDecisionTaskCompletedRequest {
    fn from(req: api::RespondDecisionTaskCompletedRequest) -> Self {
        pb::RespondDecisionTaskCompletedRequest {
            task_token: req.task_token,
            decisions: req.decisions.into_iter().map(api_decision_to_pb).collect(),
            execution_context: req.execution_context.unwrap_or_default(),
            identity: req.identity,
            sticky_attributes: req
                .sticky_attributes
                .map(|sa| pb::StickyExecutionAttributes {
                    worker_task_list: sa.worker_task_list.map(Into::into),
                    schedule_to_start_timeout: seconds_to_duration(Some(
                        sa.schedule_to_start_timeout_seconds,
                    )),
                }),
            return_new_decision_task: req.return_new_decision_task,
            force_create_new_decision_task: req.force_create_new_decision_task,
            binary_checksum: req.binary_checksum,
            query_results: req
                .query_results
                .map(|qr| {
                    qr.into_iter()
                        .map(|(k, v)| (k, api_workflow_query_result_to_pb(v)))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

impl From<pb::RespondDecisionTaskCompletedResponse> for api::RespondDecisionTaskCompletedResponse {
    fn from(resp: pb::RespondDecisionTaskCompletedResponse) -> Self {
        api::RespondDecisionTaskCompletedResponse {
            decision_task: resp.decision_task.map(Into::into),
        }
    }
}

// ============================================================================
// Respond Decision Task Failed
// ============================================================================

impl From<api::RespondDecisionTaskFailedRequest> for pb::RespondDecisionTaskFailedRequest {
    fn from(req: api::RespondDecisionTaskFailedRequest) -> Self {
        pb::RespondDecisionTaskFailedRequest {
            task_token: req.task_token,
            // Encode by NAME, not by ordinal: the domain `DecisionTaskFailedCause` is
            // Thrift-shaped (no `Invalid = 0`, renamed variants) so a raw `as i32` cast
            // would shift/misname the cause on the wire (see #161).
            cause: decision_task_failed_cause_to_pb(Some(req.cause)),
            details: bytes_to_payload(req.details),
            identity: req.identity,
            binary_checksum: req.binary_checksum,
        }
    }
}

impl From<pb::RespondDecisionTaskFailedResponse> for api::RespondDecisionTaskFailedResponse {
    fn from(_: pb::RespondDecisionTaskFailedResponse) -> Self {
        api::RespondDecisionTaskFailedResponse {}
    }
}

// ============================================================================
// Decision Attribute Conversions
// ============================================================================

/// Convert API Decision to protobuf Decision
fn api_decision_to_pb(d: api_types::Decision) -> pb::Decision {
    use api_types::DecisionAttributes as ApiAttr;
    use pb::decision::Attributes as PbAttr;

    let attributes = d.attributes.map(|attr| match attr {
        ApiAttr::ScheduleActivityTaskDecisionAttributes(a) => {
            PbAttr::ScheduleActivityTaskDecisionAttributes(
                pb::ScheduleActivityTaskDecisionAttributes {
                    activity_id: a.activity_id,
                    activity_type: a.activity_type.map(Into::into),
                    task_list: a.task_list.map(Into::into),
                    input: bytes_to_payload(a.input),
                    schedule_to_close_timeout: seconds_to_duration(
                        a.schedule_to_close_timeout_seconds,
                    ),
                    schedule_to_start_timeout: seconds_to_duration(
                        a.schedule_to_start_timeout_seconds,
                    ),
                    start_to_close_timeout: seconds_to_duration(a.start_to_close_timeout_seconds),
                    heartbeat_timeout: seconds_to_duration(a.heartbeat_timeout_seconds),
                    retry_policy: a.retry_policy.map(Into::into),
                    header: a.header.map(api_header_to_pb),
                    request_local_dispatch: false, // Default
                    domain: String::new(),         // Not used
                },
            )
        }
        ApiAttr::StartTimerDecisionAttributes(a) => {
            PbAttr::StartTimerDecisionAttributes(pb::StartTimerDecisionAttributes {
                timer_id: a.timer_id,
                start_to_fire_timeout: Some(prost_types::Duration {
                    seconds: a.start_to_fire_timeout_seconds,
                    nanos: 0,
                }),
            })
        }
        ApiAttr::CompleteWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::CompleteWorkflowExecutionDecisionAttributes(
                pb::CompleteWorkflowExecutionDecisionAttributes {
                    result: bytes_to_payload(a.result),
                },
            )
        }
        ApiAttr::FailWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::FailWorkflowExecutionDecisionAttributes(
                pb::FailWorkflowExecutionDecisionAttributes {
                    failure: Some(pb::Failure {
                        reason: a.reason.unwrap_or_default(),
                        details: a.details.unwrap_or_default(),
                    }),
                },
            )
        }
        ApiAttr::RequestCancelActivityTaskDecisionAttributes(a) => {
            PbAttr::RequestCancelActivityTaskDecisionAttributes(
                pb::RequestCancelActivityTaskDecisionAttributes {
                    activity_id: a.activity_id,
                },
            )
        }
        ApiAttr::CancelTimerDecisionAttributes(a) => {
            PbAttr::CancelTimerDecisionAttributes(pb::CancelTimerDecisionAttributes {
                timer_id: a.timer_id,
            })
        }
        ApiAttr::CancelWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::CancelWorkflowExecutionDecisionAttributes(
                pb::CancelWorkflowExecutionDecisionAttributes {
                    details: bytes_to_payload(a.details),
                },
            )
        }
        ApiAttr::RequestCancelExternalWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::RequestCancelExternalWorkflowExecutionDecisionAttributes(
                pb::RequestCancelExternalWorkflowExecutionDecisionAttributes {
                    domain: a.domain,
                    workflow_execution: a.workflow_execution.map(Into::into),
                    control: a.control.map(|s| s.into_bytes()).unwrap_or_default(),
                    child_workflow_only: a.child_workflow_only,
                },
            )
        }
        ApiAttr::RecordMarkerDecisionAttributes(a) => {
            PbAttr::RecordMarkerDecisionAttributes(pb::RecordMarkerDecisionAttributes {
                marker_name: a.marker_name,
                details: bytes_to_payload(a.details),
                header: a.header.map(api_header_to_pb),
            })
        }
        ApiAttr::ContinueAsNewWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::ContinueAsNewWorkflowExecutionDecisionAttributes(
                pb::ContinueAsNewWorkflowExecutionDecisionAttributes {
                    workflow_type: a.workflow_type.map(Into::into),
                    task_list: a.task_list.map(Into::into),
                    input: bytes_to_payload(a.input),
                    execution_start_to_close_timeout: seconds_to_duration(
                        a.execution_start_to_close_timeout_seconds,
                    ),
                    task_start_to_close_timeout: seconds_to_duration(
                        a.task_start_to_close_timeout_seconds,
                    ),
                    backoff_start_interval: seconds_to_duration(
                        a.backoff_start_interval_in_seconds,
                    ),
                    retry_policy: a.retry_policy.map(Into::into),
                    initiator: continue_as_new_initiator_to_pb(a.initiator),
                    failure: a.failure_details.map(|details| pb::Failure {
                        reason: String::new(),
                        details,
                    }),
                    last_completion_result: bytes_to_payload(a.last_completion_result),
                    cron_schedule: a.cron_schedule.unwrap_or_default(),
                    header: a.header.map(api_header_to_pb),
                    memo: a.memo.map(api_memo_to_pb),
                    search_attributes: a.search_attributes.map(api_search_attributes_to_pb),
                    jitter_start: None,                    // Not in our API type
                    cron_overlap_policy: 0,                // Default
                    active_cluster_selection_policy: None, // Not in our API type
                },
            )
        }
        ApiAttr::StartChildWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::StartChildWorkflowExecutionDecisionAttributes(
                pb::StartChildWorkflowExecutionDecisionAttributes {
                    domain: a.domain,
                    workflow_id: a.workflow_id,
                    workflow_type: a.workflow_type.map(Into::into),
                    task_list: a.task_list.map(Into::into),
                    input: bytes_to_payload(a.input),
                    execution_start_to_close_timeout: seconds_to_duration(
                        a.execution_start_to_close_timeout_seconds,
                    ),
                    task_start_to_close_timeout: seconds_to_duration(
                        a.task_start_to_close_timeout_seconds,
                    ),
                    parent_close_policy: parent_close_policy_to_pb(a.parent_close_policy),
                    control: a.control.map(|s| s.into_bytes()).unwrap_or_default(),
                    workflow_id_reuse_policy: reuse_policy_to_pb(a.workflow_id_reuse_policy),
                    retry_policy: a.retry_policy.map(Into::into),
                    cron_schedule: a.cron_schedule.unwrap_or_default(),
                    header: a.header.map(api_header_to_pb),
                    memo: a.memo.map(api_memo_to_pb),
                    search_attributes: a.search_attributes.map(api_search_attributes_to_pb),
                    cron_overlap_policy: 0,                // Default
                    active_cluster_selection_policy: None, // Not in our API type
                },
            )
        }
        ApiAttr::SignalExternalWorkflowExecutionDecisionAttributes(a) => {
            PbAttr::SignalExternalWorkflowExecutionDecisionAttributes(
                pb::SignalExternalWorkflowExecutionDecisionAttributes {
                    domain: a.domain,
                    workflow_execution: a.workflow_execution.map(Into::into),
                    signal_name: a.signal_name,
                    input: bytes_to_payload(a.input),
                    control: a.control.map(|s| s.into_bytes()).unwrap_or_default(),
                    child_workflow_only: a.child_workflow_only,
                },
            )
        }
        ApiAttr::UpsertWorkflowSearchAttributesDecisionAttributes(a) => {
            PbAttr::UpsertWorkflowSearchAttributesDecisionAttributes(
                pb::UpsertWorkflowSearchAttributesDecisionAttributes {
                    search_attributes: a.search_attributes.map(api_search_attributes_to_pb),
                },
            )
        }
    });

    pb::Decision { attributes }
}

/// Convert API WorkflowQueryResult to protobuf WorkflowQueryResult.
///
/// The API [`api::QueryResultType`] enum (Thrift-style `Answered = 0, Failed = 1`)
/// does not share discriminants with the protobuf `QueryResultType`
/// (`Invalid = 0, Answered = 1, Failed = 2`), so map the variants explicitly
/// rather than casting the discriminant.
fn api_workflow_query_result_to_pb(qr: api::WorkflowQueryResult) -> pb::WorkflowQueryResult {
    let result_type = match qr.query_result_type {
        api::QueryResultType::Answered => pb::QueryResultType::Answered,
        api::QueryResultType::Failed => pb::QueryResultType::Failed,
    };
    pb::WorkflowQueryResult {
        result_type: result_type as i32,
        answer: bytes_to_payload(qr.answer),
        error_message: qr.error_message.unwrap_or_default(),
    }
}

// ============================================================================
// Respond Query Task Completed
// ============================================================================

impl From<api::RespondQueryTaskCompletedRequest> for pb::RespondQueryTaskCompletedRequest {
    fn from(req: api::RespondQueryTaskCompletedRequest) -> Self {
        pb::RespondQueryTaskCompletedRequest {
            task_token: req.task_token,
            result: req.result.map(api_workflow_query_result_to_pb),
            worker_version_info: None,
        }
    }
}

impl From<pb::RespondQueryTaskCompletedResponse> for api::RespondQueryTaskCompletedResponse {
    fn from(_: pb::RespondQueryTaskCompletedResponse) -> Self {
        api::RespondQueryTaskCompletedResponse {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression for issue #159: the child-workflow `StartChildWorkflowExecution`
    /// decision must encode `workflow_id_reuse_policy` and `parent_close_policy` to the
    /// correct WIRE discriminants (by name), not the shifted/scrambled values a raw
    /// `as i32` cast produced. This mirrors the top-level start-path fix.
    #[test]
    fn test_start_child_decision_encodes_policies_by_name() {
        let decision = api_types::Decision {
            decision_type: api_types::DecisionType::StartChildWorkflowExecution,
            attributes: Some(
                api_types::DecisionAttributes::StartChildWorkflowExecutionDecisionAttributes(
                    Box::new(api_types::StartChildWorkflowExecutionDecisionAttributes {
                        domain: "d".to_string(),
                        workflow_id: "child".to_string(),
                        workflow_type: None,
                        task_list: None,
                        input: None,
                        execution_start_to_close_timeout_seconds: None,
                        task_start_to_close_timeout_seconds: None,
                        parent_close_policy: Some(api_types::ParentClosePolicy::RequestCancel),
                        control: None,
                        decision_task_completed_event_id: 0,
                        workflow_id_reuse_policy: Some(
                            api_types::WorkflowIdReusePolicy::RejectDuplicate,
                        ),
                        retry_policy: None,
                        cron_schedule: None,
                        memo: None,
                        search_attributes: None,
                        header: None,
                    }),
                ),
            ),
        };

        let pb_decision = api_decision_to_pb(decision);
        let attrs = match pb_decision.attributes {
            Some(pb::decision::Attributes::StartChildWorkflowExecutionDecisionAttributes(a)) => a,
            other => panic!("unexpected attributes: {other:?}"),
        };

        // RejectDuplicate is wire discriminant 3 (domain ordinal is 2) — the raw cast
        // would have sent 2, i.e. AllowDuplicate, silently permitting duplicate starts.
        assert_eq!(
            attrs.workflow_id_reuse_policy,
            pb::WorkflowIdReusePolicy::RejectDuplicate as i32
        );
        // RequestCancel is wire discriminant 2 (domain ordinal is 1); the enums are
        // reordered, so a raw cast would have sent Abandon.
        assert_eq!(
            attrs.parent_close_policy,
            pb::ParentClosePolicy::RequestCancel as i32
        );
    }

    /// Regression for issue #159: the ContinueAsNew `initiator` must encode by name.
    #[test]
    fn test_continue_as_new_decision_encodes_initiator_by_name() {
        let decision = api_types::Decision {
            decision_type: api_types::DecisionType::ContinueAsNewWorkflowExecution,
            attributes: Some(
                api_types::DecisionAttributes::ContinueAsNewWorkflowExecutionDecisionAttributes(
                    Box::new(
                        api_types::ContinueAsNewWorkflowExecutionDecisionAttributes {
                            initiator: Some(api_types::ContinueAsNewInitiator::CronSchedule),
                            ..Default::default()
                        },
                    ),
                ),
            ),
        };

        let pb_decision = api_decision_to_pb(decision);
        let attrs = match pb_decision.attributes {
            Some(pb::decision::Attributes::ContinueAsNewWorkflowExecutionDecisionAttributes(a)) => {
                a
            }
            other => panic!("unexpected attributes: {other:?}"),
        };

        // CronSchedule is wire discriminant 3 (domain ordinal is 2).
        assert_eq!(
            attrs.initiator,
            pb::ContinueAsNewInitiator::CronSchedule as i32
        );
    }

    /// Issue #190: `ScheduleActivityTask` maps its fields through and pins the two
    /// intentional wire defaults the domain type does not model —
    /// `request_local_dispatch: false` (the client never opts into local
    /// dispatch) and an empty `domain` (activities always schedule in the
    /// workflow's own domain).
    #[test]
    fn test_schedule_activity_task_maps_fields_and_pins_defaults() {
        let decision = api_types::Decision {
            decision_type: api_types::DecisionType::ScheduleActivityTask,
            attributes: Some(
                api_types::DecisionAttributes::ScheduleActivityTaskDecisionAttributes(Box::new(
                    api_types::ScheduleActivityTaskDecisionAttributes {
                        activity_id: "act-1".to_string(),
                        activity_type: Some(api_types::ActivityType {
                            name: "MyActivity".to_string(),
                        }),
                        task_list: Some(api_types::TaskList {
                            name: "tl".to_string(),
                            kind: api_types::TaskListKind::Normal,
                        }),
                        input: Some(b"input".to_vec()),
                        schedule_to_close_timeout_seconds: Some(100),
                        schedule_to_start_timeout_seconds: Some(20),
                        start_to_close_timeout_seconds: Some(80),
                        heartbeat_timeout_seconds: Some(10),
                        retry_policy: None,
                        header: None,
                    },
                )),
            ),
        };

        let pb_decision = api_decision_to_pb(decision);
        let attrs = match pb_decision.attributes {
            Some(pb::decision::Attributes::ScheduleActivityTaskDecisionAttributes(a)) => a,
            other => panic!("unexpected attributes: {other:?}"),
        };

        assert_eq!(attrs.activity_id, "act-1");
        assert_eq!(attrs.activity_type.unwrap().name, "MyActivity");
        assert_eq!(attrs.task_list.unwrap().name, "tl");
        assert_eq!(attrs.input.unwrap().data, b"input");
        assert_eq!(attrs.schedule_to_close_timeout.unwrap().seconds, 100);
        assert_eq!(attrs.schedule_to_start_timeout.unwrap().seconds, 20);
        assert_eq!(attrs.start_to_close_timeout.unwrap().seconds, 80);
        assert_eq!(attrs.heartbeat_timeout.unwrap().seconds, 10);

        // The pinned intentional defaults.
        assert!(!attrs.request_local_dispatch);
        assert_eq!(attrs.domain, "");
    }
}
