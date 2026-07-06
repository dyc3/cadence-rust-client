//! Local activity execution support for workflows.
//!
//! Local activities are short-lived operations executed synchronously in the workflow
//! worker process without scheduling through the Cadence server. They are recorded in
//! workflow history as `MarkerRecorded` events for deterministic replay.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crabdance_core::{DataConverter, DataConverterExt, EncodingError};

/// Marker name for local activities in workflow history
pub const LOCAL_ACTIVITY_MARKER_NAME: &str = "LocalActivity";

/// Local activity marker data structure.
///
/// Serialized and stored in workflow history as a marker to support
/// deterministic replay of local-activity results.
///
/// The field order, JSON tags and byte encoding mirror Go's
/// `localActivityMarkerData` (`cadence-go-client/internal/internal_event_handlers.go`)
/// exactly, so markers recorded by this client are replayable by a Go worker and
/// vice versa (issue #107):
///
/// - Fields carry Go's camelCase JSON names (`activityId`, `resultJson`, …) and
///   Go's `omitempty` behaviour (empty scalars are omitted; `replayTime` — a
///   `time.Time` in Go — is always emitted).
/// - `resultJson`/`errJson` are the raw payload bytes encoded as a JSON *string*
///   (Go's `string([]byte)`), not serde's default numeric array or a base64 blob.
/// - `replayTime` is Go's RFC3339Nano `time.Time` rendering (`…Z`, trailing
///   fractional zeros trimmed).
/// - `backoff` is a `time.Duration`, i.e. an integer nanosecond count.
///
/// # Back-compat
///
/// Markers recorded by earlier Rust versions used snake_case field names, numeric
/// byte arrays for `result_json`/`err_json` and an integer-seconds `replay_time`.
/// Those are **not** decodable by this struct; a worker replaying a history
/// recorded by a pre-#107 Rust client will treat the marker as absent. This is an
/// accepted one-time break for a pre-1.0 client — the wire format now matches Go,
/// which is the source of truth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalActivityMarkerData {
    /// Unique identifier for this local activity execution
    #[serde(
        rename = "activityId",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub activity_id: String,

    /// Type/name of the activity
    #[serde(
        rename = "activityType",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub activity_type: String,

    /// Error reason if the activity failed
    #[serde(rename = "errReason", default, skip_serializing_if = "Option::is_none")]
    pub err_reason: Option<String>,

    /// Serialized error details if the activity failed. Encoded as a JSON string
    /// (Go's `string(errDetails)`), not a numeric byte array.
    #[serde(
        rename = "errJson",
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_bytes_as_string"
    )]
    pub err_json: Option<Vec<u8>>,

    /// Serialized result if the activity succeeded. Encoded as a JSON string
    /// (Go's `string(lar.result)`), not a numeric byte array.
    #[serde(
        rename = "resultJson",
        default,
        skip_serializing_if = "Option::is_none",
        with = "opt_bytes_as_string"
    )]
    pub result_json: Option<Vec<u8>>,

    /// Timestamp when the activity completed (for deterministic replay). Rendered
    /// as Go's RFC3339Nano `time.Time`; always present.
    #[serde(rename = "replayTime", with = "go_time")]
    pub replay_time: DateTime<Utc>,

    /// Current attempt number (starting from 0)
    #[serde(rename = "attempt", default, skip_serializing_if = "is_zero_i32")]
    pub attempt: i32,

    /// Retry backoff before the next attempt would have run, as a `time.Duration`
    /// nanosecond count (Go's `backoff`).
    #[serde(rename = "backoff", default, skip_serializing_if = "is_zero_i64")]
    pub backoff_nanos: i64,
}

fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

/// Serde adapter for the `resultJson`/`errJson` fields: represent an optional
/// byte payload as a JSON *string* — matching Go's `string([]byte)` conversion —
/// instead of serde's default numeric byte array. Bytes are interpreted as UTF-8
/// (lossily on serialize, mirroring Go's marshalling of an invalid `string`).
mod opt_bytes_as_string {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(bytes) => s.serialize_str(&String::from_utf8_lossy(bytes)),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Vec<u8>>, D::Error> {
        Ok(Option::<String>::deserialize(d)?.map(String::into_bytes))
    }
}

/// Serde adapter for `replayTime`: render/parse Go's `time.Time` JSON exactly
/// (RFC3339Nano — UTC `Z` suffix, trailing fractional-second zeros trimmed).
/// chrono's default serialization would emit a `+00:00` offset and fixed-width
/// fractions, which would not byte-match a Go-produced marker.
mod go_time {
    use chrono::{DateTime, Utc};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(dt: &DateTime<Utc>, s: S) -> Result<S::Ok, S::Error> {
        let secs = dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        let nanos = dt.timestamp_subsec_nanos();
        let rendered = if nanos == 0 {
            format!("{secs}Z")
        } else {
            let mut frac = format!("{nanos:09}");
            while frac.ends_with('0') {
                frac.pop();
            }
            format!("{secs}.{frac}Z")
        };
        s.serialize_str(&rendered)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DateTime<Utc>, D::Error> {
        let raw = String::deserialize(d)?;
        DateTime::parse_from_rfc3339(&raw)
            .map(|dt| dt.with_timezone(&Utc))
            .map_err(serde::de::Error::custom)
    }
}

impl LocalActivityMarkerData {
    /// Create a new marker data for a successful local activity execution
    pub fn success(
        activity_id: String,
        activity_type: String,
        result_json: Vec<u8>,
        replay_time: DateTime<Utc>,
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
            backoff_nanos: 0,
        }
    }

    /// Create a new marker data for a failed local activity execution.
    ///
    /// `backoff` is the retry backoff that was still outstanding when the activity
    /// gave up (recorded so replay can resume retry state, matching Go).
    pub fn failure(
        activity_id: String,
        activity_type: String,
        err_reason: String,
        err_json: Option<Vec<u8>>,
        replay_time: DateTime<Utc>,
        attempt: i32,
        backoff: Option<Duration>,
    ) -> Self {
        Self {
            activity_id,
            activity_type,
            result_json: None,
            err_reason: Some(err_reason),
            err_json,
            replay_time,
            attempt,
            backoff_nanos: backoff
                .map(|d| d.as_nanos().min(i64::MAX as u128) as i64)
                .unwrap_or(0),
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

/// Convert marker data to a result for returning to workflow.
///
/// A failed marker carries the Go-scheme `(errReason, errJson)` pair recorded on
/// failure (Go's `localActivityMarkerData.ErrReason`/`ErrJSON`, built from
/// `getErrorDetails`). Replay reconstructs the typed error from that pair via
/// [`crabdance_core::construct_error`] — Go's `constructError` — and surfaces it
/// as the same [`crate::future::ActivityFailureInfo`] the live execution path
/// produced, so a failed local activity round-trips (reason and structured
/// details preserved) rather than leaking the raw internal reason string as the
/// message.
pub fn marker_data_to_result(
    data: LocalActivityMarkerData,
) -> Result<Vec<u8>, crate::future::WorkflowError> {
    if let Some(result) = data.result_json {
        Ok(result)
    } else if let Some(reason) = data.err_reason {
        let details = data.err_json.unwrap_or_default();
        // A cancelled local activity (Go records a `CanceledError` marker when the
        // running attempt's context is cancelled, `internal_event_handlers.go`)
        // must round-trip to `WorkflowError::Cancelled`, not a generic
        // `ActivityFailed(Cancelled)`: only `Cancelled` satisfies
        // `is_cancelled()`, so the workflow's `?` closes the execution with
        // `CancelWorkflowExecution` on replay exactly as the live cancel did.
        if matches!(
            crabdance_core::construct_error(&reason, &details),
            crabdance_core::CadenceError::Canceled(_)
        ) {
            let details = (!details.is_empty()).then_some(details);
            return Err(crate::future::WorkflowError::cancelled_with_details(
                details,
            ));
        }
        Err(crate::future::WorkflowError::ActivityFailed(
            reconstruct_activity_failure_info(&reason, &details),
        ))
    } else {
        Err(crate::future::WorkflowError::message(
            "Local activity marker has no result or error",
        ))
    }
}

/// Reconstruct the [`crate::future::ActivityFailureInfo`] a failed
/// local-activity marker represents from its Go-scheme `(reason, details)` pair.
///
/// This mirrors the live-execution mapping (the worker's
/// `activity_error_to_failure_info`): a marker recorded from a given
/// [`crate::future::ActivityError`] replays to the same failure classification,
/// message and structured details a Go peer would reconstruct via
/// `constructError`.
fn reconstruct_activity_failure_info(
    reason: &str,
    details: &[u8],
) -> crate::future::ActivityFailureInfo {
    use crate::future::{ActivityFailureInfo, ActivityFailureType, TimeoutType};

    use crabdance_core::{CadenceError, TimeoutType as CoreTimeoutType};

    let non_empty = |bytes: &[u8]| (!bytes.is_empty()).then(|| bytes.to_vec());

    match crabdance_core::construct_error(reason, details) {
        // Custom errors keep their caller-chosen reason and opaque details, and
        // are classified as application failures (Go's `NewCustomError`).
        CadenceError::Custom(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Application,
            message: err.reason().to_string(),
            details: non_empty(err.details()),
            retryable: false,
        },
        CadenceError::Canceled(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Cancelled,
            message: "Activity cancelled".to_string(),
            details: non_empty(err.details()),
            retryable: false,
        },
        CadenceError::Panic(err) => ActivityFailureInfo {
            failure_type: ActivityFailureType::Panic,
            message: err.message().to_string(),
            details: None,
            retryable: false,
        },
        CadenceError::Timeout(err) => {
            let timeout_type = match err.timeout_type() {
                CoreTimeoutType::StartToClose => TimeoutType::StartToClose,
                CoreTimeoutType::ScheduleToStart => TimeoutType::ScheduleToStart,
                CoreTimeoutType::ScheduleToClose => TimeoutType::ScheduleToClose,
                CoreTimeoutType::Heartbeat => TimeoutType::Heartbeat,
            };
            ActivityFailureInfo {
                failure_type: ActivityFailureType::Timeout(timeout_type),
                message: format!("Activity timed out: {}", err.timeout_type()),
                details: None,
                retryable: false,
            }
        }
        // Everything else (Go's generic failure) surfaces as an execution
        // failure carrying the original message.
        other => ActivityFailureInfo {
            failure_type: ActivityFailureType::ExecutionFailed,
            message: match &other {
                CadenceError::Generic(err) => err.message().to_string(),
                _ => other.to_string(),
            },
            details: None,
            retryable: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use chrono::{DateTime, Utc};

    use crabdance_core::JsonDataConverter;

    /// Build a UTC timestamp from whole seconds since the epoch (test helper).
    fn ts(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(secs, 0).expect("valid timestamp")
    }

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
            ts(1234567890),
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
            ts(1234567890),
            2,
            None,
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
            ts(1234567890),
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
        let marker = LocalActivityMarkerData::success(
            "a".to_string(),
            "T".to_string(),
            b"r".to_vec(),
            ts(0),
            0,
        );

        let encoded =
            encode_local_activity_marker(converter.as_ref(), &marker).expect("Failed to encode");

        // The custom converter was reached, and its sentinel byte is present.
        assert_eq!(converter.calls.load(Ordering::SeqCst), 1);
        assert_eq!(encoded.first(), Some(&0xFEu8));
    }

    #[test]
    fn test_encode_marker_default_converter_byte_parity() {
        let marker = LocalActivityMarkerData::success(
            "a".to_string(),
            "T".to_string(),
            b"r".to_vec(),
            ts(7),
            0,
        );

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
        let marker = LocalActivityMarkerData::success(
            "a".to_string(),
            "T".to_string(),
            b"r".to_vec(),
            ts(3),
            1,
        );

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
        let marker = LocalActivityMarkerData::success(
            "a".to_string(),
            "T".to_string(),
            b"r".to_vec(),
            ts(0),
            0,
        );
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
            ts(0),
            0,
        );

        let result = marker_data_to_result(marker);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), b"success");
    }

    #[test]
    fn test_cancelled_local_activity_marker_round_trips_to_cancelled() {
        // A cancelled local activity records a `CanceledError` marker (Go's
        // errReasonCanceled). It must round-trip to `WorkflowError::Cancelled`, not
        // a generic activity failure: only `Cancelled` satisfies `is_cancelled()`,
        // so the workflow's `?` closes the execution with `CancelWorkflowExecution`
        // on replay exactly as it did live.
        let marker = LocalActivityMarkerData::failure(
            "la-cancel".to_string(),
            "MyLocalActivity".to_string(),
            crabdance_core::ERR_REASON_CANCELED.to_string(),
            Some(b"cancel-details".to_vec()),
            ts(7),
            0,
            None,
        );

        let encoded =
            encode_local_activity_marker(&JsonDataConverter, &marker).expect("encode marker");
        let decoded = decode_local_activity_marker(&encoded).expect("decode marker");

        match marker_data_to_result(decoded) {
            Err(err) => {
                assert!(
                    err.is_cancelled(),
                    "a cancelled marker must resolve to a cancelled error, got {err:?}"
                );
                match err {
                    crate::future::WorkflowError::Cancelled { details } => {
                        assert_eq!(
                            details,
                            Some(b"cancel-details".to_vec()),
                            "cancel details must survive the marker round trip"
                        );
                    }
                    other => panic!("expected WorkflowError::Cancelled, got {other:?}"),
                }
            }
            Ok(_) => panic!("a cancelled marker must not decode as a successful result"),
        }
    }

    #[test]
    fn test_marker_data_to_result_failure() {
        let marker = LocalActivityMarkerData::failure(
            "test".to_string(),
            "Test".to_string(),
            "error occurred".to_string(),
            None,
            ts(0),
            1,
            None,
        );

        let result = marker_data_to_result(marker);
        assert!(result.is_err());
    }

    #[test]
    fn test_marker_serializes_to_go_json_shape() {
        // A successful marker must serialize byte-for-byte to the JSON a Go client
        // would emit for the equivalent `localActivityMarkerData`: camelCase field
        // names in struct-declaration order, `resultJson` as a JSON string (not a
        // numeric byte array), `replayTime` as RFC3339 with a `Z` suffix, `attempt`
        // present because it is non-zero, and `errReason`/`errJson`/`backoff`
        // omitted because they are empty/zero (Go's `omitempty`).
        let marker = LocalActivityMarkerData::success(
            "act-1".to_string(),
            "MyActivity".to_string(),
            br#"{"ok":true}"#.to_vec(),
            ts(1_619_863_200), // 2021-05-01T10:00:00Z
            2,
        );

        let encoded = serde_json::to_vec(&marker).expect("serialize");
        let expected = r#"{"activityId":"act-1","activityType":"MyActivity","resultJson":"{\"ok\":true}","replayTime":"2021-05-01T10:00:00Z","attempt":2}"#;
        assert_eq!(String::from_utf8(encoded).unwrap(), expected);
    }

    #[test]
    fn test_marker_round_trips_go_produced_json() {
        // Hand-constructed JSON exactly as a Go client's `encoding/json` would emit
        // for a failed local activity: `errReason`/`errJson` as strings, `backoff`
        // as an integer nanosecond count, `replayTime` in RFC3339Nano. Rust must
        // decode it and re-encode to the identical bytes (byte parity both ways).
        let go_json = r#"{"activityId":"act-9","activityType":"pkg.Retryable","errReason":"boom","errJson":"{\"detail\":1}","replayTime":"2021-05-01T10:00:00.5Z","attempt":3,"backoff":1500000000}"#;

        let decoded: LocalActivityMarkerData =
            serde_json::from_str(go_json).expect("decode Go JSON");
        assert_eq!(decoded.activity_id, "act-9");
        assert_eq!(decoded.activity_type, "pkg.Retryable");
        assert_eq!(decoded.err_reason.as_deref(), Some("boom"));
        assert_eq!(decoded.err_json, Some(br#"{"detail":1}"#.to_vec()));
        assert_eq!(decoded.attempt, 3);
        assert_eq!(decoded.backoff_nanos, 1_500_000_000);
        assert!(decoded.is_failure());
        // The 0.5s fractional replay time survived the RFC3339Nano round trip.
        assert_eq!(decoded.replay_time.timestamp_subsec_nanos(), 500_000_000);

        let re_encoded = serde_json::to_string(&decoded).expect("re-encode");
        assert_eq!(re_encoded, go_json);
    }
}
