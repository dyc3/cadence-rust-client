//! Pins the `EventType` discriminants to the Thrift `EventType` enum from the
//! Cadence Go client (`.gen/go/shared/shared.go`, upstream v1.4.0), which is
//! the numbering the Cadence server and CLI use on the wire (issue #94).
//!
//! If this test fails, someone renumbered the enum: reconcile against the
//! Thrift IDL rather than adjusting the expectations here.

use crabdance_proto::shared::EventType;

#[test]
fn test_event_type_discriminants_match_thrift() {
    // (variant, Thrift value) pairs, in Thrift declaration order.
    let expected: &[(EventType, i32)] = &[
        (EventType::WorkflowExecutionStarted, 0),
        (EventType::WorkflowExecutionCompleted, 1),
        (EventType::WorkflowExecutionFailed, 2),
        (EventType::WorkflowExecutionTimedOut, 3),
        (EventType::DecisionTaskScheduled, 4),
        (EventType::DecisionTaskStarted, 5),
        (EventType::DecisionTaskCompleted, 6),
        (EventType::DecisionTaskTimedOut, 7),
        (EventType::DecisionTaskFailed, 8),
        (EventType::ActivityTaskScheduled, 9),
        (EventType::ActivityTaskStarted, 10),
        (EventType::ActivityTaskCompleted, 11),
        (EventType::ActivityTaskFailed, 12),
        (EventType::ActivityTaskTimedOut, 13),
        (EventType::ActivityTaskCancelRequested, 14),
        (EventType::RequestCancelActivityTaskFailed, 15),
        (EventType::ActivityTaskCanceled, 16),
        (EventType::TimerStarted, 17),
        (EventType::TimerFired, 18),
        (EventType::CancelTimerFailed, 19),
        (EventType::TimerCanceled, 20),
        (EventType::WorkflowExecutionCancelRequested, 21),
        (EventType::WorkflowExecutionCanceled, 22),
        (
            EventType::RequestCancelExternalWorkflowExecutionInitiated,
            23,
        ),
        (EventType::RequestCancelExternalWorkflowExecutionFailed, 24),
        (EventType::ExternalWorkflowExecutionCancelRequested, 25),
        (EventType::MarkerRecorded, 26),
        (EventType::WorkflowExecutionSignaled, 27),
        (EventType::WorkflowExecutionTerminated, 28),
        (EventType::WorkflowExecutionContinuedAsNew, 29),
        (EventType::StartChildWorkflowExecutionInitiated, 30),
        (EventType::StartChildWorkflowExecutionFailed, 31),
        (EventType::ChildWorkflowExecutionStarted, 32),
        (EventType::ChildWorkflowExecutionCompleted, 33),
        (EventType::ChildWorkflowExecutionFailed, 34),
        (EventType::ChildWorkflowExecutionCanceled, 35),
        (EventType::ChildWorkflowExecutionTimedOut, 36),
        (EventType::ChildWorkflowExecutionTerminated, 37),
        (EventType::SignalExternalWorkflowExecutionInitiated, 38),
        (EventType::SignalExternalWorkflowExecutionFailed, 39),
        (EventType::ExternalWorkflowExecutionSignaled, 40),
        (EventType::UpsertWorkflowSearchAttributes, 41),
    ];

    for &(variant, thrift_value) in expected {
        assert_eq!(
            variant as i32, thrift_value,
            "{variant:?} must carry Thrift discriminant {thrift_value}"
        );
    }

    // The list above must enumerate every non-`Unknown` event type exactly once,
    // covering the contiguous Thrift range 0..=41. This is the same range the
    // `pb_attributes_to_event_type` table test (issue #188) pins to, so the two
    // stay in lock-step: adding an event type here without a matching table row
    // (or vice versa) breaks one side.
    assert_eq!(expected.len(), 42, "expected 42 Thrift event types");
    let mut values: Vec<i32> = expected.iter().map(|&(_, v)| v).collect();
    values.sort_unstable();
    assert_eq!(
        values,
        (0..=41).collect::<Vec<i32>>(),
        "event types must cover Thrift discriminants 0..=41 exactly once"
    );
}

/// Compiler-enforced exhaustiveness guard (issue #188): adding an `EventType`
/// variant fails to compile here (no wildcard), forcing the discriminants list
/// above — and, via the shared 0..=41 range, the `pb_attributes_to_event_type`
/// table test — to be updated in the same change. Never called at runtime.
#[allow(dead_code)]
fn assert_event_type_exhaustive(e: EventType) {
    match e {
        EventType::WorkflowExecutionStarted
        | EventType::WorkflowExecutionCompleted
        | EventType::WorkflowExecutionFailed
        | EventType::WorkflowExecutionTimedOut
        | EventType::DecisionTaskScheduled
        | EventType::DecisionTaskStarted
        | EventType::DecisionTaskCompleted
        | EventType::DecisionTaskTimedOut
        | EventType::DecisionTaskFailed
        | EventType::ActivityTaskScheduled
        | EventType::ActivityTaskStarted
        | EventType::ActivityTaskCompleted
        | EventType::ActivityTaskFailed
        | EventType::ActivityTaskTimedOut
        | EventType::ActivityTaskCancelRequested
        | EventType::RequestCancelActivityTaskFailed
        | EventType::ActivityTaskCanceled
        | EventType::TimerStarted
        | EventType::TimerFired
        | EventType::CancelTimerFailed
        | EventType::TimerCanceled
        | EventType::WorkflowExecutionCancelRequested
        | EventType::WorkflowExecutionCanceled
        | EventType::RequestCancelExternalWorkflowExecutionInitiated
        | EventType::RequestCancelExternalWorkflowExecutionFailed
        | EventType::ExternalWorkflowExecutionCancelRequested
        | EventType::MarkerRecorded
        | EventType::WorkflowExecutionSignaled
        | EventType::WorkflowExecutionTerminated
        | EventType::WorkflowExecutionContinuedAsNew
        | EventType::StartChildWorkflowExecutionInitiated
        | EventType::StartChildWorkflowExecutionFailed
        | EventType::ChildWorkflowExecutionStarted
        | EventType::ChildWorkflowExecutionCompleted
        | EventType::ChildWorkflowExecutionFailed
        | EventType::ChildWorkflowExecutionCanceled
        | EventType::ChildWorkflowExecutionTimedOut
        | EventType::ChildWorkflowExecutionTerminated
        | EventType::SignalExternalWorkflowExecutionInitiated
        | EventType::SignalExternalWorkflowExecutionFailed
        | EventType::ExternalWorkflowExecutionSignaled
        | EventType::UpsertWorkflowSearchAttributes
        | EventType::Unknown => {}
    }
}

#[test]
fn test_event_type_unknown_sentinel_is_negative() {
    // `Unknown` is a client-side sentinel with no Thrift counterpart; it must
    // stay outside the non-negative Thrift value space.
    assert_eq!(EventType::Unknown as i32, -1);
}

#[test]
fn test_event_type_serde_uses_variant_names_not_discriminants() {
    // serde encodes unit variants by name, so renumbering discriminants must
    // never change the serialized form.
    let json = serde_json::to_string(&EventType::ActivityTaskCanceled).unwrap();
    assert_eq!(json, "\"ActivityTaskCanceled\"");
    let back: EventType = serde_json::from_str(&json).unwrap();
    assert_eq!(back, EventType::ActivityTaskCanceled);
}
