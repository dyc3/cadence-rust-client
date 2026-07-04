//! Serialization framework for Cadence.
//!
//! This module provides traits and types for encoding and decoding data
//! passed to and from the Cadence server.
//!
//! # Wire compatibility with the Go SDK
//!
//! The default [`JsonDataConverter`] is byte-compatible with the Go SDK's
//! `defaultDataConverter` (`internal/encoding.go`, `internal/encoded.go`):
//!
//! - **Newline-delimited stream.** N values are encoded as concatenated compact
//!   JSON, each followed by a single `\n` (Go's `json.Encoder.Encode`). A single
//!   value therefore also carries a trailing newline, which is what makes marker
//!   payloads compare byte-for-byte with a Go peer. Decoding is lenient — a
//!   trailing newline is optional, so payloads written by older single-value
//!   clients still decode.
//! - **Raw `[]byte` passthrough.** A lone byte-string argument is carried raw,
//!   without JSON wrapping, in both directions (see the crate-internal
//!   `go_json` module). In Rust the byte-string carrier is any type that
//!   serializes via `serialize_bytes` (e.g. `serde_bytes`); a plain `Vec<u8>`
//!   serializes as a JSON number array, exactly as it would in Go without the
//!   `[]byte` type.
//! - **HTML escaping.** Go escapes `<`, `>`, `&`, U+2028 and U+2029; this
//!   converter matches it (`go_json::GoCompatFormatter`).

use serde::{de::DeserializeOwned, Serialize};
use std::fmt;

use crate::go_json;

/// The seam for serializing workflow and activity payloads.
///
/// A single `DataConverter` is configured on both the client and the worker.
/// Cadence carries no per-payload encoding tag, so both sides must agree on the
/// converter out of band — see `CONTEXT.md`.
///
/// This trait is object-safe so it can be stored as `Arc<dyn DataConverter>`.
/// The generic, ergonomic `encode`/`decode` live on the [`DataConverterExt`]
/// extension trait, which is blanket-implemented for every converter.
pub trait DataConverter: Send + Sync {
    /// Serialize a type-erased value to its payload bytes.
    fn to_payload(&self, value: &dyn erased_serde::Serialize) -> Result<Vec<u8>, EncodingError>;

    /// Open a type-erased deserializer over payload bytes and hand it to `f`.
    ///
    /// Control is inverted (rather than returning the deserializer) because a
    /// `serde_json::Deserializer` implements `Deserializer` only through `&mut`,
    /// so it cannot be boxed and returned. The caller — which knows the concrete
    /// target type — drives deserialization inside `f` (see
    /// [`DataConverterExt::decode`]).
    fn deserialize_payload<'de>(
        &self,
        data: &'de [u8],
        f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
    ) -> Result<(), EncodingError>;

    /// Encode multiple values into a single multi-value payload — the outer
    /// framing of Go's variadic `DataConverter.ToData(value...)`, which
    /// `encodeArgs` applies to side-effect / mutable-side-effect / version
    /// marker details (`internal/internal_event_handlers.go`). Overriding this
    /// lets a custom converter control the marker-details framing exactly as a
    /// custom Go converter does.
    ///
    /// The default implementation is the Go default converter's newline-
    /// delimited JSON stream — each value as compact JSON followed by a single
    /// `\n` — byte-identical to [`EncodedValues::encode`].
    ///
    /// # Value carrier is deliberately `serde_json::Value` (#145)
    ///
    /// The multi-value seam hands converters pre-rendered JSON values (byte
    /// payloads such as the side-effect result arrive as their JSON rendering,
    /// e.g. base64 strings), matching the object-safe style of the rest of this
    /// trait. A custom converter therefore controls the *outer framing* but not
    /// the per-value representation. This is a deliberate boundary: lifting it
    /// would require an erased-serde signature here and a redesign of every
    /// call site that today speaks `Value`, and no non-JSON converter consumer
    /// exists to justify that. Revisit only when a concrete converter needs
    /// non-JSON per-value bytes end-to-end.
    fn encode_values(&self, values: &[serde_json::Value]) -> Result<Vec<u8>, EncodingError> {
        let mut data = Vec::new();
        for value in values {
            go_json::write_value(&mut data, value)
                .map_err(|e| EncodingError::Serialization(e.to_string()))?;
            data.push(b'\n');
        }
        Ok(data)
    }

    /// Decode exactly `count` values from a multi-value payload — the
    /// counterpart of Go's `DataConverter.FromData(input, ptrs...)`, where the
    /// number of typed pointers fixes how many values are read.
    ///
    /// The default implementation reads the Go newline-delimited JSON stream
    /// produced by the default [`DataConverter::encode_values`]; like
    /// [`EncodedValues::get`], it tolerates a missing trailing newline and
    /// ignores any values beyond `count`.
    fn decode_values(
        &self,
        data: &[u8],
        count: usize,
    ) -> Result<Vec<serde_json::Value>, EncodingError> {
        let mut stream =
            serde_json::Deserializer::from_slice(data).into_iter::<serde_json::Value>();
        let mut out = Vec::with_capacity(count);
        while out.len() < count {
            match stream.next() {
                Some(Ok(value)) => out.push(value),
                Some(Err(e)) => return Err(EncodingError::Deserialization(e.to_string())),
                None => {
                    return Err(EncodingError::Deserialization(format!(
                        "expected {count} encoded values, found {}",
                        out.len()
                    )))
                }
            }
        }
        Ok(out)
    }
}

/// Generic ergonomics over any [`DataConverter`].
///
/// Kept separate from `DataConverter` because generic methods are not
/// object-safe. Blanket-implemented for every converter, so it is available on
/// `JsonDataConverter`, `&dyn DataConverter`, and `Arc<dyn DataConverter>` alike.
pub trait DataConverterExt {
    /// Encode a serializable value to payload bytes.
    fn encode<T: Serialize>(&self, value: &T) -> Result<Vec<u8>, EncodingError>;
    /// Decode payload bytes into a value of the requested type.
    fn decode<T: DeserializeOwned>(&self, data: &[u8]) -> Result<T, EncodingError>;
}

impl<C: DataConverter + ?Sized> DataConverterExt for C {
    fn encode<T: Serialize>(&self, value: &T) -> Result<Vec<u8>, EncodingError> {
        self.to_payload(value)
    }

    fn decode<T: DeserializeOwned>(&self, data: &[u8]) -> Result<T, EncodingError> {
        let mut out: Option<T> = None;
        self.deserialize_payload(data, &mut |de| {
            out = Some(erased_serde::deserialize::<T>(de)?);
            Ok(())
        })?;
        out.ok_or_else(|| EncodingError::Deserialization("converter produced no value".to_string()))
    }
}

/// Default JSON data converter — the production adapter at the `DataConverter` seam.
pub struct JsonDataConverter;

impl JsonDataConverter {
    pub fn new() -> Self {
        Self
    }
}

impl Default for JsonDataConverter {
    fn default() -> Self {
        Self::new()
    }
}

impl DataConverter for JsonDataConverter {
    fn to_payload(&self, value: &dyn erased_serde::Serialize) -> Result<Vec<u8>, EncodingError> {
        // Go's `ToData` carries a lone `[]byte` argument raw, without JSON
        // wrapping or a trailing newline.
        if let Some(raw) = go_json::extract_raw_bytes(value) {
            return Ok(raw);
        }
        let mut buf = Vec::new();
        go_json::write_value_erased(&mut buf, value)
            .map_err(|e| EncodingError::Serialization(e.to_string()))?;
        // `json.Encoder.Encode` terminates every value with a single newline.
        buf.push(b'\n');
        Ok(buf)
    }

    fn deserialize_payload<'de>(
        &self,
        data: &'de [u8],
        f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
    ) -> Result<(), EncodingError> {
        // The `RawAwareDeserializer` forwards to JSON, but hands a byte-string
        // target the payload raw — the decode side of Go's `[]byte` passthrough.
        // Reading a single value ignores any trailing newline, so payloads with
        // or without the Go framing both decode.
        let mut json = serde_json::Deserializer::from_slice(data);
        let mut raw_aware = go_json::RawAwareDeserializer::new(&mut json, data);
        let mut erased = <dyn erased_serde::Deserializer>::erase(&mut raw_aware);
        f(&mut erased).map_err(|e| EncodingError::Deserialization(e.to_string()))
    }
}

/// Encoding errors
#[derive(Debug, Clone, PartialEq)]
pub enum EncodingError {
    Serialization(String),
    Deserialization(String),
    UnsupportedEncoding(String),
}

impl fmt::Display for EncodingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EncodingError::Serialization(msg) => write!(f, "Serialization error: {}", msg),
            EncodingError::Deserialization(msg) => write!(f, "Deserialization error: {}", msg),
            EncodingError::UnsupportedEncoding(enc) => {
                write!(f, "Unsupported encoding: {}", enc)
            }
        }
    }
}

impl std::error::Error for EncodingError {}

/// Encoded value that can be decoded later
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedValue {
    data: Vec<u8>,
    encoding: Encoding,
}

impl EncodedValue {
    /// Create a new encoded value
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            encoding: Encoding::Json,
        }
    }

    /// Create from raw bytes with specified encoding
    pub fn with_encoding(data: Vec<u8>, encoding: Encoding) -> Self {
        Self { data, encoding }
    }

    /// Get the raw bytes
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Get the encoding type
    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Decode to a typed value
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, EncodingError> {
        match self.encoding {
            Encoding::Json => serde_json::from_slice(&self.data)
                .map_err(|e| EncodingError::Deserialization(e.to_string())),
            Encoding::Raw => Err(EncodingError::UnsupportedEncoding(
                "Cannot decode raw bytes".to_string(),
            )),
        }
    }

    /// Get length of encoded data
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Check if encoded data is empty
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Encoding types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Json,
    Raw,
}

/// Encoded values for one or more arguments — the Rust analogue of Go's
/// `encoded.Values` / `EncodedValues`.
///
/// The wire format is the Go SDK's newline-delimited JSON stream: each value is
/// compact JSON followed by a single `\n`. [`EncodedValues::encode`] produces
/// that framing, and [`EncodedValues::get`] pulls out an individual value by
/// position — so a payload written by a Go worker decodes value-by-value here
/// and vice versa.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedValues {
    data: Vec<u8>,
}

impl EncodedValues {
    /// Wrap already-encoded payload bytes.
    pub fn new(data: Vec<u8>) -> Self {
        Self { data }
    }

    /// Encode a homogeneous slice of values into the Go newline-delimited JSON
    /// stream (each value compact JSON + `\n`), byte-identical to Go's
    /// `jsonEncoding.Marshal`.
    ///
    /// For the single-argument raw-`[]byte` passthrough, encode through
    /// [`JsonDataConverter`] (or [`crate::encode`]) with a byte-string value
    /// instead — a multi-value stream never applies the raw special case, which
    /// matches Go (`len(r) == 1` guards it there too).
    pub fn encode<T: Serialize>(values: &[T]) -> Result<Self, EncodingError> {
        let mut data = Vec::new();
        for value in values {
            go_json::write_value(&mut data, value)
                .map_err(|e| EncodingError::Serialization(e.to_string()))?;
            data.push(b'\n');
        }
        Ok(Self { data })
    }

    /// Get raw bytes
    pub fn as_bytes(&self) -> &[u8] {
        &self.data
    }

    /// Whether any values are encoded (Go's `HasValues`).
    pub fn has_values(&self) -> bool {
        !self.data.is_empty()
    }

    /// Number of values in the stream.
    ///
    /// Counts by streaming over the concatenated JSON values; returns a
    /// deserialization error if the stream is malformed.
    pub fn count(&self) -> Result<usize, EncodingError> {
        let mut stream =
            serde_json::Deserializer::from_slice(&self.data).into_iter::<serde::de::IgnoredAny>();
        let mut n = 0;
        for item in &mut stream {
            item.map_err(|e| EncodingError::Deserialization(e.to_string()))?;
            n += 1;
        }
        Ok(n)
    }

    /// Decode the value at `index` (0-based) from the multi-value stream into
    /// `T`. Mirrors the positional semantics of Go's `Values.Get(...ptrs)`.
    ///
    /// Values ahead of `index` are skipped without being decoded, so each
    /// position may hold a different type — matching Go, where `Get` takes one
    /// typed pointer per position.
    pub fn get<T: DeserializeOwned>(&self, index: usize) -> Result<T, EncodingError> {
        // Locate the target value's byte range by streaming past the preceding
        // values as `IgnoredAny`, then decode just that slice as `T`.
        let mut stream =
            serde_json::Deserializer::from_slice(&self.data).into_iter::<serde::de::IgnoredAny>();
        let mut start = 0;
        let mut current = 0;
        while let Some(item) = stream.next() {
            item.map_err(|e| EncodingError::Deserialization(e.to_string()))?;
            let end = stream.byte_offset();
            if current == index {
                return serde_json::from_slice(&self.data[start..end])
                    .map_err(|e| EncodingError::Deserialization(e.to_string()));
            }
            start = end;
            current += 1;
        }
        Err(EncodingError::Deserialization(format!(
            "no encoded value at index {index}"
        )))
    }

    /// Decode the first value in the stream. Retained for callers that treat the
    /// payload as a single value; equivalent to `get(0)` but tolerant of a
    /// stream that carries additional trailing values.
    pub fn decode<T: DeserializeOwned>(&self) -> Result<T, EncodingError> {
        self.get(0)
    }
}

/// Convenience functions — encode/decode with the default JSON converter.
pub fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, EncodingError> {
    JsonDataConverter::new().encode(value)
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T, EncodingError> {
    JsonDataConverter::new().decode(data)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use serde::Deserialize;

    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct TestStruct {
        name: String,
        value: i32,
    }

    #[test]
    fn test_json_encode_decode() {
        let converter = JsonDataConverter::new();
        let original = TestStruct {
            name: "test".to_string(),
            value: 42,
        };

        let encoded = converter.encode(&original).unwrap();
        let decoded: TestStruct = converter.decode(&encoded).unwrap();

        assert_eq!(original, decoded);
    }

    /// A second adapter at the `DataConverter` seam, proving it is real and
    /// swappable: it wraps JSON with a sentinel framing byte and records every
    /// call. Tests in the worker use this to assert the macro/runtime path
    /// honours the *injected* converter rather than hardcoding JSON.
    #[derive(Default)]
    struct FakeConverter {
        encodes: AtomicUsize,
        decodes: AtomicUsize,
    }

    impl DataConverter for FakeConverter {
        fn to_payload(
            &self,
            value: &dyn erased_serde::Serialize,
        ) -> Result<Vec<u8>, EncodingError> {
            self.encodes.fetch_add(1, Ordering::SeqCst);
            let mut out = vec![0xFE];
            out.extend(JsonDataConverter.to_payload(value)?);
            Ok(out)
        }

        fn deserialize_payload<'de>(
            &self,
            data: &'de [u8],
            f: &mut dyn FnMut(&mut dyn erased_serde::Deserializer<'de>) -> erased_serde::Result<()>,
        ) -> Result<(), EncodingError> {
            self.decodes.fetch_add(1, Ordering::SeqCst);
            let inner = data.strip_prefix(&[0xFE]).ok_or_else(|| {
                EncodingError::Deserialization("missing FakeConverter frame".to_string())
            })?;
            JsonDataConverter.deserialize_payload(inner, f)
        }
    }

    #[test]
    fn test_seam_is_object_safe_and_swappable() {
        let fake = Arc::new(FakeConverter::default());
        // Stored and used purely as a trait object — the object-safety the seam exists for.
        let converter: Arc<dyn DataConverter> = fake.clone();

        let original = TestStruct {
            name: "seam".to_string(),
            value: 7,
        };
        let bytes = converter.encode(&original).unwrap();
        assert_eq!(bytes[0], 0xFE, "fake adapter framed the payload");

        let decoded: TestStruct = converter.decode(&bytes).unwrap();
        assert_eq!(original, decoded);

        assert_eq!(fake.encodes.load(Ordering::SeqCst), 1);
        assert_eq!(fake.decodes.load(Ordering::SeqCst), 1);

        // JSON adapter cannot read a payload written by the fake — confirms the
        // bytes really differ across adapters (a true seam, not a pass-through).
        let json: Arc<dyn DataConverter> = Arc::new(JsonDataConverter);
        assert!(json.decode::<TestStruct>(&bytes).is_err());
    }

    #[test]
    fn test_encoded_value() {
        let original = TestStruct {
            name: "test".to_string(),
            value: 42,
        };

        let data = encode(&original).unwrap();
        let encoded = EncodedValue::new(data);

        let decoded: TestStruct = encoded.decode().unwrap();
        assert_eq!(original, decoded);
    }

    // ---------------------------------------------------------------------
    // Go wire-compatibility tests.
    //
    // The golden fixtures below are hand-derived from Go's `json.Encoder`:
    // compact JSON, one trailing `\n` per value, with `<`, `>`, `&` and the
    // line/paragraph separators HTML-escaped. They are what
    // `defaultDataConverter.ToData` / `jsonEncoding.Marshal` emit.
    // ---------------------------------------------------------------------

    #[test]
    fn test_single_value_encode_has_trailing_newline_matching_go() {
        // Go: json.Encoder.Encode(42) -> "42\n".
        let bytes = encode(&42i32).unwrap();
        assert_eq!(bytes, b"42\n");

        // Go: json.Encoder.Encode("hi") -> "\"hi\"\n".
        let bytes = encode(&"hi").unwrap();
        assert_eq!(bytes, b"\"hi\"\n");
    }

    #[test]
    fn test_struct_encode_matches_go_golden_bytes() {
        let value = TestStruct {
            name: "test".to_string(),
            value: 42,
        };
        // Field order follows declaration order, matching Go struct order.
        let bytes = encode(&value).unwrap();
        assert_eq!(bytes, b"{\"name\":\"test\",\"value\":42}\n");
    }

    #[test]
    fn test_encode_html_characters_match_go_escaping() {
        // Go's encoder (SetEscapeHTML default) escapes < > & as < >
        // &, and always escapes U+2028 / U+2029.
        let bytes = encode(&"<a> & </a>").unwrap();
        assert_eq!(bytes, b"\"\\u003ca\\u003e \\u0026 \\u003c/a\\u003e\"\n");

        let bytes = encode(&"line\u{2028}sep\u{2029}end").unwrap();
        assert_eq!(bytes, "\"line\\u2028sep\\u2029end\"\n".as_bytes());
    }

    #[test]
    fn test_encode_control_chars_match_go_escaping() {
        // Go escapes backspace/form-feed as \u0008 / \u000c (not \b / \f).
        let bytes = encode(&"a\u{0008}b\u{000c}c").unwrap();
        assert_eq!(bytes, b"\"a\\u0008b\\u000cc\"\n");
        // Shorthand escapes Go and serde_json agree on.
        let bytes = encode(&"tab\tnl\nret\r").unwrap();
        assert_eq!(bytes, b"\"tab\\tnl\\nret\\r\"\n");
    }

    #[test]
    fn test_encoded_values_multi_value_matches_go_stream() {
        // Go: encode("hello", 42) -> "\"hello\"\n42\n".
        let values =
            EncodedValues::encode(&[serde_json::json!("hello"), serde_json::json!(42)]).unwrap();
        assert_eq!(values.as_bytes(), b"\"hello\"\n42\n");
        assert_eq!(values.count().unwrap(), 2);
        assert!(values.has_values());
    }

    #[test]
    fn test_encoded_values_decode_go_produced_stream_positionally() {
        // A stream a Go worker would produce for ("greeting", 7, {"name","value"}).
        let go_bytes = b"\"greeting\"\n7\n{\"name\":\"n\",\"value\":9}\n".to_vec();
        let values = EncodedValues::new(go_bytes);

        assert_eq!(values.count().unwrap(), 3);
        let s: String = values.get(0).unwrap();
        assert_eq!(s, "greeting");
        let n: i64 = values.get(1).unwrap();
        assert_eq!(n, 7);
        let obj: TestStruct = values.get(2).unwrap();
        assert_eq!(
            obj,
            TestStruct {
                name: "n".to_string(),
                value: 9,
            }
        );
        // Out-of-range access is an error, not a panic.
        assert!(values.get::<i64>(3).is_err());
    }

    #[test]
    fn test_encoded_values_round_trip_through_go_framing() {
        let values = EncodedValues::encode(&[1i64, 2, 3]).unwrap();
        assert_eq!(values.as_bytes(), b"1\n2\n3\n");
        assert_eq!(values.get::<i64>(0).unwrap(), 1);
        assert_eq!(values.get::<i64>(2).unwrap(), 3);
        assert_eq!(values.decode::<i64>().unwrap(), 1);
    }

    #[test]
    fn test_decode_is_lenient_about_missing_trailing_newline() {
        // A single value written by an older client without the Go trailing
        // newline must still decode.
        let decoded: TestStruct = decode(b"{\"name\":\"x\",\"value\":1}").unwrap();
        assert_eq!(
            decoded,
            TestStruct {
                name: "x".to_string(),
                value: 1,
            }
        );
        // ...and so must one that carries it.
        let decoded: TestStruct = decode(b"{\"name\":\"x\",\"value\":1}\n").unwrap();
        assert_eq!(decoded.value, 1);
    }

    #[test]
    fn test_lone_byte_slice_passes_through_raw_in_both_directions() {
        // Go carries a lone []byte argument raw, with no JSON wrapping and no
        // trailing newline. `serde_bytes::ByteBuf` is the idiomatic byte-string
        // carrier that triggers `serialize_bytes` / `deserialize_byte_buf`.
        let raw = serde_bytes::ByteBuf::from(vec![0x00, 0x01, 0xFF, b'{', b'\n']);
        let encoded = encode(&raw).unwrap();
        assert_eq!(encoded, vec![0x00, 0x01, 0xFF, b'{', b'\n']);

        let decoded: serde_bytes::ByteBuf = decode(&encoded).unwrap();
        assert_eq!(decoded.into_vec(), vec![0x00, 0x01, 0xFF, b'{', b'\n']);
    }

    #[test]
    fn test_borrowed_byte_slice_decodes_raw() {
        // `&serde_bytes::Bytes` borrows the payload directly via
        // `visit_borrowed_bytes`.
        let payload = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let converter = JsonDataConverter::new();
        let decoded: serde_bytes::ByteBuf = converter.decode(&payload).unwrap();
        assert_eq!(decoded.into_vec(), payload);
    }

    #[test]
    fn test_default_encode_values_pins_go_newline_stream() {
        // The trait's default multi-value framing is byte-identical to
        // `EncodedValues::encode` — the Go `encodeArgs(defaultDataConverter, ...)`
        // newline-delimited stream.
        let converter: &dyn DataConverter = &JsonDataConverter;
        let values = [serde_json::json!(123), serde_json::json!("CxYh")];
        let bytes = converter.encode_values(&values).unwrap();
        assert_eq!(bytes, b"123\n\"CxYh\"\n");
        assert_eq!(bytes, EncodedValues::encode(&values).unwrap().as_bytes());

        // HTML escaping applies inside the stream too, matching Go.
        let bytes = converter
            .encode_values(&[serde_json::json!("<a>&")])
            .unwrap();
        assert_eq!(bytes, b"\"\\u003ca\\u003e\\u0026\"\n");
    }

    #[test]
    fn test_default_decode_values_reads_go_stream() {
        let converter: &dyn DataConverter = &JsonDataConverter;
        let values = converter.decode_values(b"123\n\"CxYh\"\n", 2).unwrap();
        assert_eq!(
            values,
            vec![serde_json::json!(123), serde_json::json!("CxYh")]
        );

        // Lenient about a missing trailing newline and extra trailing values.
        let values = converter.decode_values(b"1\n2\n3", 2).unwrap();
        assert_eq!(values, vec![serde_json::json!(1), serde_json::json!(2)]);

        // Too few values is a deserialization error, not a panic.
        let err = converter.decode_values(b"1\n", 2).unwrap_err();
        assert!(matches!(err, EncodingError::Deserialization(_)));
    }

    /// A converter that overrides the multi-value framing (JSON array instead
    /// of the newline stream) — the Rust analogue of a custom Go
    /// `DataConverter.ToData(value...)`.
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
    fn test_custom_converter_controls_multi_value_framing() {
        // Stored as a trait object — the override must dispatch dynamically.
        let converter: Arc<dyn DataConverter> = Arc::new(ArrayFramingConverter);
        let values = [serde_json::json!("id"), serde_json::json!(7)];

        let bytes = converter.encode_values(&values).unwrap();
        assert_eq!(bytes, b"[\"id\",7]");

        let decoded = converter.decode_values(&bytes, 2).unwrap();
        assert_eq!(decoded, values);

        // The default converter cannot read the custom framing — a JSON array
        // is one value, not two.
        let json: Arc<dyn DataConverter> = Arc::new(JsonDataConverter);
        assert!(json.decode_values(&bytes, 2).is_err());
    }

    #[test]
    fn test_plain_vec_u8_is_json_array_not_raw() {
        // A plain Vec<u8> is not a Go []byte: it serializes as a JSON number
        // array (with the Go trailing newline), mirroring Go behaviour when a
        // value is not typed as []byte.
        let encoded = encode(&vec![1u8, 2, 3]).unwrap();
        assert_eq!(encoded, b"[1,2,3]\n");
    }
}
