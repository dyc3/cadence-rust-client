//! Bridge between the worker's local error types and the Go-compatible wire
//! encoding in [`crabdance_core::error_encoding`].
//!
//! The worker reports failures using its own richer error enums
//! ([`ActivityError`], [`WorkflowError`]), but the wire boundary
//! (`ActivityTaskFailed`, `WorkflowExecutionFailed`) must speak the Go scheme so
//! Go peers on the same domain reconstruct the correct typed error. This module
//! is the single place that maps between the two, so the encoding rules live in
//! one spot rather than being re-implemented at each boundary.

use crabdance_core::{
    CadenceError, CanceledError, CustomError, GenericError, PanicError, TimeoutError,
    TimeoutType as CoreTimeoutType,
};
use crabdance_proto::shared::TimeoutType as ProtoTimeoutType;

use crate::registry::ActivityError;
use crabdance_workflow::future::WorkflowError;

/// Map a proto timeout type to the core timeout type.
pub fn proto_to_core_timeout(t: ProtoTimeoutType) -> CoreTimeoutType {
    match t {
        ProtoTimeoutType::StartToClose => CoreTimeoutType::StartToClose,
        ProtoTimeoutType::ScheduleToStart => CoreTimeoutType::ScheduleToStart,
        ProtoTimeoutType::ScheduleToClose => CoreTimeoutType::ScheduleToClose,
        ProtoTimeoutType::Heartbeat => CoreTimeoutType::Heartbeat,
    }
}

/// Map a core timeout type back to the proto timeout type.
pub fn core_to_proto_timeout(t: CoreTimeoutType) -> ProtoTimeoutType {
    match t {
        CoreTimeoutType::StartToClose => ProtoTimeoutType::StartToClose,
        CoreTimeoutType::ScheduleToStart => ProtoTimeoutType::ScheduleToStart,
        CoreTimeoutType::ScheduleToClose => ProtoTimeoutType::ScheduleToClose,
        CoreTimeoutType::Heartbeat => ProtoTimeoutType::Heartbeat,
    }
}

/// Map an [`ActivityError`] to the canonical [`CadenceError`] that carries its
/// Go-scheme encoding.
///
/// Only `Custom`/`Panic`/`Timeout`/`Cancelled` have a dedicated Go typed error;
/// every other variant is a *generic* failure (Go's `default`), stringifying the
/// underlying error into the details. Retryability is decided by the server's
/// retry policy, not the reason, so those variants intentionally collapse to
/// generic — matching what a Go activity's non-custom error produces.
pub fn activity_error_to_cadence(err: &ActivityError) -> CadenceError {
    match err {
        ActivityError::Custom { reason, details } => {
            CadenceError::Custom(CustomError::new(reason.clone(), details.clone()))
        }
        ActivityError::Panic { error, stack_trace } => {
            CadenceError::Panic(PanicError::new(error.to_string(), stack_trace.clone()))
        }
        ActivityError::Timeout(t) => CadenceError::Timeout(TimeoutError::new(
            proto_to_core_timeout(*t),
            Vec::new(),
            Vec::new(),
        )),
        ActivityError::Cancelled { details } => {
            CadenceError::Canceled(CanceledError::new(details.clone().unwrap_or_default()))
        }
        ActivityError::ExecutionFailed(e)
        | ActivityError::Retryable(e)
        | ActivityError::NonRetryable(e)
        | ActivityError::Application(e)
        | ActivityError::RetryableWithDelay(e, _) => {
            CadenceError::Generic(GenericError::new(e.to_string()))
        }
        // ResultPending is intercepted before the failure path; encode defensively.
        ActivityError::ResultPending => CadenceError::Generic(GenericError::new(err.to_string())),
    }
}

/// Reconstruct an [`ActivityError`] from a Go-scheme `(reason, details)` pair
/// carried by an `ActivityTaskFailed` history event during replay.
///
/// This preserves the timeout *type* (previously every timeout was reconstructed
/// as `StartToClose`) and the custom reason, so the workflow observes the same
/// typed error the server recorded.
pub fn reconstruct_activity_error(reason: &str, details: &[u8]) -> ActivityError {
    match crabdance_core::construct_error(reason, details) {
        CadenceError::Timeout(err) => {
            ActivityError::Timeout(core_to_proto_timeout(err.timeout_type()))
        }
        CadenceError::Canceled(err) => {
            let bytes = err.details();
            ActivityError::Cancelled {
                details: (!bytes.is_empty()).then(|| bytes.to_vec()),
            }
        }
        CadenceError::Panic(err) => {
            ActivityError::panicked(err.message().to_string(), err.stack_trace().to_string())
        }
        CadenceError::Generic(err) => ActivityError::execution_failed(err.message().to_string()),
        CadenceError::Custom(err) => ActivityError::Custom {
            reason: err.reason().to_string(),
            details: err.details().to_vec(),
        },
        // construct_error only produces the variants above; anything else is a
        // generic failure carrying the display string.
        other => ActivityError::execution_failed(other.to_string()),
    }
}

/// Map a terminal [`WorkflowError`] returned by a workflow function to the
/// Go-scheme `(reason, details)` pair for its `FailWorkflowExecution` decision.
///
/// A real panic encodes as `cadenceInternal:Panic` (message + empty stack);
/// everything else is a generic failure carrying the display string. The
/// non-determinism path does *not* flow through here — it emits its own custom
/// reason directly so the descriptive text is preserved.
pub fn workflow_failure_reason_details(err: &WorkflowError) -> (String, Vec<u8>) {
    let cadence_error = match err {
        WorkflowError::Panic(msg) => {
            CadenceError::Panic(PanicError::new(msg.clone(), String::new()))
        }
        WorkflowError::Cancelled { details } => {
            CadenceError::Canceled(CanceledError::new(details.clone().unwrap_or_default()))
        }
        other => CadenceError::Generic(GenericError::new(other.to_string())),
    };
    crabdance_core::encode_error_details(&cadence_error)
        .expect("workflow failure details must be encodable")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_activity_timeout_round_trips_each_type() {
        for proto_tt in [
            ProtoTimeoutType::StartToClose,
            ProtoTimeoutType::ScheduleToStart,
            ProtoTimeoutType::ScheduleToClose,
            ProtoTimeoutType::Heartbeat,
        ] {
            let err = ActivityError::Timeout(proto_tt);
            let cadence = activity_error_to_cadence(&err);
            let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
            match reconstruct_activity_error(&reason, &details) {
                ActivityError::Timeout(got) => assert_eq!(got, proto_tt),
                other => panic!("expected timeout, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_activity_custom_reason_and_details_round_trip() {
        let err = ActivityError::custom("BizFailure", &serde_json::json!({"k": "v"}));
        let cadence = activity_error_to_cadence(&err);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        assert_eq!(reason, "BizFailure");
        match reconstruct_activity_error(&reason, &details) {
            ActivityError::Custom {
                reason: got_reason,
                details: got_details,
            } => {
                assert_eq!(got_reason, "BizFailure");
                let value: serde_json::Value = serde_json::Deserializer::from_slice(&got_details)
                    .into_iter()
                    .next()
                    .unwrap()
                    .unwrap();
                assert_eq!(value, serde_json::json!({"k": "v"}));
            }
            other => panic!("expected custom, got {other:?}"),
        }
    }

    #[test]
    fn test_activity_generic_variants_encode_as_generic() {
        // Retryable/NonRetryable/Application/ExecutionFailed all collapse to a
        // generic failure whose details are the raw display string.
        let err = ActivityError::retryable("try again");
        let (reason, details) =
            crabdance_core::encode_error_details(&activity_error_to_cadence(&err)).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_GENERIC);
        assert!(String::from_utf8_lossy(&details).contains("try again"));
    }

    #[test]
    fn test_activity_panic_encodes_message_and_empty_stack() {
        // A panic captured without a stack trace still encodes the message and an
        // empty second detail value (Go's `newPanicError(value, "")`).
        let err = ActivityError::panicked("kaboom", "");
        let ActivityError::Panic { error: inner, .. } = &err else {
            unreachable!()
        };
        let expected_msg = inner.to_string();
        let (reason, details) =
            crabdance_core::encode_error_details(&activity_error_to_cadence(&err)).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_PANIC);
        // Two JSON values: the panic message and an empty stack trace, each '\n'-framed.
        let expected = crabdance_core::encode_json_values(&[expected_msg.as_str(), ""]).unwrap();
        assert_eq!(details, expected);
        let (msg, st) = crabdance_core::decode_panic_details(&details);
        assert!(msg.contains("kaboom"));
        assert_eq!(st, "");
    }

    #[test]
    fn test_activity_panic_stack_trace_round_trips() {
        // A panic carrying a captured stack trace must propagate that stack into
        // the encoded `PanicError` (not the empty string) and survive the
        // encode -> construct -> reconstruct round-trip. This is the #89 fix:
        // previously the stack was always dropped at this boundary.
        let stack = "activity for tasklist [panic]:\n    at frame_one\n    at frame_two";
        let err = ActivityError::panicked("kaboom", stack);

        // Encode side: the stack reaches the wire details, not an empty string.
        let cadence = activity_error_to_cadence(&err);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_PANIC);
        let (decoded_msg, decoded_stack) = crabdance_core::decode_panic_details(&details);
        assert!(decoded_msg.contains("kaboom"));
        assert_eq!(decoded_stack, stack);

        // Reconstruct side: a history event carrying the panic reconstructs an
        // `ActivityError::Panic` whose stack_trace matches the original.
        match reconstruct_activity_error(&reason, &details) {
            ActivityError::Panic { error, stack_trace } => {
                assert!(error.to_string().contains("kaboom"));
                assert_eq!(stack_trace, stack);
            }
            other => panic!("expected panic, got {other:?}"),
        }
    }

    #[test]
    fn test_activity_cancelled_details_round_trip() {
        // A cancellation carrying details must survive the encode/reconstruct
        // round-trip (Go's NewCanceledError(details)).
        let err = ActivityError::Cancelled {
            details: Some(vec![9, 8, 7]),
        };
        let cadence = activity_error_to_cadence(&err);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_CANCELED);
        match reconstruct_activity_error(&reason, &details) {
            ActivityError::Cancelled { details: Some(got) } => assert_eq!(got, vec![9, 8, 7]),
            other => panic!("expected cancelled with details, got {other:?}"),
        }
    }

    #[test]
    fn test_activity_cancelled_without_details_round_trips_to_none() {
        // A bare cancellation encodes to empty details and reconstructs back to
        // `None` (empty and absent are indistinguishable on the wire).
        let err = ActivityError::cancelled();
        let cadence = activity_error_to_cadence(&err);
        let (reason, details) = crabdance_core::encode_error_details(&cadence).unwrap();
        assert_eq!(reason, crabdance_core::ERR_REASON_CANCELED);
        assert!(details.is_empty());
        match reconstruct_activity_error(&reason, &details) {
            ActivityError::Cancelled { details: None } => {}
            other => panic!("expected cancelled with no details, got {other:?}"),
        }
    }

    #[test]
    fn test_workflow_cancelled_details_encode_go_scheme() {
        // The workflow-failure encoder carries cancel details through the
        // Go-scheme (reason, details) pair symmetrically with the activity path.
        let err: WorkflowError = WorkflowError::Cancelled {
            details: Some(vec![1, 2, 3]),
        };
        let (reason, details) = workflow_failure_reason_details(&err);
        assert_eq!(reason, crabdance_core::ERR_REASON_CANCELED);
        assert_eq!(details, vec![1, 2, 3]);
        // And a detail-less cancellation encodes to empty details.
        let (reason, details) = workflow_failure_reason_details(&WorkflowError::cancelled());
        assert_eq!(reason, crabdance_core::ERR_REASON_CANCELED);
        assert!(details.is_empty());
    }

    #[test]
    fn test_workflow_panic_encodes_go_scheme() {
        let err: WorkflowError = WorkflowError::Panic("boom".to_string());
        let (reason, details) = workflow_failure_reason_details(&err);
        assert_eq!(reason, crabdance_core::ERR_REASON_PANIC);
        assert_eq!(details, b"\"boom\"\n\"\"\n");
    }

    #[test]
    fn test_workflow_generic_error_encodes_go_scheme() {
        let err = WorkflowError::message("boom");
        let (reason, details) = workflow_failure_reason_details(&err);
        assert_eq!(reason, crabdance_core::ERR_REASON_GENERIC);
        assert!(!details.is_empty());
    }
}
