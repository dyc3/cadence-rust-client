//! Local activity execution support for workflows.
//!
//! Local activities are short-lived operations executed synchronously in the workflow
//! worker process without scheduling through the Cadence server. They are recorded in
//! workflow history as `MarkerRecorded` events for deterministic replay.

use serde::{Deserialize, Serialize};

use crabdance_core::{DataConverter, DataConverterExt, EncodingError};

/// Marker name for local activities in workflow history
pub const LOCAL_ACTIVITY_MARKER_NAME: &str = "LocalActivity";

/// Local activity marker data structure
///
/// This structure is serialized and stored in workflow history as a marker
/// to support deterministic replay of local activity results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalActivityMarkerData {
    /// Unique identifier for this local activity execution
    pub activity_id: String,

    /// Type/name of the activity
    pub activity_type: String,

    /// Serialized result if the activity succeeded
    pub result_json: Option<Vec<u8>>,

    /// Error reason if the activity failed
    pub err_reason: Option<String>,

    /// Serialized error details if the activity failed
    pub err_json: Option<Vec<u8>>,

    /// Timestamp when the activity completed (for deterministic replay)
    pub replay_time: i64,

    /// Current attempt number (starting from 0)
    pub attempt: i32,

    /// Backoff duration if retrying (in milliseconds)
    pub backoff_millis: Option<u64>,
}

impl LocalActivityMarkerData {
    /// Create a new marker data for a successful local activity execution
    pub fn success(
        activity_id: String,
        activity_type: String,
        result_json: Vec<u8>,
        replay_time: i64,
        attempt: i32,
    ) -> Self {
        Self {
            activity_id,
            activity_type,
            result_json: Some(result_json),
            err_reason: None,
            err_json: None,
            replay_time,
            attempt,
            backoff_millis: None,
        }
    }

    /// Create a new marker data for a failed local activity execution
    pub fn failure(
        activity_id: String,
        activity_type: String,
        err_reason: String,
        err_json: Option<Vec<u8>>,
        replay_time: i64,
        attempt: i32,
    ) -> Self {
        Self {
            activity_id,
            activity_type,
            result_json: None,
            err_reason: Some(err_reason),
            err_json,
            replay_time,
            attempt,
            backoff_millis: None,
        }
    }

    /// Check if this marker represents a successful execution
    pub fn is_success(&self) -> bool {
        self.result_json.is_some()
    }

    /// Check if this marker represents a failed execution
    pub fn is_failure(&self) -> bool {
        self.err_reason.is_some()
    }
}

/// Encode local activity marker data for storage in workflow history.
///
/// Routed through the configured [`DataConverter`] so a custom converter is
/// honoured and the Go-compatible framing from #51 (newline-delimited JSON, HTML
/// escaping) is applied. Serialization failures propagate as an [`EncodingError`]
/// instead of panicking.
pub fn encode_local_activity_marker(
    converter: &dyn DataConverter,
    data: &LocalActivityMarkerData,
) -> Result<Vec<u8>, EncodingError> {
    converter.encode(data)
}

/// Decode local activity marker data from workflow history.
///
/// Kept lenient (plain JSON) so histories recorded by older single-value clients
/// still replay; the Go-compatible encoder above only appends a trailing newline,
/// which `serde_json` tolerates as trailing whitespace.
pub fn decode_local_activity_marker(
    bytes: &[u8],
) -> Result<LocalActivityMarkerData, serde_json::Error> {
    serde_json::from_slice(bytes)
}

/// Decode local activity marker data through the configured [`DataConverter`].
///
/// Symmetric with [`encode_local_activity_marker`], which routes the whole
/// marker struct through the converter (since #99): a custom converter that
/// framed the marker on record is honoured on replay. Falls back to lenient
/// plain JSON ([`decode_local_activity_marker`]) when the converter cannot read
/// the bytes, so default-converter histories recorded before #99 (no trailing
/// newline) still replay.
pub fn decode_local_activity_marker_with(
    converter: &dyn DataConverter,
    bytes: &[u8],
) -> Result<LocalActivityMarkerData, EncodingError> {
    match converter.decode::<LocalActivityMarkerData>(bytes) {
        Ok(marker) => Ok(marker),
        Err(primary) => decode_local_activity_marker(bytes).map_err(|_| primary),
    }
}

/// Convert marker data to a result for returning to workflow
pub fn marker_data_to_result(
    data: LocalActivityMarkerData,
) -> Result<Vec<u8>, crate::future::WorkflowError> {
    use crate::future::{ActivityFailureInfo, ActivityFailureType};

    if let Some(result) = data.result_json {
        Ok(result)
    } else if let Some(reason) = data.err_reason {
        Err(crate::future::WorkflowError::ActivityFailed(
            ActivityFailureInfo {
                failure_type: ActivityFailureType::ExecutionFailed,
                message: reason,
                details: data.err_json,
                retryable: false,
            },
        ))
    } else {
        Err(crate::future::WorkflowError::message(
            "Local activity marker has no result or error",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crabdance_core::JsonDataConverter;

    /// A converter that counts every `to_payload` call and prefixes a sentinel
    /// byte, so a test can prove the marker path routed through it rather than
    /// `serde_json` directly.
    #[derive(Default)]
    struct CountingConverter {
        calls: AtomicUsize,
    }

    impl DataConverter for CountingConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, EncodingError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut buf = vec![0xFEu8];
            buf.extend_from_slice(&JsonDataConverter.to_payload(value)?);
            Ok(buf)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), EncodingError> {
            let inner = data.strip_prefix(&[0xFEu8]).unwrap_or(data);
            JsonDataConverter.deserialize_payload(inner, f)
        }
    }

    #[test]
    fn test_marker_data_success() {
        let marker = LocalActivityMarkerData::success(
            "test-activity-1".to_string(),
            "TestActivity".to_string(),
            b"result data".to_vec(),
            1234567890,
            0,
        );

        assert!(marker.is_success());
        assert!(!marker.is_failure());
        assert_eq!(marker.activity_id, "test-activity-1");
        assert_eq!(marker.activity_type, "TestActivity");
        assert_eq!(marker.result_json, Some(b"result data".to_vec()));
        assert_eq!(marker.err_reason, None);
    }

    #[test]
    fn test_marker_data_failure() {
        let marker = LocalActivityMarkerData::failure(
            "test-activity-2".to_string(),
            "TestActivity".to_string(),
            "Activity failed".to_string(),
            Some(b"error details".to_vec()),
            1234567890,
            2,
        );

        assert!(!marker.is_success());
        assert!(marker.is_failure());
        assert_eq!(marker.activity_id, "test-activity-2");
        assert_eq!(marker.err_reason, Some("Activity failed".to_string()));
        assert_eq!(marker.err_json, Some(b"error details".to_vec()));
        assert_eq!(marker.attempt, 2);
    }

    #[test]
    fn test_encode_decode_marker() {
        let original = LocalActivityMarkerData::success(
            "test-activity".to_string(),
            "TestActivity".to_string(),
            b"result".to_vec(),
            1234567890,
            0,
        );

        let encoded =
            encode_local_activity_marker(&JsonDataConverter, &original).expect("Failed to encode");
        let decoded = decode_local_activity_marker(&encoded).expect("Failed to decode");

        assert_eq!(decoded.activity_id, original.activity_id);
        assert_eq!(decoded.activity_type, original.activity_type);
        assert_eq!(decoded.result_json, original.result_json);
        assert_eq!(decoded.replay_time, original.replay_time);
    }

    #[test]
    fn test_encode_marker_routes_through_custom_converter() {
        let converter = Arc::new(CountingConverter::default());
        let marker =
            LocalActivityMarkerData::success("a".to_string(), "T".to_string(), b"r".to_vec(), 0, 0);

        let encoded =
            encode_local_activity_marker(converter.as_ref(), &marker).expect("Failed to encode");

        // The custom converter was reached, and its sentinel byte is present.
        assert_eq!(converter.calls.load(Ordering::SeqCst), 1);
        assert_eq!(encoded.first(), Some(&0xFEu8));
    }

    #[test]
    fn test_encode_marker_default_converter_byte_parity() {
        let marker =
            LocalActivityMarkerData::success("a".to_string(), "T".to_string(), b"r".to_vec(), 7, 0);

        let encoded =
            encode_local_activity_marker(&JsonDataConverter, &marker).expect("Failed to encode");

        // Go-compatible framing from #51: compact JSON followed by a single
        // newline (`json.Encoder.Encode`).
        let mut expected = serde_json::to_vec(&marker).unwrap();
        expected.push(b'\n');
        assert_eq!(encoded, expected);
    }

    #[test]
    fn test_decode_marker_with_custom_converter_round_trip() {
        let converter = CountingConverter::default();
        let marker =
            LocalActivityMarkerData::success("a".to_string(), "T".to_string(), b"r".to_vec(), 3, 1);

        // Encode with the custom converter (sentinel-framed, not plain JSON)...
        let encoded = encode_local_activity_marker(&converter, &marker).expect("encode");
        assert_eq!(encoded.first(), Some(&0xFEu8));
        // ...and the symmetric converter-aware decode reads it back.
        let decoded = decode_local_activity_marker_with(&converter, &encoded).expect("decode");

        assert_eq!(decoded.activity_id, marker.activity_id);
        assert_eq!(decoded.activity_type, marker.activity_type);
        assert_eq!(decoded.result_json, marker.result_json);
        assert_eq!(decoded.replay_time, marker.replay_time);
        assert_eq!(decoded.attempt, marker.attempt);
    }

    #[test]
    fn test_decode_marker_with_custom_converter_falls_back_to_plain_json() {
        // A marker recorded by the default converter (or an older client without
        // the trailing newline) must still decode when a custom converter is
        // configured on replay.
        let marker =
            LocalActivityMarkerData::success("a".to_string(), "T".to_string(), b"r".to_vec(), 0, 0);
        let plain = serde_json::to_vec(&marker).unwrap(); // no trailing newline

        let decoded = decode_local_activity_marker_with(&CountingConverter::default(), &plain)
            .expect("decode");
        assert_eq!(decoded.activity_id, marker.activity_id);
        assert_eq!(decoded.result_json, marker.result_json);
    }

    #[test]
    fn test_marker_data_to_result_success() {
        let marker = LocalActivityMarkerData::success(
            "test".to_string(),
            "Test".to_string(),
            b"success".to_vec(),
            0,
            0,
        );

        let result = marker_data_to_result(marker);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success");
    }

    #[test]
    fn test_marker_data_to_result_failure() {
        let marker = LocalActivityMarkerData::failure(
            "test".to_string(),
            "Test".to_string(),
            "error occurred".to_string(),
            None,
            0,
            1,
        );

        let result = marker_data_to_result(marker);
        assert!(result.is_err());
    }
}
