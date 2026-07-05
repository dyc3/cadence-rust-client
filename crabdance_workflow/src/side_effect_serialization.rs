//! Serialization helpers for side effect, mutable side effect, and version
//! marker details.
//!
//! # Wire compatibility with the Go SDK
//!
//! Cadence records these markers' `details` as a **multi-value converter
//! stream**, not a single struct. The Go client builds them with
//! `encodeArgs(dc, []interface{}{...})` (`internal/internal_event_handlers.go`,
//! `internal/internal_decision_state_machine.go`), which routes through the
//! configured converter's variadic `ToData(value...)`. The Rust analogue is
//! [`crabdance_core::DataConverter::encode_values`] /
//! [`crabdance_core::DataConverter::decode_values`] (#130): every helper here
//! takes the configured converter and frames the marker details through it, so
//! a custom converter controls the outer framing exactly as a custom Go
//! converter does.
//!
//! For the default [`crabdance_core::JsonDataConverter`] that framing is Go's
//! `jsonEncoding.Marshal` — each value serialized as compact JSON and
//! terminated with a single `\n` (Go's `json.Encoder.Encode`), byte-identical
//! to [`crabdance_core::EncodedValues`] — so the marker `details` bytes compare
//! byte-for-byte with a Go peer and cross-client replay works:
//!
//! - **Side effect** — `[sideEffectID, result]`: `<id>\n"<base64(result)>"\n`.
//!   Go passes `result` as a `[]byte`, and `encoding/json` renders `[]byte` as a
//!   standard base64 string, so the result field is base64-encoded (not a JSON
//!   number array). Go's `sideEffectID` is an `int32`, so an id above
//!   `i32::MAX` is rejected with a deterministic error rather than emitting a
//!   marker a Go peer could not decode.
//! - **Mutable side effect** — `[id, string(data)]`: `"<id>"\n"<data>"\n`.
//!   Go converts the encoded value bytes to a `string` before framing, so the
//!   data field is a plain JSON string (the bytes interpreted as UTF-8), not
//!   base64.
//! - **Version** — `[changeID, version]`: `"<changeID>"\n<version>\n`.
//!
//! ## Deliberate cut-over (pre-1.0)
//!
//! Earlier revisions of this client wrapped the details in a single JSON struct
//! (`{"side_effect_id",...}`, `{"id",...}`, `{"change_id","version"}`), which is
//! **not** byte-compatible with Go. This module cuts over to the Go multi-value
//! framing unconditionally — there is no dual-format reader. This client is
//! pre-1.0, so histories recorded with the old struct envelope will not replay
//! against this version; that trade-off is accepted to gain Go interop (#106).
//!
//! A custom converter that does **not** override
//! `encode_values`/`decode_values` inherits the default Go-compatible JSON
//! stream framing, while its per-value encoding still applies to the
//! side-effect *result* / mutable *data* payload (which is
//! converter-encoded before it reaches this module) — matching a Go converter
//! that delegates its `ToData` framing to the default.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crabdance_core::DataConverter;

/// Encode side effect details (`[sideEffectID, result]`) for a history marker
/// through the configured converter, matching Go's
/// `encodeArgs(dc, []interface{}{sideEffectID, result})`.
///
/// Go's `sideEffectID` is an `int32`; an id above `i32::MAX` returns a
/// deterministic [`SideEffectError::SerializationError`] because the marker
/// would not be decodable by a Go peer.
pub fn encode_side_effect_details(
    converter: &dyn DataConverter,
    side_effect_id: u64,
    result: &[u8],
) -> Result<Vec<u8>, SideEffectError> {
    let side_effect_id = i32::try_from(side_effect_id).map_err(|_| {
        SideEffectError::SerializationError(format!(
            "side effect id {side_effect_id} exceeds i32::MAX ({}); side-effect ids must fit \
             Go's int32 sideEffectID for cross-client compatibility",
            i32::MAX
        ))
    })?;
    // Go frames the `[]byte` result as a base64 std string (encoding/json).
    let bytes = converter
        .encode_values(&[
            serde_json::json!(side_effect_id),
            serde_json::Value::String(STANDARD.encode(result)),
        ])
        .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(bytes)
}

/// Decode side effect details from a history marker through the configured
/// converter.
pub fn decode_side_effect_details(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(u64, Vec<u8>), SideEffectError> {
    let values = decode_two_values(converter, data)?;
    let side_effect_id: u64 = serde_json::from_value(values.0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let encoded_result: String = serde_json::from_value(values.1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let result = STANDARD
        .decode(encoded_result.as_bytes())
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((side_effect_id, result))
}

/// Encode mutable side effect details (`[id, string(data)]`) for a history
/// marker through the configured converter, matching Go's
/// `recordMutableSideEffect`.
pub fn encode_mutable_side_effect_details(
    converter: &dyn DataConverter,
    id: &str,
    result: &[u8],
) -> Result<Vec<u8>, SideEffectError> {
    // Go frames the data via `string(data)` — a JSON string of the bytes
    // interpreted as UTF-8 (lossy, matching Go's `string([]byte)` semantics for
    // the marshal step), not base64.
    let result_str = String::from_utf8_lossy(result).into_owned();
    let bytes = converter
        .encode_values(&[
            serde_json::Value::String(id.to_string()),
            serde_json::Value::String(result_str),
        ])
        .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(bytes)
}

/// Decode mutable side effect details from a history marker through the
/// configured converter.
pub fn decode_mutable_side_effect_details(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(String, Vec<u8>), SideEffectError> {
    let values = decode_two_values(converter, data)?;
    let id: String = serde_json::from_value(values.0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let result: String = serde_json::from_value(values.1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((id, result.into_bytes()))
}

/// Encode version marker details (`[changeID, version]`) for a history marker
/// through the configured converter, matching Go's `recordVersionMarker`.
pub fn encode_version_details(
    converter: &dyn DataConverter,
    change_id: &str,
    version: i32,
) -> Result<Vec<u8>, SideEffectError> {
    let bytes = converter
        .encode_values(&[
            serde_json::Value::String(change_id.to_string()),
            serde_json::json!(version),
        ])
        .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(bytes)
}

/// Decode version marker details from a history marker through the configured
/// converter.
///
/// This is the version *marker* payload (`[change_id, version]`), not the
/// `CadenceChangeVersion` search attribute — the latter deliberately stays plain
/// JSON (see `WorkflowContext::upsert_change_version_search_attribute`).
pub fn decode_version_details(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(String, i32), SideEffectError> {
    let values = decode_two_values(converter, data)?;
    let change_id: String = serde_json::from_value(values.0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let version: i32 = serde_json::from_value(values.1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((change_id, version))
}

/// Pull exactly two values out of a marker-details payload via the converter's
/// multi-value framing, defending against a converter that returns the wrong
/// arity.
fn decode_two_values(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(serde_json::Value, serde_json::Value), SideEffectError> {
    let values = converter
        .decode_values(data, 2)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let mut iter = values.into_iter();
    match (iter.next(), iter.next()) {
        (Some(first), Some(second)) => Ok((first, second)),
        _ => Err(SideEffectError::DeserializationError(
            "converter returned fewer than 2 marker detail values".to_string(),
        )),
    }
}

/// Errors that can occur during side effect marker (de)serialization.
#[derive(Debug, Clone)]
pub enum SideEffectError {
    SerializationError(String),
    DeserializationError(String),
}

impl std::fmt::Display for SideEffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SideEffectError::SerializationError(msg) => {
                write!(f, "Failed to serialize side effect: {}", msg)
            }
            SideEffectError::DeserializationError(msg) => {
                write!(f, "Failed to deserialize side effect: {}", msg)
            }
        }
    }
}

impl std::error::Error for SideEffectError {}

#[cfg(test)]
mod tests {
    use crabdance_core::{EncodingError, JsonDataConverter};

    use super::*;

    #[test]
    fn test_encode_decode_side_effect() {
        let id = 42u64;
        let result = b"test result".to_vec();
        let encoded = encode_side_effect_details(&JsonDataConverter, id, &result).unwrap();
        let (decoded_id, decoded_result) =
            decode_side_effect_details(&JsonDataConverter, &encoded).unwrap();

        assert_eq!(id, decoded_id);
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn test_encode_decode_mutable_side_effect() {
        let id = "my_mutable_id";
        let result = b"mutable result".to_vec();
        let encoded = encode_mutable_side_effect_details(&JsonDataConverter, id, &result).unwrap();
        let (decoded_id, decoded_result) =
            decode_mutable_side_effect_details(&JsonDataConverter, &encoded).unwrap();

        assert_eq!(id, decoded_id);
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn test_decode_invalid_data() {
        let invalid_data = b"not valid json";
        let result = decode_side_effect_details(&JsonDataConverter, invalid_data);
        assert!(result.is_err());
    }

    #[test]
    fn test_encode_decode_version() {
        let change_id = "my-feature-v2";
        let version = 42i32;
        let encoded = encode_version_details(&JsonDataConverter, change_id, version).unwrap();
        let (decoded_id, decoded_version) =
            decode_version_details(&JsonDataConverter, &encoded).unwrap();
        assert_eq!(change_id, decoded_id);
        assert_eq!(version, decoded_version);
    }

    #[test]
    fn test_decode_version_invalid_data() {
        let invalid_data = b"not valid json";
        let result = decode_version_details(&JsonDataConverter, invalid_data);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Byte-parity fixtures against Go's default data converter.
    //
    // These are the exact bytes `encodeArgs(defaultDataConverter, args)` emits:
    // each value as compact JSON terminated by a single `\n`, with a `[]byte`
    // rendered as a base64 std string and a `string(data)` as a plain JSON
    // string. Hand-derived from Go's `json.Encoder.Encode` semantics. They also
    // pin that routing through `DataConverter::encode_values` (#130) left the
    // default framing unchanged byte-for-byte.
    // -----------------------------------------------------------------------

    #[test]
    fn test_side_effect_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{int32(123), []byte{11,22,33}}).
        // base64.StdEncoding.EncodeToString([]byte{11,22,33}) == "CxYh".
        let bytes = encode_side_effect_details(&JsonDataConverter, 123, &[11, 22, 33]).unwrap();
        assert_eq!(bytes, b"123\n\"CxYh\"\n");
    }

    #[test]
    fn test_side_effect_details_empty_result_match_go() {
        // Go base64 of an empty []byte is the empty string.
        let bytes = encode_side_effect_details(&JsonDataConverter, 1, &[]).unwrap();
        assert_eq!(bytes, b"1\n\"\"\n");
    }

    #[test]
    fn test_mutable_side_effect_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{"cfg", string([]byte("\"v1\"\n"))}).
        // The inner data here is a converter-encoded value; string(...) is framed
        // as a JSON string with its `"` and `\n` escaped.
        let inner = b"\"v1\"\n";
        let bytes = encode_mutable_side_effect_details(&JsonDataConverter, "cfg", inner).unwrap();
        assert_eq!(bytes, b"\"cfg\"\n\"\\\"v1\\\"\\n\"\n");
    }

    #[test]
    fn test_version_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{"feature-flag-1", Version(3)}).
        let bytes = encode_version_details(&JsonDataConverter, "feature-flag-1", 3).unwrap();
        assert_eq!(bytes, b"\"feature-flag-1\"\n3\n");
    }

    #[test]
    fn test_side_effect_details_decode_go_produced_bytes() {
        // Decode a stream a Go worker would produce and recover both values.
        let go_bytes = b"123\n\"CxYh\"\n";
        let (id, result) = decode_side_effect_details(&JsonDataConverter, go_bytes).unwrap();
        assert_eq!(id, 123);
        assert_eq!(result, vec![11, 22, 33]);
    }

    #[test]
    fn test_mutable_side_effect_details_decode_go_produced_bytes() {
        let go_bytes = b"\"cfg\"\n\"\\\"v1\\\"\\n\"\n";
        let (id, result) =
            decode_mutable_side_effect_details(&JsonDataConverter, go_bytes).unwrap();
        assert_eq!(id, "cfg");
        assert_eq!(result, b"\"v1\"\n".to_vec());
    }

    #[test]
    fn test_version_details_decode_go_produced_bytes() {
        let go_bytes = b"\"feature-flag-1\"\n3\n";
        let (change_id, version) = decode_version_details(&JsonDataConverter, go_bytes).unwrap();
        assert_eq!(change_id, "feature-flag-1");
        assert_eq!(version, 3);
    }

    #[test]
    fn test_side_effect_round_trip_arbitrary_bytes() {
        // base64 round-trips arbitrary (non-UTF-8) result bytes losslessly.
        let result = vec![0x00, 0x01, 0xFF, 0xFE, b'{', b'\n'];
        let encoded = encode_side_effect_details(&JsonDataConverter, 7, &result).unwrap();
        let (id, decoded) = decode_side_effect_details(&JsonDataConverter, &encoded).unwrap();
        assert_eq!(id, 7);
        assert_eq!(decoded, result);
    }

    // -----------------------------------------------------------------------
    // Go int32 sideEffectID range constraint (#130).
    // -----------------------------------------------------------------------

    #[test]
    fn test_side_effect_id_at_i32_max_encodes() {
        let bytes = encode_side_effect_details(&JsonDataConverter, i32::MAX as u64, &[1]).unwrap();
        assert!(bytes.starts_with(b"2147483647\n"));
    }

    #[test]
    fn test_side_effect_id_beyond_i32_max_is_deterministic_error() {
        let err =
            encode_side_effect_details(&JsonDataConverter, i32::MAX as u64 + 1, &[1]).unwrap_err();
        match err {
            SideEffectError::SerializationError(msg) => {
                assert!(
                    msg.contains("exceeds i32::MAX"),
                    "unexpected message: {msg}"
                );
                assert!(msg.contains("2147483648"), "unexpected message: {msg}");
            }
            other => panic!("expected SerializationError, got {other:?}"),
        }
    }

    // -----------------------------------------------------------------------
    // Custom multi-value framing (#130): a converter that overrides
    // `encode_values`/`decode_values` controls the marker-details framing,
    // like a custom Go `DataConverter.ToData(value...)`.
    // -----------------------------------------------------------------------

    /// Frames multi-value payloads as a JSON array instead of the Go newline
    /// stream.
    struct ArrayFramingConverter;

    impl DataConverter for ArrayFramingConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, EncodingError> {
            JsonDataConverter.to_payload(value)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), EncodingError> {
            JsonDataConverter.deserialize_payload(data, f)
        }

        fn encode_values(&self, values: &[serde_json::Value]) -> Result<Vec<u8>, EncodingError> {
            serde_json::to_vec(values).map_err(|e| EncodingError::Serialization(e.to_string()))
        }

        fn decode_values(
            &self,
            data: &[u8],
            count: usize,
        ) -> Result<Vec<serde_json::Value>, EncodingError> {
            let values: Vec<serde_json::Value> = serde_json::from_slice(data)
                .map_err(|e| EncodingError::Deserialization(e.to_string()))?;
            if values.len() < count {
                return Err(EncodingError::Deserialization(format!(
                    "expected {count} encoded values, found {}",
                    values.len()
                )));
            }
            Ok(values.into_iter().take(count).collect())
        }
    }

    #[test]
    fn test_custom_converter_frames_all_marker_details() {
        let converter = ArrayFramingConverter;

        let side_effect = encode_side_effect_details(&converter, 5, &[9, 9]).unwrap();
        assert_eq!(side_effect, b"[5,\"CQk=\"]");
        let (id, result) = decode_side_effect_details(&converter, &side_effect).unwrap();
        assert_eq!((id, result), (5, vec![9, 9]));

        let mutable = encode_mutable_side_effect_details(&converter, "cfg", b"v1").unwrap();
        assert_eq!(mutable, b"[\"cfg\",\"v1\"]");
        let (id, result) = decode_mutable_side_effect_details(&converter, &mutable).unwrap();
        assert_eq!((id.as_str(), result), ("cfg", b"v1".to_vec()));

        let version = encode_version_details(&converter, "flag", 3).unwrap();
        assert_eq!(version, b"[\"flag\",3]");
        let decoded = decode_version_details(&converter, &version).unwrap();
        assert_eq!(decoded, ("flag".to_string(), 3));

        // The custom framing is not the default framing: the default converter
        // cannot decode it (a JSON array is a single value, not two).
        assert!(decode_side_effect_details(&JsonDataConverter, &side_effect).is_err());
        assert!(decode_version_details(&JsonDataConverter, &version).is_err());
    }
}
