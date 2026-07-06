//! Helper functions for common conversion operations

use crate::generated as pb;
// The crate root re-exports both `shared::*` and `workflow_service::*`, so aliasing it as
// `api_types` lets the enum-conversion helpers below reach domain enums from either module
// (e.g. `WorkflowIdReusePolicy` lives in `shared`, `ArchivalStatus` in `workflow_service`).
use crate as api_types;

// ============================================================================
// Duration and Timestamp Conversions
// ============================================================================

/// Convert seconds (i32) to prost Duration
pub(super) fn seconds_to_duration(seconds: Option<i32>) -> Option<prost_types::Duration> {
    seconds.map(|s| prost_types::Duration {
        seconds: s as i64,
        nanos: 0,
    })
}

/// Convert prost Duration to seconds (i32)
pub(super) fn duration_to_seconds(duration: Option<prost_types::Duration>) -> Option<i32> {
    duration.map(|d| d.seconds as i32)
}

/// Convert protobuf Timestamp to nanoseconds
pub(super) fn timestamp_to_nanos(ts: prost_types::Timestamp) -> Option<i64> {
    Some(ts.seconds * 1_000_000_000 + ts.nanos as i64)
}

/// Convert nanoseconds to protobuf Timestamp
pub(super) fn nanos_to_timestamp(nanos: i64) -> Option<prost_types::Timestamp> {
    Some(prost_types::Timestamp {
        seconds: nanos / 1_000_000_000,
        nanos: (nanos % 1_000_000_000) as i32,
    })
}

// ============================================================================
// Payload Conversions
// ============================================================================

/// Convert Vec<u8> payload to protobuf Payload
pub(super) fn bytes_to_payload(data: Option<Vec<u8>>) -> Option<pb::Payload> {
    data.map(|d| pb::Payload { data: d })
}

/// Convert protobuf Payload to Vec<u8>
pub(super) fn payload_to_bytes(payload: Option<pb::Payload>) -> Option<Vec<u8>> {
    payload.map(|p| p.data)
}

// ============================================================================
// Complex Field Conversions
// ============================================================================

/// Convert API Memo type to protobuf Memo
pub(super) fn api_memo_to_pb(memo: api_types::Memo) -> pb::Memo {
    pb::Memo {
        fields: memo
            .fields
            .into_iter()
            .map(|(k, v)| (k, pb::Payload { data: v }))
            .collect(),
    }
}

/// Convert protobuf Memo to API Memo
pub(super) fn pb_memo_to_api(memo: pb::Memo) -> api_types::Memo {
    api_types::Memo {
        fields: memo.fields.into_iter().map(|(k, v)| (k, v.data)).collect(),
    }
}

/// Convert API SearchAttributes to protobuf SearchAttributes
pub(super) fn api_search_attributes_to_pb(sa: api_types::SearchAttributes) -> pb::SearchAttributes {
    pb::SearchAttributes {
        indexed_fields: sa
            .indexed_fields
            .into_iter()
            .map(|(k, v)| (k, pb::Payload { data: v }))
            .collect(),
    }
}

/// Convert protobuf SearchAttributes to API SearchAttributes
pub(super) fn pb_search_attributes_to_api(sa: pb::SearchAttributes) -> api_types::SearchAttributes {
    api_types::SearchAttributes {
        indexed_fields: sa
            .indexed_fields
            .into_iter()
            .map(|(k, v)| (k, v.data))
            .collect(),
    }
}

/// Convert API Header to protobuf Header
pub(super) fn api_header_to_pb(header: api_types::Header) -> pb::Header {
    pb::Header {
        fields: header
            .fields
            .into_iter()
            .map(|(k, v)| (k, pb::Payload { data: v }))
            .collect(),
    }
}

/// Convert protobuf Header to API Header
pub(super) fn pb_header_to_api(h: pb::Header) -> api_types::Header {
    api_types::Header {
        fields: h.fields.into_iter().map(|(k, v)| (k, v.data)).collect(),
    }
}

/// Extract details from protobuf Failure type
pub(super) fn failure_to_details(failure: Option<pb::Failure>) -> Option<Vec<u8>> {
    failure.and_then(|f| {
        if f.details.is_empty() {
            None
        } else {
            Some(f.details)
        }
    })
}

// ============================================================================
// Enum Discriminant Conversions
// ============================================================================
//
// The domain enums (`crate::shared`, `crate::workflow_service`) and the generated wire
// enums (`crate::generated`) use DIFFERENT numbering. Every wire enum carries an extra
// `Invalid = 0` variant that the domain enums omit, so at minimum every variant is
// shifted by one; for `ParentClosePolicy` the variants are also *reordered*, so a raw
// `as i32` cast does not merely shift but scrambles the value. Casting a domain enum
// straight to `i32` therefore silently reinterprets it on the wire (this is how
// `RejectDuplicate` once went out as `AllowDuplicate`, silently allowing duplicate
// starts — see issue #159).
//
// The `wire_enum_conv!` macro below generates a `*_to_pb` / `*_from_pb` pair for each
// affected enum that maps by NAME in both directions. Mapping by name (rather than by
// ordinal) means the wire value the server sees round-trips back to the same domain
// variant, and stays correct even if a future variant is inserted. Domain variants with
// no wire counterpart encode to the wire `Invalid` sentinel; the `Invalid` sentinel and
// any unknown wire value decode to `None`.
//
// NOTE: `DecisionTaskFailedCause` (below) is Thrift-shaped in the domain — beyond the
// usual extra `Invalid = 0` shift, several variants are *renamed* between the domain and
// wire enums (e.g. domain `BadContinueAsNewWorkflowExecutionAttributes` ↔ wire
// `BadContinueAsNewAttributes`, domain `ResetStickyTasklist` ↔ wire `ResetStickyTaskList`)
// and each side carries variants with no counterpart on the other. Because
// `wire_enum_conv!` maps each `Domain::Variant => Wire::Variant` pair by hand, the renames
// are handled by simply listing the corresponding pair; domain-only variants are omitted
// and encode to the wire `Invalid` sentinel, and wire-only values decode to `None`. This
// closes the last raw `as i32` cast from issue #159 (tracked as #161).

/// Generate by-name `to_pb` (domain → wire `i32`) and `from_pb` (wire `i32` → domain)
/// conversions for an enum whose domain and wire representations differ only in variant
/// numbering (and, for reordered enums, ordering). List every `Domain::Variant =>
/// Wire::Variant` pair whose names correspond; domain-only variants are simply omitted
/// and fall through to the wire `Invalid` sentinel on encode.
macro_rules! wire_enum_conv {
    (
        domain: $domain:ty,
        wire: $wire:ty,
        invalid: $invalid:expr,
        to_pb: $to_pb:ident,
        from_pb: $from_pb:ident,
        $( $dvar:path => $wvar:path ),+ $(,)?
    ) => {
        #[allow(dead_code)]
        pub(super) fn $to_pb(value: Option<$domain>) -> i32 {
            let wire: $wire = match value {
                $( Some($dvar) => $wvar, )+
                _ => $invalid,
            };
            wire as i32
        }

        #[allow(dead_code)]
        pub(super) fn $from_pb(value: i32) -> Option<$domain> {
            match <$wire>::try_from(value) {
                $( Ok($wvar) => Some($dvar), )+
                _ => None,
            }
        }
    };
}

wire_enum_conv! {
    domain: api_types::WorkflowIdReusePolicy,
    wire: pb::WorkflowIdReusePolicy,
    invalid: pb::WorkflowIdReusePolicy::Invalid,
    to_pb: reuse_policy_to_pb,
    from_pb: reuse_policy_from_pb,
    api_types::WorkflowIdReusePolicy::AllowDuplicateFailedOnly
        => pb::WorkflowIdReusePolicy::AllowDuplicateFailedOnly,
    api_types::WorkflowIdReusePolicy::AllowDuplicate => pb::WorkflowIdReusePolicy::AllowDuplicate,
    api_types::WorkflowIdReusePolicy::RejectDuplicate => pb::WorkflowIdReusePolicy::RejectDuplicate,
    api_types::WorkflowIdReusePolicy::TerminateIfRunning
        => pb::WorkflowIdReusePolicy::TerminateIfRunning,
}

wire_enum_conv! {
    domain: api_types::ParentClosePolicy,
    wire: pb::ParentClosePolicy,
    invalid: pb::ParentClosePolicy::Invalid,
    to_pb: parent_close_policy_to_pb,
    from_pb: parent_close_policy_from_pb,
    // Domain and wire order these differently — mapping by name is essential here.
    api_types::ParentClosePolicy::Terminate => pb::ParentClosePolicy::Terminate,
    api_types::ParentClosePolicy::RequestCancel => pb::ParentClosePolicy::RequestCancel,
    api_types::ParentClosePolicy::Abandon => pb::ParentClosePolicy::Abandon,
}

wire_enum_conv! {
    domain: api_types::ContinueAsNewInitiator,
    wire: pb::ContinueAsNewInitiator,
    invalid: pb::ContinueAsNewInitiator::Invalid,
    to_pb: continue_as_new_initiator_to_pb,
    from_pb: continue_as_new_initiator_from_pb,
    // Domain `Retry` is the wire `RetryPolicy`; the domain-only `Workflow` variant has no
    // wire counterpart, so it is omitted and encodes to the `Invalid` sentinel.
    api_types::ContinueAsNewInitiator::Decider => pb::ContinueAsNewInitiator::Decider,
    api_types::ContinueAsNewInitiator::Retry => pb::ContinueAsNewInitiator::RetryPolicy,
    api_types::ContinueAsNewInitiator::CronSchedule => pb::ContinueAsNewInitiator::CronSchedule,
}

wire_enum_conv! {
    domain: api_types::TaskListKind,
    wire: pb::TaskListKind,
    invalid: pb::TaskListKind::Invalid,
    to_pb: task_list_kind_to_pb,
    from_pb: task_list_kind_from_pb,
    api_types::TaskListKind::Normal => pb::TaskListKind::Normal,
    api_types::TaskListKind::Sticky => pb::TaskListKind::Sticky,
}

wire_enum_conv! {
    domain: api_types::TaskListType,
    wire: pb::TaskListType,
    invalid: pb::TaskListType::Invalid,
    to_pb: task_list_type_to_pb,
    from_pb: task_list_type_from_pb,
    api_types::TaskListType::Decision => pb::TaskListType::Decision,
    api_types::TaskListType::Activity => pb::TaskListType::Activity,
}

wire_enum_conv! {
    domain: api_types::ArchivalStatus,
    wire: pb::ArchivalStatus,
    invalid: pb::ArchivalStatus::Invalid,
    to_pb: archival_status_to_pb,
    from_pb: archival_status_from_pb,
    api_types::ArchivalStatus::Disabled => pb::ArchivalStatus::Disabled,
    api_types::ArchivalStatus::Enabled => pb::ArchivalStatus::Enabled,
}

wire_enum_conv! {
    domain: api_types::QueryConsistencyLevel,
    wire: pb::QueryConsistencyLevel,
    invalid: pb::QueryConsistencyLevel::Invalid,
    to_pb: query_consistency_level_to_pb,
    from_pb: query_consistency_level_from_pb,
    api_types::QueryConsistencyLevel::Eventual => pb::QueryConsistencyLevel::Eventual,
    api_types::QueryConsistencyLevel::Strong => pb::QueryConsistencyLevel::Strong,
}

wire_enum_conv! {
    domain: api_types::QueryRejectCondition,
    wire: pb::QueryRejectCondition,
    invalid: pb::QueryRejectCondition::Invalid,
    to_pb: query_reject_condition_to_pb,
    from_pb: query_reject_condition_from_pb,
    api_types::QueryRejectCondition::NotOpen => pb::QueryRejectCondition::NotOpen,
    api_types::QueryRejectCondition::NotCompletedCleanly => pb::QueryRejectCondition::NotCompletedCleanly,
}

wire_enum_conv! {
    domain: api_types::HistoryEventFilterType,
    wire: pb::EventFilterType,
    invalid: pb::EventFilterType::Invalid,
    to_pb: history_event_filter_type_to_pb,
    from_pb: history_event_filter_type_from_pb,
    api_types::HistoryEventFilterType::AllEvent => pb::EventFilterType::AllEvent,
    api_types::HistoryEventFilterType::CloseEvent => pb::EventFilterType::CloseEvent,
}

wire_enum_conv! {
    domain: api_types::WorkflowExecutionCloseStatus,
    wire: pb::WorkflowExecutionCloseStatus,
    invalid: pb::WorkflowExecutionCloseStatus::Invalid,
    to_pb: close_status_to_pb,
    from_pb: close_status_from_pb,
    api_types::WorkflowExecutionCloseStatus::Completed => pb::WorkflowExecutionCloseStatus::Completed,
    api_types::WorkflowExecutionCloseStatus::Failed => pb::WorkflowExecutionCloseStatus::Failed,
    api_types::WorkflowExecutionCloseStatus::Canceled => pb::WorkflowExecutionCloseStatus::Canceled,
    api_types::WorkflowExecutionCloseStatus::Terminated => pb::WorkflowExecutionCloseStatus::Terminated,
    api_types::WorkflowExecutionCloseStatus::ContinuedAsNew
        => pb::WorkflowExecutionCloseStatus::ContinuedAsNew,
    api_types::WorkflowExecutionCloseStatus::TimedOut => pb::WorkflowExecutionCloseStatus::TimedOut,
}

wire_enum_conv! {
    domain: api_types::DomainStatus,
    wire: pb::DomainStatus,
    invalid: pb::DomainStatus::Invalid,
    to_pb: domain_status_to_pb,
    from_pb: domain_status_from_pb,
    api_types::DomainStatus::Registered => pb::DomainStatus::Registered,
    api_types::DomainStatus::Deprecated => pb::DomainStatus::Deprecated,
    api_types::DomainStatus::Deleted => pb::DomainStatus::Deleted,
}

wire_enum_conv! {
    domain: api_types::IndexedValueType,
    wire: pb::IndexedValueType,
    invalid: pb::IndexedValueType::Invalid,
    to_pb: indexed_value_type_to_pb,
    from_pb: indexed_value_type_from_pb,
    api_types::IndexedValueType::String => pb::IndexedValueType::String,
    api_types::IndexedValueType::Keyword => pb::IndexedValueType::Keyword,
    api_types::IndexedValueType::Int => pb::IndexedValueType::Int,
    api_types::IndexedValueType::Double => pb::IndexedValueType::Double,
    api_types::IndexedValueType::Bool => pb::IndexedValueType::Bool,
    api_types::IndexedValueType::Datetime => pb::IndexedValueType::Datetime,
}

wire_enum_conv! {
    domain: api_types::PendingDecisionState,
    wire: pb::PendingDecisionState,
    invalid: pb::PendingDecisionState::Invalid,
    to_pb: pending_decision_state_to_pb,
    from_pb: pending_decision_state_from_pb,
    api_types::PendingDecisionState::Scheduled => pb::PendingDecisionState::Scheduled,
    api_types::PendingDecisionState::Started => pb::PendingDecisionState::Started,
}

wire_enum_conv! {
    domain: api_types::PendingActivityState,
    wire: pb::PendingActivityState,
    invalid: pb::PendingActivityState::Invalid,
    to_pb: pending_activity_state_to_pb,
    from_pb: pending_activity_state_from_pb,
    api_types::PendingActivityState::Scheduled => pb::PendingActivityState::Scheduled,
    api_types::PendingActivityState::Started => pb::PendingActivityState::Started,
    api_types::PendingActivityState::CancelRequested => pb::PendingActivityState::CancelRequested,
}

wire_enum_conv! {
    domain: api_types::DecisionTaskFailedCause,
    wire: pb::DecisionTaskFailedCause,
    invalid: pb::DecisionTaskFailedCause::Invalid,
    to_pb: decision_task_failed_cause_to_pb,
    from_pb: decision_task_failed_cause_from_pb,
    api_types::DecisionTaskFailedCause::UnhandledDecision
        => pb::DecisionTaskFailedCause::UnhandledDecision,
    api_types::DecisionTaskFailedCause::BadScheduleActivityAttributes
        => pb::DecisionTaskFailedCause::BadScheduleActivityAttributes,
    api_types::DecisionTaskFailedCause::BadRequestCancelActivityAttributes
        => pb::DecisionTaskFailedCause::BadRequestCancelActivityAttributes,
    api_types::DecisionTaskFailedCause::BadStartTimerAttributes
        => pb::DecisionTaskFailedCause::BadStartTimerAttributes,
    api_types::DecisionTaskFailedCause::BadCancelTimerAttributes
        => pb::DecisionTaskFailedCause::BadCancelTimerAttributes,
    api_types::DecisionTaskFailedCause::BadRecordMarkerAttributes
        => pb::DecisionTaskFailedCause::BadRecordMarkerAttributes,
    api_types::DecisionTaskFailedCause::BadCompleteWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadCompleteWorkflowExecutionAttributes,
    api_types::DecisionTaskFailedCause::BadFailWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadFailWorkflowExecutionAttributes,
    api_types::DecisionTaskFailedCause::BadCancelWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadCancelWorkflowExecutionAttributes,
    api_types::DecisionTaskFailedCause::BadRequestCancelExternalWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadRequestCancelExternalWorkflowExecutionAttributes,
    // Renamed: domain `BadContinueAsNewWorkflowExecutionAttributes` ↔ wire `BadContinueAsNewAttributes`.
    api_types::DecisionTaskFailedCause::BadContinueAsNewWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadContinueAsNewAttributes,
    api_types::DecisionTaskFailedCause::StartTimerDuplicateId
        => pb::DecisionTaskFailedCause::StartTimerDuplicateId,
    // Renamed: domain `ResetStickyTasklist` ↔ wire `ResetStickyTaskList`.
    api_types::DecisionTaskFailedCause::ResetStickyTasklist
        => pb::DecisionTaskFailedCause::ResetStickyTaskList,
    api_types::DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure
        => pb::DecisionTaskFailedCause::WorkflowWorkerUnhandledFailure,
    // Renamed: domain `BadStartChildWorkflowExecutionAttributes` ↔ wire `BadStartChildExecutionAttributes`.
    api_types::DecisionTaskFailedCause::BadStartChildWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadStartChildExecutionAttributes,
    api_types::DecisionTaskFailedCause::ForceCloseDecision
        => pb::DecisionTaskFailedCause::ForceCloseDecision,
    api_types::DecisionTaskFailedCause::FailoverCloseDecision
        => pb::DecisionTaskFailedCause::FailoverCloseDecision,
    api_types::DecisionTaskFailedCause::BadSignalWorkflowExecutionAttributes
        => pb::DecisionTaskFailedCause::BadSignalWorkflowExecutionAttributes,
    // Domain-only variants (`BadSignalExternalWorkflowExecutionAttributes`,
    // `BadRequestCancelWorkflowExecutionAttributes`) have no wire counterpart and encode to
    // the `Invalid` sentinel; wire-only variants (`BadSignalInputSize`, `ResetWorkflow`,
    // `BadBinary`, `ScheduleActivityDuplicateId`, `BadSearchAttributes`) decode to `None`.
}

#[cfg(test)]
mod enum_roundtrip_tests {
    use super::*;

    /// Assert that every listed domain variant survives a domain → wire → domain trip,
    /// and that `None` ↔ the wire `Invalid` sentinel.
    macro_rules! assert_roundtrip {
        ($to_pb:ident, $from_pb:ident, $invalid:expr, [ $($variant:expr),+ $(,)? ]) => {
            $(
                assert_eq!(
                    $from_pb($to_pb(Some($variant))),
                    Some($variant),
                    concat!(stringify!($variant), " must survive ", stringify!($to_pb), " round-trip"),
                );
            )+
            assert_eq!($to_pb(None), $invalid as i32);
            assert_eq!($from_pb($invalid as i32), None);
        };
    }

    #[test]
    fn test_reuse_policy_roundtrip() {
        use api_types::WorkflowIdReusePolicy as P;
        assert_roundtrip!(
            reuse_policy_to_pb,
            reuse_policy_from_pb,
            pb::WorkflowIdReusePolicy::Invalid,
            [
                P::AllowDuplicateFailedOnly,
                P::AllowDuplicate,
                P::RejectDuplicate,
                P::TerminateIfRunning,
            ]
        );
        // The raw-cast bug this replaces: RejectDuplicate (domain 2) must land on the wire
        // RejectDuplicate discriminant (3), NOT be reinterpreted as AllowDuplicate (2).
        assert_eq!(
            reuse_policy_to_pb(Some(P::RejectDuplicate)),
            pb::WorkflowIdReusePolicy::RejectDuplicate as i32
        );
    }

    #[test]
    fn test_parent_close_policy_roundtrip() {
        use api_types::ParentClosePolicy as P;
        assert_roundtrip!(
            parent_close_policy_to_pb,
            parent_close_policy_from_pb,
            pb::ParentClosePolicy::Invalid,
            [P::Terminate, P::RequestCancel, P::Abandon]
        );
        // Domain Terminate (0) must NOT collapse to the wire Invalid sentinel (0).
        assert_eq!(
            parent_close_policy_to_pb(Some(P::Terminate)),
            pb::ParentClosePolicy::Terminate as i32
        );
    }

    #[test]
    fn test_continue_as_new_initiator_roundtrip() {
        use api_types::ContinueAsNewInitiator as I;
        assert_roundtrip!(
            continue_as_new_initiator_to_pb,
            continue_as_new_initiator_from_pb,
            pb::ContinueAsNewInitiator::Invalid,
            [I::Decider, I::Retry, I::CronSchedule]
        );
        // `Workflow` has no wire counterpart, so it encodes to the Invalid sentinel.
        assert_eq!(
            continue_as_new_initiator_to_pb(Some(I::Workflow)),
            pb::ContinueAsNewInitiator::Invalid as i32
        );
    }

    #[test]
    fn test_task_list_kind_roundtrip() {
        use api_types::TaskListKind as K;
        assert_roundtrip!(
            task_list_kind_to_pb,
            task_list_kind_from_pb,
            pb::TaskListKind::Invalid,
            [K::Normal, K::Sticky]
        );
    }

    #[test]
    fn test_task_list_type_roundtrip() {
        use api_types::TaskListType as T;
        assert_roundtrip!(
            task_list_type_to_pb,
            task_list_type_from_pb,
            pb::TaskListType::Invalid,
            [T::Decision, T::Activity]
        );
    }

    #[test]
    fn test_archival_status_roundtrip() {
        use api_types::ArchivalStatus as A;
        assert_roundtrip!(
            archival_status_to_pb,
            archival_status_from_pb,
            pb::ArchivalStatus::Invalid,
            [A::Disabled, A::Enabled]
        );
    }

    #[test]
    fn test_query_consistency_level_roundtrip() {
        use api_types::QueryConsistencyLevel as Q;
        assert_roundtrip!(
            query_consistency_level_to_pb,
            query_consistency_level_from_pb,
            pb::QueryConsistencyLevel::Invalid,
            [Q::Eventual, Q::Strong]
        );
    }

    #[test]
    fn test_query_reject_condition_roundtrip() {
        use api_types::QueryRejectCondition as Q;
        assert_roundtrip!(
            query_reject_condition_to_pb,
            query_reject_condition_from_pb,
            pb::QueryRejectCondition::Invalid,
            [Q::NotOpen, Q::NotCompletedCleanly]
        );
    }

    #[test]
    fn test_history_event_filter_type_roundtrip() {
        use api_types::HistoryEventFilterType as H;
        assert_roundtrip!(
            history_event_filter_type_to_pb,
            history_event_filter_type_from_pb,
            pb::EventFilterType::Invalid,
            [H::AllEvent, H::CloseEvent]
        );
    }

    #[test]
    fn test_close_status_roundtrip() {
        use api_types::WorkflowExecutionCloseStatus as S;
        assert_roundtrip!(
            close_status_to_pb,
            close_status_from_pb,
            pb::WorkflowExecutionCloseStatus::Invalid,
            [
                S::Completed,
                S::Failed,
                S::Canceled,
                S::Terminated,
                S::ContinuedAsNew,
                S::TimedOut,
            ]
        );
        // Wire Completed is discriminant 1, not 0 — the old hand-decode read wire 1 as Failed.
        assert_eq!(
            close_status_from_pb(pb::WorkflowExecutionCloseStatus::Completed as i32),
            Some(S::Completed)
        );
    }

    #[test]
    fn test_domain_status_roundtrip() {
        use api_types::DomainStatus as D;
        assert_roundtrip!(
            domain_status_to_pb,
            domain_status_from_pb,
            pb::DomainStatus::Invalid,
            [D::Registered, D::Deprecated, D::Deleted]
        );
    }

    #[test]
    fn test_indexed_value_type_roundtrip() {
        use api_types::IndexedValueType as V;
        assert_roundtrip!(
            indexed_value_type_to_pb,
            indexed_value_type_from_pb,
            pb::IndexedValueType::Invalid,
            [
                V::String,
                V::Keyword,
                V::Int,
                V::Double,
                V::Bool,
                V::Datetime
            ]
        );
    }

    #[test]
    fn test_pending_states_roundtrip() {
        use api_types::PendingActivityState as A;
        use api_types::PendingDecisionState as D;
        assert_roundtrip!(
            pending_decision_state_to_pb,
            pending_decision_state_from_pb,
            pb::PendingDecisionState::Invalid,
            [D::Scheduled, D::Started]
        );
        assert_roundtrip!(
            pending_activity_state_to_pb,
            pending_activity_state_from_pb,
            pb::PendingActivityState::Invalid,
            [A::Scheduled, A::Started, A::CancelRequested]
        );
    }

    #[test]
    fn test_decision_task_failed_cause_roundtrip() {
        use api_types::DecisionTaskFailedCause as C;
        // Every domain variant that HAS a wire counterpart must survive the round-trip
        // (this includes the three renamed pairs).
        assert_roundtrip!(
            decision_task_failed_cause_to_pb,
            decision_task_failed_cause_from_pb,
            pb::DecisionTaskFailedCause::Invalid,
            [
                C::UnhandledDecision,
                C::BadScheduleActivityAttributes,
                C::BadRequestCancelActivityAttributes,
                C::BadStartTimerAttributes,
                C::BadCancelTimerAttributes,
                C::BadRecordMarkerAttributes,
                C::BadCompleteWorkflowExecutionAttributes,
                C::BadFailWorkflowExecutionAttributes,
                C::BadCancelWorkflowExecutionAttributes,
                C::BadRequestCancelExternalWorkflowExecutionAttributes,
                C::BadContinueAsNewWorkflowExecutionAttributes,
                C::StartTimerDuplicateId,
                C::ResetStickyTasklist,
                C::WorkflowWorkerUnhandledFailure,
                C::BadStartChildWorkflowExecutionAttributes,
                C::ForceCloseDecision,
                C::FailoverCloseDecision,
                C::BadSignalWorkflowExecutionAttributes,
            ]
        );

        // Domain ordinal 0 (`UnhandledDecision`) must NOT collapse to the wire `Invalid`
        // sentinel (also 0) — the raw `as i32` cast this replaces did exactly that.
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::UnhandledDecision)),
            pb::DecisionTaskFailedCause::UnhandledDecision as i32
        );

        // Renamed variants land on their wire counterpart by name, not by ordinal.
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::BadContinueAsNewWorkflowExecutionAttributes)),
            pb::DecisionTaskFailedCause::BadContinueAsNewAttributes as i32
        );
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::ResetStickyTasklist)),
            pb::DecisionTaskFailedCause::ResetStickyTaskList as i32
        );
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::BadStartChildWorkflowExecutionAttributes)),
            pb::DecisionTaskFailedCause::BadStartChildExecutionAttributes as i32
        );

        // Domain-only variants have no wire counterpart and encode to the `Invalid` sentinel.
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::BadSignalExternalWorkflowExecutionAttributes)),
            pb::DecisionTaskFailedCause::Invalid as i32
        );
        assert_eq!(
            decision_task_failed_cause_to_pb(Some(C::BadRequestCancelWorkflowExecutionAttributes)),
            pb::DecisionTaskFailedCause::Invalid as i32
        );

        // Wire-only variants have no domain counterpart and decode to `None`.
        assert_eq!(
            decision_task_failed_cause_from_pb(pb::DecisionTaskFailedCause::ResetWorkflow as i32),
            None
        );
        assert_eq!(
            decision_task_failed_cause_from_pb(pb::DecisionTaskFailedCause::BadBinary as i32),
            None
        );
    }
}
