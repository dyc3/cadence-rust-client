//! Go-compatible encoding of failure reasons and details at wire boundaries.
//!
//! Every Cadence worker/workflow that shares a domain must agree on how failures
//! are serialized into the `(reason, details)` pair carried by
//! `ActivityTaskFailed`, `WorkflowExecutionFailed`, and child-workflow-failed
//! history events. The Go SDK is the source of truth, so this module mirrors its
//! scheme exactly (`internal/error.go` `getErrorDetails` and
//! `internal/internal_utils.go` `constructError`):
//!
//! - `cadenceInternal:Panic`   — details are two JSON values: message, then stack trace.
//! - `cadenceInternal:Generic` — details are the raw UTF-8 error string (no JSON framing).
//! - `cadenceInternal:Canceled`— details are the JSON-encoded cancel details (opaque bytes).
//! - `cadenceInternal:Timeout <TYPE>` — reason carries the timeout type text
//!   (`START_TO_CLOSE`, `SCHEDULE_TO_START`, `SCHEDULE_TO_CLOSE`, `HEARTBEAT`);
//!   details are the JSON-encoded timeout details.
//! - any other reason — a **custom** error whose details are opaque JSON bytes.
//!
//! JSON detail framing matches Go's `json.Encoder.Encode`: each value is written
//! compactly and followed by a single `\n`. This is what makes multi-value
//! details (panics carry two) round-trip byte-for-byte with a Go peer.

use serde::Serialize;

use crate::encoded::EncodingError;
use crate::error::{
    CadenceError, CanceledError, CustomError, GenericError, PanicError, TimeoutError, TimeoutType,
};

/// Reserved prefix for all SDK-internal (non-custom) failure reasons. A custom
/// reason must never start with this — Go panics in `NewCustomError` if it does.
pub const CADENCE_INTERNAL_PREFIX: &str = "cadenceInternal:";

/// Reason for a panic failure (`internal/error.go` `errReasonPanic`).
pub const ERR_REASON_PANIC: &str = "cadenceInternal:Panic";
/// Reason for a generic failure (`errReasonGeneric`).
pub const ERR_REASON_GENERIC: &str = "cadenceInternal:Generic";
/// Reason for a cancellation (`errReasonCanceled`).
pub const ERR_REASON_CANCELED: &str = "cadenceInternal:Canceled";
/// Reason prefix for a timeout (`errReasonTimeout`). The full reason appends a
/// space and the timeout-type text, e.g. `cadenceInternal:Timeout START_TO_CLOSE`.
pub const ERR_REASON_TIMEOUT: &str = "cadenceInternal:Timeout";

/// Encode a sequence of values into details bytes the way Go's `json.Encoder`
/// does: each value serialized as compact JSON, each followed by a `\n`.
///
/// This is the framing Go's `encodeArgs`/`jsonEncoding.Marshal` produces, so
/// details written here decode value-by-value on a Go peer and vice versa.
pub fn encode_json_values<T: Serialize>(values: &[T]) -> Result<Vec<u8>, EncodingError> {
    let mut buf = Vec::new();
    for value in values {
        // Go-compatible per-value encoding (compact + HTML escaping), matching
        // `json.Encoder.Encode`, then the encoder's trailing newline.
        crate::go_json::write_value(&mut buf, value)
            .map_err(|e| EncodingError::Serialization(e.to_string()))?;
        buf.push(b'\n');
    }
    Ok(buf)
}

/// Decode a panic's details (message, stack trace) from the two consecutive JSON
/// values Go writes for `[]interface{}{err.Error(), err.StackTrace()}`.
///
/// Best-effort, matching Go's `constructError`, which ignores the decode error
/// and uses whatever was populated: a missing/garbled value yields an empty
/// string rather than failing the reconstruction.
pub fn decode_panic_details(details: &[u8]) -> (String, String) {
    let mut iter = serde_json::Deserializer::from_slice(details).into_iter::<String>();
    let message = iter.next().and_then(Result::ok).unwrap_or_default();
    let stack_trace = iter.next().and_then(Result::ok).unwrap_or_default();
    (message, stack_trace)
}

/// Encode a typed [`CadenceError`] into the Go-compatible `(reason, details)`
/// pair for a failure history event. Mirrors Go's `getErrorDetails`.
///
/// Only the failure-carrying variants are meaningful at this boundary; anything
/// else is treated as a generic failure (Go's `default` branch), stringifying
/// the error into the details.
pub fn encode_error_details(error: &CadenceError) -> Result<(String, Vec<u8>), EncodingError> {
    Ok(match error {
        CadenceError::Custom(err) => (err.reason().to_string(), err.details().to_vec()),
        CadenceError::Canceled(err) => (ERR_REASON_CANCELED.to_string(), err.details().to_vec()),
        CadenceError::Panic(err) => (
            ERR_REASON_PANIC.to_string(),
            encode_json_values(&[err.message(), err.stack_trace()])?,
        ),
        CadenceError::Timeout(err) => (
            format!("{ERR_REASON_TIMEOUT} {}", err.timeout_type()),
            err.details().to_vec(),
        ),
        CadenceError::Generic(err) => (
            ERR_REASON_GENERIC.to_string(),
            err.message().as_bytes().to_vec(),
        ),
        // Everything else collapses to a generic failure, carrying the display
        // string as raw details — Go's `default` branch (`[]byte(err.Error())`).
        other => (
            ERR_REASON_GENERIC.to_string(),
            other.to_string().into_bytes(),
        ),
    })
}

/// Reconstruct a typed [`CadenceError`] from the Go-scheme `(reason, details)`
/// pair carried by a failure history event. Mirrors Go's `constructError`.
///
/// The timeout type is recovered from the reason text (falling back to
/// `StartToClose` when a prior client version encoded it differently). Any
/// reason without the `cadenceInternal:` prefix is a custom error whose reason
/// and opaque details are preserved for the caller to decode.
pub fn construct_error(reason: &str, details: &[u8]) -> CadenceError {
    if let Some(rest) = reason.strip_prefix(ERR_REASON_TIMEOUT) {
        // `rest` is either "" (bare prefix) or " <TYPE>".
        let timeout_type = rest
            .split_whitespace()
            .next()
            .and_then(TimeoutType::from_wire_str)
            .unwrap_or(TimeoutType::StartToClose);
        return CadenceError::Timeout(TimeoutError::new(
            timeout_type,
            details.to_vec(),
            Vec::new(),
        ));
    }

    match reason {
        ERR_REASON_PANIC => {
            let (message, stack_trace) = decode_panic_details(details);
            CadenceError::Panic(PanicError::new(message, stack_trace))
        }
        ERR_REASON_GENERIC => CadenceError::Generic(GenericError::new(
            String::from_utf8_lossy(details).into_owned(),
        )),
        ERR_REASON_CANCELED => CadenceError::Canceled(CanceledError::new(details.to_vec())),
        // Any other reason is a custom error (Go's `default` branch).
        _ => CadenceError::Custom(CustomError::new(reason, details.to_vec())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_encode_json_values_matches_go_encoder_framing() {
        // Go's json.Encoder.Encode writes each value compactly with a trailing '\n'.
        let bytes = encode_json_values(&["hello", "world"]).unwrap();
        assert_eq!(bytes, b"\"hello\"\n\"world\"\n");

        let single = encode_json_values(&["only"]).unwrap();
        assert_eq!(single, b"\"only\"\n");
    }

    #[test]
    fn test_panic_details_round_trip() {
        let bytes = encode_json_values(&["boom", "stack\nframe"]).unwrap();
        let (msg, st) = decode_panic_details(&bytes);
        assert_eq!(msg, "boom");
        assert_eq!(st, "stack\nframe");
    }

    #[test]
    fn test_decode_panic_details_missing_values_are_empty() {
        let (msg, st) = decode_panic_details(b"");
        assert_eq!(msg, "");
        assert_eq!(st, "");
        let (msg, st) = decode_panic_details(b"\"only\"\n");
        assert_eq!(msg, "only");
        assert_eq!(st, "");
    }

    #[test]
    fn test_encode_generic_uses_raw_string_details() {
        let (reason, details) =
            encode_error_details(&CadenceError::Generic(GenericError::new("kaboom"))).unwrap();
        assert_eq!(reason, ERR_REASON_GENERIC);
        assert_eq!(details, b"kaboom");
    }

    #[test]
    fn test_encode_panic_carries_message_and_stack_separately() {
        let (reason, details) =
            encode_error_details(&CadenceError::Panic(PanicError::new("msg", "stk"))).unwrap();
        assert_eq!(reason, ERR_REASON_PANIC);
        assert_eq!(details, b"\"msg\"\n\"stk\"\n");
    }

    #[test]
    fn test_encode_timeout_reason_carries_type() {
        for tt in [
            TimeoutType::StartToClose,
            TimeoutType::ScheduleToStart,
            TimeoutType::ScheduleToClose,
            TimeoutType::Heartbeat,
        ] {
            let (reason, _) = encode_error_details(&CadenceError::Timeout(TimeoutError::new(
                tt,
                Vec::new(),
                Vec::new(),
            )))
            .unwrap();
            assert_eq!(reason, format!("cadenceInternal:Timeout {tt}"));
        }
    }

    #[test]
    fn test_construct_error_reconstructs_each_timeout_type() {
        for tt in [
            TimeoutType::StartToClose,
            TimeoutType::ScheduleToStart,
            TimeoutType::ScheduleToClose,
            TimeoutType::Heartbeat,
        ] {
            let reason = format!("cadenceInternal:Timeout {tt}");
            match construct_error(&reason, b"") {
                CadenceError::Timeout(err) => assert_eq!(err.timeout_type(), tt),
                other => panic!("expected timeout, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_construct_error_bare_timeout_falls_back_to_start_to_close() {
        match construct_error("cadenceInternal:Timeout", b"") {
            CadenceError::Timeout(err) => {
                assert_eq!(err.timeout_type(), TimeoutType::StartToClose)
            }
            other => panic!("expected timeout, got {other:?}"),
        }
    }

    #[test]
    fn test_construct_error_maps_reasons_to_typed_variants() {
        assert!(matches!(
            construct_error(ERR_REASON_PANIC, b"\"m\"\n\"s\"\n"),
            CadenceError::Panic(_)
        ));
        assert!(matches!(
            construct_error(ERR_REASON_GENERIC, b"boom"),
            CadenceError::Generic(_)
        ));
        assert!(matches!(
            construct_error(ERR_REASON_CANCELED, b""),
            CadenceError::Canceled(_)
        ));
        match construct_error("MyCustomReason", b"{\"a\":1}\n") {
            CadenceError::Custom(err) => {
                assert_eq!(err.reason(), "MyCustomReason");
                assert_eq!(err.details(), b"{\"a\":1}\n");
            }
            other => panic!("expected custom, got {other:?}"),
        }
    }

    #[test]
    fn test_generic_reason_round_trips_byte_for_byte() {
        let original = CadenceError::Generic(GenericError::new("some failure"));
        let (reason, details) = encode_error_details(&original).unwrap();
        match construct_error(&reason, &details) {
            CadenceError::Generic(err) => assert_eq!(err.message(), "some failure"),
            other => panic!("expected generic, got {other:?}"),
        }
    }

    #[test]
    fn test_panic_reason_round_trips_byte_for_byte() {
        let original = CadenceError::Panic(PanicError::new("the message", "the stack"));
        let (reason, details) = encode_error_details(&original).unwrap();
        assert_eq!(reason, ERR_REASON_PANIC);
        assert_eq!(details, b"\"the message\"\n\"the stack\"\n");
        match construct_error(&reason, &details) {
            CadenceError::Panic(err) => {
                assert_eq!(err.message(), "the message");
                assert_eq!(err.stack_trace(), "the stack");
            }
            other => panic!("expected panic, got {other:?}"),
        }
    }

    #[test]
    fn test_custom_reason_with_typed_details_round_trips() {
        // An activity's typed detail value, JSON-framed as Go's NewCustomError would.
        #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
        struct Detail {
            code: i32,
            note: String,
        }
        let detail = Detail {
            code: 7,
            note: "nope".to_string(),
        };
        let details = encode_json_values(&[&detail]).unwrap();
        let (reason, wire_details) =
            encode_error_details(&CadenceError::Custom(CustomError::new("BizError", details)))
                .unwrap();
        assert_eq!(reason, "BizError");

        match construct_error(&reason, &wire_details) {
            CadenceError::Custom(err) => {
                assert_eq!(err.reason(), "BizError");
                // The opaque details decode back to the typed value.
                let mut iter =
                    serde_json::Deserializer::from_slice(err.details()).into_iter::<Detail>();
                let decoded = iter.next().unwrap().unwrap();
                assert_eq!(decoded, detail);
            }
            other => panic!("expected custom, got {other:?}"),
        }
    }
}
