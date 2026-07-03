//! Serialization helpers for side effects
//!
//! This module provides encoding and decoding functions for side effect
//! and mutable side effect data stored in workflow history markers.

use serde::{Deserialize, Serialize};

use crabdance_core::{DataConverter, DataConverterExt};

/// Data structure for side effect marker details
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SideEffectDetails {
    pub side_effect_id: u64,
    pub result: Vec<u8>,
}

/// Data structure for mutable side effect marker details
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct MutableSideEffectDetails {
    pub id: String,
    pub result: Vec<u8>,
}

/// Data structure for version marker details
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct VersionDetails {
    pub change_id: String,
    pub version: i32,
}

/// Encode side effect details for storage in history marker
pub fn encode_side_effect_details(side_effect_id: u64, result: &[u8]) -> Vec<u8> {
    let details = SideEffectDetails {
        side_effect_id,
        result: result.to_vec(),
    };
    serde_json::to_vec(&details).expect("Failed to encode side effect details")
}

/// Decode side effect details from history marker
pub fn decode_side_effect_details(data: &[u8]) -> Result<(u64, Vec<u8>), SideEffectError> {
    let details: SideEffectDetails = serde_json::from_slice(data)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((details.side_effect_id, details.result))
}

/// Decode side effect details through the configured [`DataConverter`].
///
/// Symmetric with the encode side (which routes through the converter since
/// #99): a custom converter that framed the marker on record is honoured on
/// replay. Falls back to lenient plain JSON when the converter cannot read the
/// bytes, so default-converter histories recorded before #99 (compact JSON with
/// no trailing newline) still replay.
pub fn decode_side_effect_details_with(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(u64, Vec<u8>), SideEffectError> {
    match converter.decode::<SideEffectDetails>(data) {
        Ok(details) => Ok((details.side_effect_id, details.result)),
        Err(_) => decode_side_effect_details(data),
    }
}

/// Encode mutable side effect details for storage in history marker
pub fn encode_mutable_side_effect_details(id: &str, result: &[u8]) -> Vec<u8> {
    let details = MutableSideEffectDetails {
        id: id.to_string(),
        result: result.to_vec(),
    };
    serde_json::to_vec(&details).expect("Failed to encode mutable side effect details")
}

/// Decode mutable side effect details from history marker
pub fn decode_mutable_side_effect_details(
    data: &[u8],
) -> Result<(String, Vec<u8>), SideEffectError> {
    let details: MutableSideEffectDetails = serde_json::from_slice(data)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((details.id, details.result))
}

/// Decode mutable side effect details through the configured [`DataConverter`].
///
/// See [`decode_side_effect_details_with`] for the symmetry and back-compat
/// rationale.
pub fn decode_mutable_side_effect_details_with(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(String, Vec<u8>), SideEffectError> {
    match converter.decode::<MutableSideEffectDetails>(data) {
        Ok(details) => Ok((details.id, details.result)),
        Err(_) => decode_mutable_side_effect_details(data),
    }
}

/// Encode version details for storage in history marker
pub fn encode_version_details(change_id: &str, version: i32) -> Vec<u8> {
    let details = VersionDetails {
        change_id: change_id.to_string(),
        version,
    };
    serde_json::to_vec(&details).expect("Failed to encode version details")
}

/// Decode version details from history marker
pub fn decode_version_details(data: &[u8]) -> Result<(String, i32), SideEffectError> {
    let details: VersionDetails = serde_json::from_slice(data)
        .map_err(|e| SideEffectError::DeserializationError(e.to_string()))?;
    Ok((details.change_id, details.version))
}

/// Decode version-marker details through the configured [`DataConverter`].
///
/// This is the version *marker* payload (`{change_id, version}`), not the
/// `CadenceChangeVersion` search attribute — the latter deliberately stays plain
/// JSON (see `WorkflowContext::upsert_change_version_search_attribute`). See
/// [`decode_side_effect_details_with`] for the symmetry and back-compat
/// rationale.
pub fn decode_version_details_with(
    converter: &dyn DataConverter,
    data: &[u8],
) -> Result<(String, i32), SideEffectError> {
    match converter.decode::<VersionDetails>(data) {
        Ok(details) => Ok((details.change_id, details.version)),
        Err(_) => decode_version_details(data),
    }
}

/// Errors that can occur during side effect operations
#[derive(Debug, Clone)]
pub enum SideEffectError {
    DeserializationError(String),
}

impl std::fmt::Display for SideEffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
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
        let encoded = encode_side_effect_details(id, &result);
        let (decoded_id, decoded_result) = decode_side_effect_details(&encoded).unwrap();

        assert_eq!(id, decoded_id);
        assert_eq!(result, decoded_result);
    }

    #[test]
    fn test_encode_decode_mutable_side_effect() {
        let id = "my_mutable_id";
        let result = b"mutable result".to_vec();
        let encoded = encode_mutable_side_effect_details(id, &result);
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
        let encoded = encode_version_details(change_id, version);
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

    /// A converter that wraps JSON behind a sentinel prefix byte, so a test can
    /// prove the `_with` decoders honour a fully custom (non-plain-JSON) framing.
    struct FramedConverter;

    impl DataConverter for FramedConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, crabdance_core::EncodingError> {
            let mut out = vec![0xFEu8];
            out.extend(crabdance_core::JsonDataConverter.to_payload(value)?);
            Ok(out)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), crabdance_core::EncodingError> {
            let inner = data.strip_prefix(&[0xFEu8]).ok_or_else(|| {
                crabdance_core::EncodingError::Deserialization("missing frame".to_string())
            })?;
            crabdance_core::JsonDataConverter.deserialize_payload(inner, f)
        }
    }

    #[test]
    fn test_decode_side_effect_with_custom_converter_round_trip() {
        let details = SideEffectDetails {
            side_effect_id: 9,
            result: vec![1, 2, 3],
        };
        let framed = FramedConverter.encode(&details).unwrap();
        assert_eq!(framed.first(), Some(&0xFEu8));

        let (id, result) = decode_side_effect_details_with(&FramedConverter, &framed).unwrap();
        assert_eq!(id, 9);
        assert_eq!(result, vec![1, 2, 3]);
    }

    #[test]
    fn test_decode_side_effect_with_falls_back_to_plain_json() {
        // Bytes recorded by the default converter (no custom framing) must still
        // decode even when a custom converter is configured.
        let plain = encode_side_effect_details(7, &[4, 5]);
        let (id, result) = decode_side_effect_details_with(&FramedConverter, &plain).unwrap();
        assert_eq!(id, 7);
        assert_eq!(result, vec![4, 5]);
    }

    #[test]
    fn test_decode_mutable_and_version_with_fall_back_to_plain_json() {
        let mutable = encode_mutable_side_effect_details("m", &[8]);
        let (id, result) =
            decode_mutable_side_effect_details_with(&FramedConverter, &mutable).unwrap();
        assert_eq!(id, "m");
        assert_eq!(result, vec![8]);

        let version = encode_version_details("flag", 4);
        let (change_id, v) = decode_version_details_with(&FramedConverter, &version).unwrap();
        assert_eq!(change_id, "flag");
        assert_eq!(v, 4);
    }
}
