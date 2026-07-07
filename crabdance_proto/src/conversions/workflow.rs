//! Conversions for workflow service requests and responses

use crate::generated as pb;
use crate::workflow_service as api;

use super::helpers::*;

// The domain→wire `WorkflowIdReusePolicy` mapping lives in `super::helpers` as
// `reuse_policy_to_pb` (imported via the glob above) so the top-level start, child-workflow,
// and history-decode paths all share the same by-name mapping. See that helper for why a
// raw `as i32` cast is wrong here.

// ============================================================================
// Start Workflow Execution
// ============================================================================

impl From<api::StartWorkflowExecutionRequest> for pb::StartWorkflowExecutionRequest {
    fn from(req: api::StartWorkflowExecutionRequest) -> Self {
        pb::StartWorkflowExecutionRequest {
            domain: req.domain,
            workflow_id: req.workflow_id,
            workflow_type: req.workflow_type.map(Into::into),
            task_list: req.task_list.map(Into::into),
            input: bytes_to_payload(req.input),
            execution_start_to_close_timeout: seconds_to_duration(
                req.execution_start_to_close_timeout_seconds,
            ),
            task_start_to_close_timeout: seconds_to_duration(
                req.task_start_to_close_timeout_seconds,
            ),
            identity: req.identity,
            request_id: req.request_id,
            workflow_id_reuse_policy: reuse_policy_to_pb(req.workflow_id_reuse_policy),
            retry_policy: req.retry_policy.map(Into::into),
            cron_schedule: req.cron_schedule.unwrap_or_default(),
            memo: req.memo.map(api_memo_to_pb),
            search_attributes: req.search_attributes.map(api_search_attributes_to_pb),
            header: req.header.map(api_header_to_pb),
            delay_start: seconds_to_duration(req.delay_start_seconds),
            jitter_start: seconds_to_duration(req.jitter_start_seconds),
            first_run_at: None, // Advanced cron scheduling feature - not exposed in API
            cron_overlap_policy: 0, // Advanced cron scheduling feature - not exposed in API
            active_cluster_selection_policy: None, // Multi-cluster feature - not exposed in API
        }
    }
}

impl From<pb::StartWorkflowExecutionResponse> for api::StartWorkflowExecutionResponse {
    fn from(resp: pb::StartWorkflowExecutionResponse) -> Self {
        api::StartWorkflowExecutionResponse {
            run_id: resp.run_id,
        }
    }
}

// ============================================================================
// Signal Workflow Execution
// ============================================================================

impl From<api::SignalWorkflowExecutionRequest> for pb::SignalWorkflowExecutionRequest {
    fn from(req: api::SignalWorkflowExecutionRequest) -> Self {
        pb::SignalWorkflowExecutionRequest {
            domain: req.domain,
            workflow_execution: req.workflow_execution.map(Into::into),
            identity: req.identity,
            request_id: req.request_id,
            signal_name: req.signal_name,
            signal_input: bytes_to_payload(req.input),
            control: req.control.map(|s| s.into_bytes()).unwrap_or_default(),
        }
    }
}

impl From<pb::SignalWorkflowExecutionResponse> for api::SignalWorkflowExecutionResponse {
    fn from(_: pb::SignalWorkflowExecutionResponse) -> Self {
        api::SignalWorkflowExecutionResponse {}
    }
}

// ============================================================================
// Signal With Start Workflow Execution
// ============================================================================

impl From<api::SignalWithStartWorkflowExecutionRequest>
    for pb::SignalWithStartWorkflowExecutionRequest
{
    fn from(req: api::SignalWithStartWorkflowExecutionRequest) -> Self {
        // Build the embedded start_request
        let start_request = pb::StartWorkflowExecutionRequest {
            domain: req.domain,
            workflow_id: req.workflow_id,
            workflow_type: req.workflow_type.map(Into::into),
            task_list: req.task_list.map(Into::into),
            input: bytes_to_payload(req.input),
            execution_start_to_close_timeout: seconds_to_duration(
                req.execution_start_to_close_timeout_seconds,
            ),
            task_start_to_close_timeout: seconds_to_duration(
                req.task_start_to_close_timeout_seconds,
            ),
            identity: req.identity,
            request_id: req.request_id,
            workflow_id_reuse_policy: reuse_policy_to_pb(req.workflow_id_reuse_policy),
            retry_policy: req.retry_policy.map(Into::into),
            cron_schedule: req.cron_schedule.unwrap_or_default(),
            memo: req.memo.map(api_memo_to_pb),
            search_attributes: req.search_attributes.map(api_search_attributes_to_pb),
            header: req.header.map(api_header_to_pb),
            delay_start: seconds_to_duration(req.delay_start_seconds),
            jitter_start: seconds_to_duration(req.jitter_start_seconds),
            // first_run_at / cron_overlap_policy / active_cluster_selection_policy are
            // applied onto the embedded start_request via `StartWorkflowExtensions` at the
            // gRPC layer (see `signal_with_start_workflow_execution_with_extensions`), matching
            // the plain-start path. Leave them unset here.
            first_run_at: None,
            cron_overlap_policy: 0,
            active_cluster_selection_policy: None,
        };

        pb::SignalWithStartWorkflowExecutionRequest {
            start_request: Some(start_request),
            signal_name: req.signal_name,
            signal_input: bytes_to_payload(req.signal_input),
            control: Vec::new(), // Not in our API type
        }
    }
}

impl From<pb::SignalWithStartWorkflowExecutionResponse> for api::StartWorkflowExecutionResponse {
    fn from(resp: pb::SignalWithStartWorkflowExecutionResponse) -> Self {
        api::StartWorkflowExecutionResponse {
            run_id: resp.run_id,
        }
    }
}

// ============================================================================
// Cancel Workflow Execution
// ============================================================================

impl From<api::RequestCancelWorkflowExecutionRequest>
    for pb::RequestCancelWorkflowExecutionRequest
{
    fn from(req: api::RequestCancelWorkflowExecutionRequest) -> Self {
        pb::RequestCancelWorkflowExecutionRequest {
            domain: req.domain,
            workflow_execution: req.workflow_execution.map(Into::into),
            identity: req.identity,
            request_id: req.request_id,
            cause: req.cause.unwrap_or_default(),
            first_execution_run_id: req.first_execution_run_id.unwrap_or_default(),
        }
    }
}

impl From<pb::RequestCancelWorkflowExecutionResponse>
    for api::RequestCancelWorkflowExecutionResponse
{
    fn from(_: pb::RequestCancelWorkflowExecutionResponse) -> Self {
        api::RequestCancelWorkflowExecutionResponse {}
    }
}

// ============================================================================
// Terminate Workflow Execution
// ============================================================================

impl From<api::TerminateWorkflowExecutionRequest> for pb::TerminateWorkflowExecutionRequest {
    fn from(req: api::TerminateWorkflowExecutionRequest) -> Self {
        pb::TerminateWorkflowExecutionRequest {
            domain: req.domain,
            workflow_execution: req.workflow_execution.map(Into::into),
            reason: req.reason.unwrap_or_default(),
            details: bytes_to_payload(req.details),
            identity: req.identity,
            first_execution_run_id: req.first_execution_run_id.unwrap_or_default(),
        }
    }
}

impl From<pb::TerminateWorkflowExecutionResponse> for api::TerminateWorkflowExecutionResponse {
    fn from(_: pb::TerminateWorkflowExecutionResponse) -> Self {
        api::TerminateWorkflowExecutionResponse {}
    }
}

// ============================================================================
// Query Workflow
// ============================================================================

impl From<api::WorkflowQuery> for pb::WorkflowQuery {
    fn from(q: api::WorkflowQuery) -> Self {
        pb::WorkflowQuery {
            query_type: q.query_type,
            query_args: bytes_to_payload(q.query_args),
        }
    }
}

impl From<api::QueryWorkflowRequest> for pb::QueryWorkflowRequest {
    fn from(req: api::QueryWorkflowRequest) -> Self {
        pb::QueryWorkflowRequest {
            domain: req.domain,
            workflow_execution: req.execution.map(Into::into),
            query: req.query.map(Into::into),
            query_reject_condition: query_reject_condition_to_pb(req.query_reject_condition),
            query_consistency_level: query_consistency_level_to_pb(req.query_consistency_level),
        }
    }
}

impl From<pb::QueryWorkflowResponse> for api::QueryWorkflowResponse {
    fn from(resp: pb::QueryWorkflowResponse) -> Self {
        api::QueryWorkflowResponse {
            query_result: payload_to_bytes(resp.query_result),
            query_rejected: resp.query_rejected.map(|qr| api::QueryRejected {
                close_status: close_status_from_pb(qr.close_status),
            }),
        }
    }
}

/// Convert protobuf WorkflowQuery to API WorkflowQuery
pub(super) fn pb_workflow_query_to_api(q: pb::WorkflowQuery) -> api::WorkflowQuery {
    api::WorkflowQuery {
        query_type: q.query_type,
        query_args: payload_to_bytes(q.query_args),
    }
}

// ============================================================================
// Get Workflow Execution History
// ============================================================================

impl From<api::GetWorkflowExecutionHistoryRequest> for pb::GetWorkflowExecutionHistoryRequest {
    fn from(req: api::GetWorkflowExecutionHistoryRequest) -> Self {
        pb::GetWorkflowExecutionHistoryRequest {
            domain: req.domain,
            workflow_execution: req.execution.map(Into::into),
            page_size: req.page_size,
            next_page_token: req.next_page_token.unwrap_or_default(),
            wait_for_new_event: req.wait_for_new_event,
            history_event_filter_type: history_event_filter_type_to_pb(
                req.history_event_filter_type,
            ),
            skip_archival: req.skip_archival,
            query_consistency_level: query_consistency_level_to_pb(req.query_consistency_level),
        }
    }
}

impl From<pb::GetWorkflowExecutionHistoryResponse> for api::GetWorkflowExecutionHistoryResponse {
    fn from(resp: pb::GetWorkflowExecutionHistoryResponse) -> Self {
        api::GetWorkflowExecutionHistoryResponse {
            history: resp.history.map(super::history::pb_history_to_api),
            next_page_token: Some(resp.next_page_token),
            archived: resp.archived,
        }
    }
}

// ============================================================================
// Describe Workflow Execution
// ============================================================================

impl From<api::DescribeWorkflowExecutionRequest> for pb::DescribeWorkflowExecutionRequest {
    fn from(req: api::DescribeWorkflowExecutionRequest) -> Self {
        pb::DescribeWorkflowExecutionRequest {
            domain: req.domain,
            workflow_execution: req.execution.map(Into::into),
            query_consistency_level: query_consistency_level_to_pb(req.query_consistency_level),
        }
    }
}

impl From<pb::DescribeWorkflowExecutionResponse> for api::DescribeWorkflowExecutionResponse {
    fn from(resp: pb::DescribeWorkflowExecutionResponse) -> Self {
        api::DescribeWorkflowExecutionResponse {
            execution_configuration: resp
                .execution_configuration
                .map(pb_workflow_execution_config_to_api),
            workflow_execution_info: resp
                .workflow_execution_info
                .map(pb_workflow_execution_info_to_api),
            pending_children: resp
                .pending_children
                .into_iter()
                .map(pb_pending_child_to_api)
                .collect(),
            pending_decision: resp.pending_decision.map(pb_pending_decision_to_api),
            pending_activities: resp
                .pending_activities
                .into_iter()
                .map(pb_pending_activity_to_api)
                .collect(),
        }
    }
}

// Helper conversions for DescribeWorkflowExecutionResponse
fn pb_workflow_execution_config_to_api(
    cfg: pb::WorkflowExecutionConfiguration,
) -> api::WorkflowExecutionConfiguration {
    api::WorkflowExecutionConfiguration {
        task_list: cfg.task_list.map(Into::into),
        execution_start_to_close_timeout_seconds: duration_to_seconds(
            cfg.execution_start_to_close_timeout,
        )
        .unwrap_or(0),
        task_start_to_close_timeout_seconds: duration_to_seconds(cfg.task_start_to_close_timeout)
            .unwrap_or(0),
    }
}

// Helper function to convert protobuf WorkflowExecutionInfo to API type
// Made public(super) so it can be used by visibility module
pub(super) fn pb_workflow_execution_info_to_api(
    info: pb::WorkflowExecutionInfo,
) -> api::WorkflowExecutionInfo {
    api::WorkflowExecutionInfo {
        execution: info.workflow_execution.map(Into::into),
        workflow_type: info.r#type.map(Into::into),
        start_time: info.start_time.and_then(timestamp_to_nanos),
        close_time: info.close_time.and_then(timestamp_to_nanos),
        close_status: close_status_from_pb(info.close_status),
        history_length: info.history_length,
        parent_domain_id: info
            .parent_execution_info
            .as_ref()
            .map(|p| p.domain_name.clone()),
        parent_execution: info
            .parent_execution_info
            .and_then(|p| p.workflow_execution)
            .map(Into::into),
        execution_time: info.execution_time.and_then(timestamp_to_nanos),
        memo: info.memo.map(pb_memo_to_api),
        search_attributes: info.search_attributes.map(pb_search_attributes_to_api),
        auto_reset_points: info.auto_reset_points.map(Into::into),
        task_list: info.task_list,
    }
}

fn pb_pending_child_to_api(child: pb::PendingChildExecutionInfo) -> api::PendingChildExecutionInfo {
    let (workflow_id, run_id) = child
        .workflow_execution
        .map(|we| (we.workflow_id, we.run_id))
        .unwrap_or_default();

    api::PendingChildExecutionInfo {
        workflow_id,
        run_id,
        workflow_type_name: child.workflow_type_name,
        initiated_id: child.initiated_id,
    }
}

fn pb_pending_decision_to_api(dec: pb::PendingDecisionInfo) -> api::PendingDecisionInfo {
    api::PendingDecisionInfo {
        state: pending_decision_state_from_pb(dec.state),
        scheduled_timestamp: dec.scheduled_time.and_then(timestamp_to_nanos),
        started_timestamp: dec.started_time.and_then(timestamp_to_nanos),
        attempt: dec.attempt,
        original_scheduled_timestamp: dec.original_scheduled_time.and_then(timestamp_to_nanos),
    }
}

fn pb_pending_activity_to_api(act: pb::PendingActivityInfo) -> api::PendingActivityInfo {
    api::PendingActivityInfo {
        activity_id: act.activity_id,
        activity_type: act.activity_type.map(Into::into),
        state: pending_activity_state_from_pb(act.state),
        scheduled_timestamp: act.scheduled_time.and_then(timestamp_to_nanos),
        last_started_timestamp: act.last_started_time.and_then(timestamp_to_nanos),
        last_heartbeat_timestamp: act.last_heartbeat_time.and_then(timestamp_to_nanos),
        attempt: act.attempt,
        maximum_attempts: act.maximum_attempts,
        scheduled_timestamp_of_this_attempt: None, // Not available in protobuf
        heartbeat_details: payload_to_bytes(act.heartbeat_details),
    }
}

// ============================================================================
// List Workflow Executions
// ============================================================================

impl From<api::ListOpenWorkflowExecutionsRequest> for pb::ListOpenWorkflowExecutionsRequest {
    fn from(req: api::ListOpenWorkflowExecutionsRequest) -> Self {
        let filters = if let Some(exec_filter) = req.execution_filter {
            Some(
                pb::list_open_workflow_executions_request::Filters::ExecutionFilter(
                    pb::WorkflowExecutionFilter {
                        workflow_id: exec_filter.workflow_id,
                        run_id: String::new(),
                    },
                ),
            )
        } else if let Some(type_filter) = req.type_filter {
            Some(
                pb::list_open_workflow_executions_request::Filters::TypeFilter(
                    pb::WorkflowTypeFilter {
                        name: type_filter.name,
                    },
                ),
            )
        } else {
            None
        };

        pb::ListOpenWorkflowExecutionsRequest {
            domain: req.domain,
            page_size: req.maximum_page_size,
            next_page_token: req.next_page_token.unwrap_or_default(),
            start_time_filter: req.start_time_filter.map(|f| pb::StartTimeFilter {
                earliest_time: f.earliest_time.and_then(nanos_to_timestamp),
                latest_time: f.latest_time.and_then(nanos_to_timestamp),
            }),
            filters,
        }
    }
}

impl From<pb::ListOpenWorkflowExecutionsResponse> for api::ListOpenWorkflowExecutionsResponse {
    fn from(resp: pb::ListOpenWorkflowExecutionsResponse) -> Self {
        api::ListOpenWorkflowExecutionsResponse {
            executions: resp
                .executions
                .into_iter()
                .map(pb_workflow_execution_info_to_api)
                .collect(),
            next_page_token: if resp.next_page_token.is_empty() {
                None
            } else {
                Some(resp.next_page_token)
            },
        }
    }
}

impl From<api::ListClosedWorkflowExecutionsRequest> for pb::ListClosedWorkflowExecutionsRequest {
    fn from(req: api::ListClosedWorkflowExecutionsRequest) -> Self {
        let filters = if let Some(exec_filter) = req.execution_filter {
            Some(
                pb::list_closed_workflow_executions_request::Filters::ExecutionFilter(
                    pb::WorkflowExecutionFilter {
                        workflow_id: exec_filter.workflow_id,
                        run_id: String::new(),
                    },
                ),
            )
        } else if let Some(type_filter) = req.type_filter {
            Some(
                pb::list_closed_workflow_executions_request::Filters::TypeFilter(
                    pb::WorkflowTypeFilter {
                        name: type_filter.name,
                    },
                ),
            )
        } else {
            req.status_filter.map(|status_filter| {
                pb::list_closed_workflow_executions_request::Filters::StatusFilter(
                    pb::StatusFilter {
                        status: close_status_to_pb(Some(status_filter)),
                    },
                )
            })
        };

        pb::ListClosedWorkflowExecutionsRequest {
            domain: req.domain,
            page_size: req.maximum_page_size,
            next_page_token: req.next_page_token.unwrap_or_default(),
            start_time_filter: req.start_time_filter.map(|f| pb::StartTimeFilter {
                earliest_time: f.earliest_time.and_then(nanos_to_timestamp),
                latest_time: f.latest_time.and_then(nanos_to_timestamp),
            }),
            filters,
        }
    }
}

impl From<pb::ListClosedWorkflowExecutionsResponse> for api::ListClosedWorkflowExecutionsResponse {
    fn from(resp: pb::ListClosedWorkflowExecutionsResponse) -> Self {
        api::ListClosedWorkflowExecutionsResponse {
            executions: resp
                .executions
                .into_iter()
                .map(pb_workflow_execution_info_to_api)
                .collect(),
            next_page_token: if resp.next_page_token.is_empty() {
                None
            } else {
                Some(resp.next_page_token)
            },
        }
    }
}

impl From<pb::ResetPoints> for api::ResetPoints {
    fn from(rp: pb::ResetPoints) -> Self {
        api::ResetPoints {
            points: rp.points.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<pb::ResetPointInfo> for api::ResetPointInfo {
    fn from(info: pb::ResetPointInfo) -> Self {
        api::ResetPointInfo {
            binary_checksum: info.binary_checksum,
            run_id: info.run_id,
            first_decision_completed_id: info.first_decision_completed_id,
            created_time_nano: info.created_time.and_then(timestamp_to_nanos).unwrap_or(0),
            expiring_time_nano: info.expiring_time.and_then(timestamp_to_nanos).unwrap_or(0),
            resettable: info.resettable,
        }
    }
}

// ============================================================================
// Reset Workflow Execution
// ============================================================================

impl From<api::ResetWorkflowExecutionRequest> for pb::ResetWorkflowExecutionRequest {
    fn from(req: api::ResetWorkflowExecutionRequest) -> Self {
        pb::ResetWorkflowExecutionRequest {
            domain: req.domain,
            workflow_execution: req.workflow_execution.map(Into::into),
            reason: req.reason,
            decision_finish_event_id: req.decision_finish_event_id,
            request_id: req.request_id.unwrap_or_default(),
            skip_signal_reapply: req.skip_signal_reapply,
        }
    }
}

impl From<pb::ResetWorkflowExecutionResponse> for api::ResetWorkflowExecutionResponse {
    fn from(resp: pb::ResetWorkflowExecutionResponse) -> Self {
        api::ResetWorkflowExecutionResponse {
            run_id: resp.run_id,
        }
    }
}

// ============================================================================
// Describe Task List
// ============================================================================

impl From<api::DescribeTaskListRequest> for pb::DescribeTaskListRequest {
    fn from(req: api::DescribeTaskListRequest) -> Self {
        pb::DescribeTaskListRequest {
            domain: req.domain,
            task_list: req.task_list.map(Into::into),
            task_list_type: task_list_type_to_pb(Some(req.task_list_type)),
            include_task_list_status: req.include_task_list_status,
        }
    }
}

impl From<pb::DescribeTaskListResponse> for api::DescribeTaskListResponse {
    fn from(resp: pb::DescribeTaskListResponse) -> Self {
        api::DescribeTaskListResponse {
            pollers: resp.pollers.into_iter().map(Into::into).collect(),
            task_list_status: resp.task_list_status.map(Into::into),
        }
    }
}

impl From<pb::PollerInfo> for api::PollerInfo {
    fn from(info: pb::PollerInfo) -> Self {
        api::PollerInfo {
            identity: info.identity,
            last_access_time: info.last_access_time.and_then(timestamp_to_nanos),
            rate_per_second: info.rate_per_second,
        }
    }
}

impl From<pb::TaskListStatus> for api::TaskListStatus {
    fn from(status: pb::TaskListStatus) -> Self {
        api::TaskListStatus {
            backlog_count_hint: status.backlog_count_hint,
            read_level: status.read_level,
            ack_level: status.ack_level,
            rate_per_second: status.rate_per_second,
            task_id_block: status.task_id_block.map(Into::into),
        }
    }
}

impl From<pb::TaskIdBlock> for api::TaskIdBlock {
    fn from(block: pb::TaskIdBlock) -> Self {
        api::TaskIdBlock {
            start_id: block.start_id,
            end_id: block.end_id,
        }
    }
}

// ============================================================================
// Refresh Workflow Tasks
// ============================================================================

impl From<api::RefreshWorkflowTasksRequest> for pb::RefreshWorkflowTasksRequest {
    fn from(req: api::RefreshWorkflowTasksRequest) -> Self {
        pb::RefreshWorkflowTasksRequest {
            domain: req.domain,
            workflow_execution: req.execution.map(Into::into),
        }
    }
}

impl From<pb::RefreshWorkflowTasksResponse> for api::RefreshWorkflowTasksResponse {
    fn from(_: pb::RefreshWorkflowTasksResponse) -> Self {
        api::RefreshWorkflowTasksResponse {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn base_list_open_request() -> api::ListOpenWorkflowExecutionsRequest {
        api::ListOpenWorkflowExecutionsRequest {
            domain: "d".to_string(),
            maximum_page_size: 10,
            next_page_token: None,
            start_time_filter: None,
            execution_filter: None,
            type_filter: None,
            status_filter: None,
        }
    }

    /// Issue #190: the `ListOpen` filters oneof selects the execution filter when
    /// present.
    #[test]
    fn test_list_open_execution_filter_branch() {
        let req = api::ListOpenWorkflowExecutionsRequest {
            execution_filter: Some(api::WorkflowExecutionFilter {
                workflow_id: "wf-1".to_string(),
            }),
            ..base_list_open_request()
        };
        let pb: pb::ListOpenWorkflowExecutionsRequest = req.into();
        match pb.filters {
            Some(pb::list_open_workflow_executions_request::Filters::ExecutionFilter(f)) => {
                assert_eq!(f.workflow_id, "wf-1");
            }
            other => panic!("expected ExecutionFilter, got {other:?}"),
        }
    }

    #[test]
    fn test_list_open_type_filter_branch() {
        let req = api::ListOpenWorkflowExecutionsRequest {
            type_filter: Some(api::WorkflowTypeFilter {
                name: "MyType".to_string(),
            }),
            ..base_list_open_request()
        };
        let pb: pb::ListOpenWorkflowExecutionsRequest = req.into();
        match pb.filters {
            Some(pb::list_open_workflow_executions_request::Filters::TypeFilter(f)) => {
                assert_eq!(f.name, "MyType");
            }
            other => panic!("expected TypeFilter, got {other:?}"),
        }
    }

    #[test]
    fn test_list_open_no_filter_is_none() {
        let pb: pb::ListOpenWorkflowExecutionsRequest = base_list_open_request().into();
        assert!(pb.filters.is_none());
    }

    /// The oneof is mutually exclusive and the conversion checks the execution
    /// filter first: when both are set, the execution filter wins and the type
    /// filter is silently dropped. Pin that precedence.
    #[test]
    fn test_list_open_both_filters_execution_wins() {
        let req = api::ListOpenWorkflowExecutionsRequest {
            execution_filter: Some(api::WorkflowExecutionFilter {
                workflow_id: "wf-1".to_string(),
            }),
            type_filter: Some(api::WorkflowTypeFilter {
                name: "MyType".to_string(),
            }),
            ..base_list_open_request()
        };
        let pb: pb::ListOpenWorkflowExecutionsRequest = req.into();
        assert!(matches!(
            pb.filters,
            Some(pb::list_open_workflow_executions_request::Filters::ExecutionFilter(_))
        ));
    }

    fn base_list_closed_request() -> api::ListClosedWorkflowExecutionsRequest {
        api::ListClosedWorkflowExecutionsRequest {
            domain: "d".to_string(),
            maximum_page_size: 10,
            next_page_token: None,
            start_time_filter: None,
            execution_filter: None,
            type_filter: None,
            status_filter: None,
        }
    }

    /// `ListClosed` adds a third `StatusFilter` branch, reached only when neither
    /// execution nor type filter is set.
    #[test]
    fn test_list_closed_status_filter_branch() {
        let req = api::ListClosedWorkflowExecutionsRequest {
            status_filter: Some(api::WorkflowExecutionCloseStatus::Completed),
            ..base_list_closed_request()
        };
        let pb: pb::ListClosedWorkflowExecutionsRequest = req.into();
        match pb.filters {
            Some(pb::list_closed_workflow_executions_request::Filters::StatusFilter(f)) => {
                // Completed is wire discriminant 1 (see close_status_to_pb).
                assert_eq!(f.status, pb::WorkflowExecutionCloseStatus::Completed as i32);
            }
            other => panic!("expected StatusFilter, got {other:?}"),
        }
    }

    /// With both an execution filter and a status filter set, the execution
    /// filter wins (checked first) and the status filter is dropped.
    #[test]
    fn test_list_closed_execution_beats_status() {
        let req = api::ListClosedWorkflowExecutionsRequest {
            execution_filter: Some(api::WorkflowExecutionFilter {
                workflow_id: "wf-1".to_string(),
            }),
            status_filter: Some(api::WorkflowExecutionCloseStatus::Completed),
            ..base_list_closed_request()
        };
        let pb: pb::ListClosedWorkflowExecutionsRequest = req.into();
        assert!(matches!(
            pb.filters,
            Some(pb::list_closed_workflow_executions_request::Filters::ExecutionFilter(_))
        ));
    }

    /// Issue #190: a fully-populated `pb::WorkflowExecutionInfo` maps every field
    /// through `pb_workflow_execution_info_to_api` (only ever exercised live
    /// otherwise). Note `parent_domain_id` is sourced from the parent's
    /// `domain_name`, and `parent_execution` from the parent's nested execution.
    #[test]
    fn test_pb_workflow_execution_info_full_mapping() {
        let info = pb::WorkflowExecutionInfo {
            workflow_execution: Some(pb::WorkflowExecution {
                workflow_id: "wf-1".to_string(),
                run_id: "run-1".to_string(),
            }),
            r#type: Some(pb::WorkflowType {
                name: "MyType".to_string(),
            }),
            start_time: Some(prost_types::Timestamp {
                seconds: 100,
                nanos: 0,
            }),
            close_time: Some(prost_types::Timestamp {
                seconds: 200,
                nanos: 0,
            }),
            close_status: pb::WorkflowExecutionCloseStatus::Completed as i32,
            history_length: 42,
            parent_execution_info: Some(pb::ParentExecutionInfo {
                domain_id: "parent-domain-id".to_string(),
                domain_name: "parent-domain".to_string(),
                workflow_execution: Some(pb::WorkflowExecution {
                    workflow_id: "parent-wf".to_string(),
                    run_id: "parent-run".to_string(),
                }),
                initiated_id: 7,
            }),
            execution_time: Some(prost_types::Timestamp {
                seconds: 150,
                nanos: 0,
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
            auto_reset_points: Some(pb::ResetPoints {
                points: vec![pb::ResetPointInfo {
                    binary_checksum: "abc".to_string(),
                    run_id: "run-1".to_string(),
                    first_decision_completed_id: 3,
                    created_time: None,
                    expiring_time: None,
                    resettable: true,
                }],
            }),
            task_list: "tl".to_string(),
            ..Default::default()
        };

        let api = pb_workflow_execution_info_to_api(info);

        let exec = api.execution.unwrap();
        assert_eq!(exec.workflow_id, "wf-1");
        assert_eq!(exec.run_id, "run-1");
        assert_eq!(api.workflow_type.unwrap().name, "MyType");
        assert_eq!(api.start_time, Some(100_000_000_000));
        assert_eq!(api.close_time, Some(200_000_000_000));
        assert_eq!(
            api.close_status,
            Some(api::WorkflowExecutionCloseStatus::Completed)
        );
        assert_eq!(api.history_length, 42);
        assert_eq!(api.parent_domain_id, Some("parent-domain".to_string()));
        let parent = api.parent_execution.unwrap();
        assert_eq!(parent.workflow_id, "parent-wf");
        assert_eq!(parent.run_id, "parent-run");
        assert_eq!(api.execution_time, Some(150_000_000_000));
        assert_eq!(
            api.memo.unwrap().fields.get("memo-key"),
            Some(&b"memo-val".to_vec())
        );
        assert_eq!(
            api.search_attributes.unwrap().indexed_fields.get("sa-key"),
            Some(&b"sa-val".to_vec())
        );
        let points = api.auto_reset_points.unwrap().points;
        assert_eq!(points.len(), 1);
        assert_eq!(points[0].binary_checksum, "abc");
        assert_eq!(api.task_list, "tl");
    }
}
