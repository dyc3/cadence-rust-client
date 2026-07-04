//! Serialization helpers for side effect, mutable side effect, and version
//! marker details.
//!
//! # Wire compatibility with the Go SDK
//!
//! Cadence records these markers' `details` as a **multi-value converter
//! stream**, not a single struct. The Go client builds them with
//! `encodeArgs(dc, []interface{}{...})` (`internal/internal_event_handlers.go`,
//! `internal/internal_decision_state_machine.go`), which for the default
//! converter is `jsonEncoding.Marshal` — each value serialized as compact JSON
//! and terminated with a single `\n` (Go's `json.Encoder.Encode`). We reuse
//! [`crabdance_core::EncodedValues`], which produces that exact framing, so the
//! marker `details` bytes compare byte-for-byte with a Go peer and cross-client
//! replay works:
//!
//! - **Side effect** — `[sideEffectID, result]`: `<id>\n"<base64(result)>"\n`.
//!   Go passes `result` as a `[]byte`, and `encoding/json` renders `[]byte` as a
//!   standard base64 string, so the result field is base64-encoded (not a JSON
//!   number array).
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
//! The framing is always the default converter's Go-compatible JSON stream. A
//! custom [`crabdance_core::DataConverter`]'s multi-value framing is not applied
//! to these markers, because the object-safe `DataConverter` trait only exposes
//! single-value encode/decode. The side-effect *result* / mutable *data* payload
//! is still produced by the configured converter before it reaches this module,
//! so a custom converter's per-value encoding is preserved end-to-end; only the
//! outer `encodeArgs` framing is fixed to the default JSON stream.

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

use crabdance_core::EncodedValues;

/// Encode side effect details (`[sideEffectID, result]`) for a history marker,
/// byte-compatible with Go's `encodeArgs(dc, []interface{}{sideEffectID, result})`.
pub fn encode_side_effect_details(
    side_effect_id: u64,
    result: &[u8],
) -> Result<Vec<u8>, SideEffectError> {
    // Go frames the `[]byte` result as a base64 std string (encoding/json).
    let values = EncodedValues::encode(&[
        serde_json::json!(side_effect_id),
        serde_json::Value::String(STANDARD.encode(result)),
    ])
    .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(values.as_bytes().to_vec())
}

/// Decode side effect details from a history marker.
pub fn decode_side_effect_details(data: &[u8]) -> Result<(u64, Vec<u8>), SideEffectError> {
    let values = EncodedValues::new(data.to_vec());
    let side_effect_id: u64 = values
        .get(0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let encoded_result: String = values
        .get(1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let result = STANDARD
        .decode(encoded_result.as_bytes())
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((side_effect_id, result))
}

/// Encode mutable side effect details (`[id, string(data)]`) for a history
/// marker, byte-compatible with Go's `recordMutableSideEffect`.
pub fn encode_mutable_side_effect_details(
    id: &str,
    result: &[u8],
) -> Result<Vec<u8>, SideEffectError> {
    // Go frames the data via `string(data)` — a JSON string of the bytes
    // interpreted as UTF-8 (lossy, matching Go's `string([]byte)` semantics for
    // the marshal step), not base64.
    let result_str = String::from_utf8_lossy(result).into_owned();
    let values = EncodedValues::encode(&[
        serde_json::Value::String(id.to_string()),
        serde_json::Value::String(result_str),
    ])
    .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(values.as_bytes().to_vec())
}

/// Decode mutable side effect details from a history marker.
pub fn decode_mutable_side_effect_details(
    data: &[u8],
) -> Result<(String, Vec<u8>), SideEffectError> {
    let values = EncodedValues::new(data.to_vec());
    let id: String = values
        .get(0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let result: String = values
        .get(1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((id, result.into_bytes()))
}

/// Encode version marker details (`[changeID, version]`) for a history marker,
/// byte-compatible with Go's `recordVersionMarker`.
pub fn encode_version_details(change_id: &str, version: i32) -> Result<Vec<u8>, SideEffectError> {
    let values = EncodedValues::encode(&[
        serde_json::Value::String(change_id.to_string()),
        serde_json::json!(version),
    ])
    .map_err(|e| SideEffectError::SerializationError(e.to_string()))?;
    Ok(values.as_bytes().to_vec())
}

/// Decode version marker details from a history marker.
///
/// This is the version *marker* payload (`[change_id, version]`), not the
/// `CadenceChangeVersion` search attribute — the latter deliberately stays plain
/// JSON (see `WorkflowContext::upsert_change_version_search_attribute`).
pub fn decode_version_details(data: &[u8]) -> Result<(String, i32), SideEffectError> {
    let values = EncodedValues::new(data.to_vec());
    let change_id: String = values
        .get(0)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    let version: i32 = values
        .get(1)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((change_id, version))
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
    use super::*;

    #[test]
    fn test_encode_decode_side_effect() {
        let id = 42u64;
        let result = b"test result".to_vec();
        let encoded = encode_side_effect_details(id, &result).unwrap();
        let (decoded_id, decoded_result) = decode_side_effect_details(&encoded).unwrap();

        assert_eq!(id, decoded_id);
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn test_encode_decode_mutable_side_effect() {
        let id = "my_mutable_id";
        let result = b"mutable result".to_vec();
        let encoded = encode_mutable_side_effect_details(id, &result).unwrap();
        let (decoded_id, decoded_result) = decode_mutable_side_effect_details(&encoded).unwrap();

        assert_eq!(id, decoded_id);
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn test_decode_invalid_data() {
        let invalid_data = b"not valid json";
        let result = decode_side_effect_details(invalid_data);
        assert!(result.is_err());
    }

    #[test]
    fn test_encode_decode_version() {
        let change_id = "my-feature-v2";
        let version = 42i32;
        let encoded = encode_version_details(change_id, version).unwrap();
        let (decoded_id, decoded_version) = decode_version_details(&encoded).unwrap();
        assert_eq!(change_id, decoded_id);
        assert_eq!(version, decoded_version);
    }

    #[test]
    fn test_decode_version_invalid_data() {
        let invalid_data = b"not valid json";
        let result = decode_version_details(invalid_data);
        assert!(result.is_err());
    }

    // -----------------------------------------------------------------------
    // Byte-parity fixtures against Go's default data converter.
    //
    // These are the exact bytes `encodeArgs(defaultDataConverter, args)` emits:
    // each value as compact JSON terminated by a single `\n`, with a `[]byte`
    // rendered as a base64 std string and a `string(data)` as a plain JSON
    // string. Hand-derived from Go's `json.Encoder.Encode` semantics.
    // -----------------------------------------------------------------------

    #[test]
    fn test_side_effect_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{int32(123), []byte{11,22,33}}).
        // base64.StdEncoding.EncodeToString([]byte{11,22,33}) == "CxYh".
        let bytes = encode_side_effect_details(123, &[11, 22, 33]).unwrap();
        assert_eq!(bytes, b"123\n\"CxYh\"\n");
    }

    #[test]
    fn test_side_effect_details_empty_result_match_go() {
        // Go base64 of an empty []byte is the empty string.
        let bytes = encode_side_effect_details(1, &[]).unwrap();
        assert_eq!(bytes, b"1\n\"\"\n");
    }

    #[test]
    fn test_mutable_side_effect_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{"cfg", string([]byte("\"v1\"\n"))}).
        // The inner data here is a converter-encoded value; string(...) is framed
        // as a JSON string with its `"` and `\n` escaped.
        let inner = b"\"v1\"\n";
        let bytes = encode_mutable_side_effect_details("cfg", inner).unwrap();
        assert_eq!(bytes, b"\"cfg\"\n\"\\\"v1\\\"\\n\"\n");
    }

    #[test]
    fn test_version_details_match_go_golden_bytes() {
        // Go: encodeArgs(dc, []interface{}{"feature-flag-1", Version(3)}).
        let bytes = encode_version_details("feature-flag-1", 3).unwrap();
        assert_eq!(bytes, b"\"feature-flag-1\"\n3\n");
    }

    #[test]
    fn test_side_effect_details_decode_go_produced_bytes() {
        // Decode a stream a Go worker would produce and recover both values.
        let go_bytes = b"123\n\"CxYh\"\n";
        let (id, result) = decode_side_effect_details(go_bytes).unwrap();
        assert_eq!(id, 123);
        assert_eq!(result, vec![11, 22, 33]);
    }

    #[test]
    fn test_mutable_side_effect_details_decode_go_produced_bytes() {
        let go_bytes = b"\"cfg\"\n\"\\\"v1\\\"\\n\"\n";
        let (id, result) = decode_mutable_side_effect_details(go_bytes).unwrap();
        assert_eq!(id, "cfg");
        assert_eq!(result, b"\"v1\"\n".to_vec());
    }

    #[test]
    fn test_version_details_decode_go_produced_bytes() {
        let go_bytes = b"\"feature-flag-1\"\n3\n";
        let (change_id, version) = decode_version_details(go_bytes).unwrap();
        assert_eq!(change_id, "feature-flag-1");
        assert_eq!(version, 3);
    }

    #[test]
    fn test_side_effect_round_trip_arbitrary_bytes() {
        // base64 round-trips arbitrary (non-UTF-8) result bytes losslessly.
        let result = vec![0x00, 0x01, 0xFF, 0xFE, b'{', b'\n'];
        let encoded = encode_side_effect_details(7, &result).unwrap();
        let (id, decoded) = decode_side_effect_details(&encoded).unwrap();
        assert_eq!(id, 7);
        assert_eq!(decoded, result);
    }
}
