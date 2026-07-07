//! Byte-for-byte compatibility with Go's `encoding/json` at the payload seam.
//!
//! The Cadence Go SDK serializes workflow/activity payloads and failure details
//! with `json.Encoder`, which differs from `serde_json`'s defaults in ways that
//! break byte-equality (used for marker payloads and the replay/determinism
//! gate). This module reproduces the Go encoder exactly:
//!
//! - **HTML escaping** — `json.Encoder` runs with `SetEscapeHTML(true)` by
//!   default, escaping `<`, `>`, and `&` as `<`, `>`, `&`. Go also
//!   *unconditionally* escapes the line/paragraph separators U+2028 and U+2029.
//!   `serde_json` escapes none of these.
//! - **Control-character escapes** — Go emits `\u0008` for backspace and
//!   `\u000c` for form feed, where `serde_json` emits the shorter `\b` / `\f`.
//! - **Trailing newline** — `json.Encoder.Encode` writes one `\n` after each
//!   value. Callers append it; this module writes only the compact value.
//!
//! It also mirrors Go's `[]byte` special case: a lone byte-slice argument is
//! carried raw, without JSON wrapping (see [`extract_raw_bytes`] and
//! [`RawAwareDeserializer`]).

use std::fmt;
use std::io;

use serde::de::Visitor;
use serde::ser::{Impossible, Serializer};
use serde::{Deserializer, Serialize};
use serde_json::ser::{CharEscape, Formatter};

/// A `serde_json` [`Formatter`] whose escaping is byte-identical to Go's
/// `encoding/json` encoder with `SetEscapeHTML(true)` (the default).
pub(crate) struct GoCompatFormatter;

impl Formatter for GoCompatFormatter {
    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        // `serde_json` never escapes `<`, `>`, `&`, U+2028 or U+2029, so they
        // always arrive here inside an unescaped fragment. Escape them to match
        // Go, flushing the untouched run before each replacement.
        let bytes = fragment.as_bytes();
        let mut start = 0;
        let mut i = 0;
        while i < bytes.len() {
            let (replacement, advance): (Option<&[u8]>, usize) = match bytes[i] {
                b'<' => (Some(b"\\u003c"), 1),
                b'>' => (Some(b"\\u003e"), 1),
                b'&' => (Some(b"\\u0026"), 1),
                0xE2 if i + 2 < bytes.len() && bytes[i + 1] == 0x80 && bytes[i + 2] == 0xA8 => {
                    (Some(b"\\u2028"), 3)
                }
                0xE2 if i + 2 < bytes.len() && bytes[i + 1] == 0x80 && bytes[i + 2] == 0xA9 => {
                    (Some(b"\\u2029"), 3)
                }
                _ => (None, 1),
            };
            match replacement {
                Some(rep) => {
                    if start < i {
                        writer.write_all(&bytes[start..i])?;
                    }
                    writer.write_all(rep)?;
                    i += advance;
                    start = i;
                }
                None => i += 1,
            }
        }
        if start < bytes.len() {
            writer.write_all(&bytes[start..])?;
        }
        Ok(())
    }

    fn write_char_escape<W>(&mut self, writer: &mut W, char_escape: CharEscape) -> io::Result<()>
    where
        W: ?Sized + io::Write,
    {
        // Go escapes backspace and form feed as `\u0008` / `\u000c` rather than
        // the shorter `\b` / `\f` that `serde_json` emits; everything else
        // already matches, so reuse the default via `AsciiControl`.
        let escaped: &[u8] = match char_escape {
            CharEscape::Backspace => b"\\u0008",
            CharEscape::FormFeed => b"\\u000c",
            other => return default_char_escape(writer, other),
        };
        writer.write_all(escaped)
    }
}

/// The default `serde_json` escaping for every code the Go encoder agrees on.
fn default_char_escape<W>(writer: &mut W, char_escape: CharEscape) -> io::Result<()>
where
    W: ?Sized + io::Write,
{
    let two: [u8; 2] = match char_escape {
        CharEscape::Quote => *b"\\\"",
        CharEscape::ReverseSolidus => *b"\\\\",
        CharEscape::Solidus => *b"\\/",
        CharEscape::LineFeed => *b"\\n",
        CharEscape::CarriageReturn => *b"\\r",
        CharEscape::Tab => *b"\\t",
        CharEscape::AsciiControl(byte) => {
            static HEX: [u8; 16] = *b"0123456789abcdef";
            let bytes = [
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[(byte >> 4) as usize],
                HEX[(byte & 0xF) as usize],
            ];
            return writer.write_all(&bytes);
        }
        // Backspace/FormFeed are handled by the caller before delegating here.
        CharEscape::Backspace => *b"\\b",
        CharEscape::FormFeed => *b"\\f",
    };
    writer.write_all(&two)
}

/// Serialize a single value into `buf` exactly as Go's `json.Encoder` would
/// (compact, HTML-escaped) — **without** the trailing `\n`, which callers add.
pub(crate) fn write_value<T>(buf: &mut Vec<u8>, value: &T) -> serde_json::Result<()>
where
    T: Serialize + ?Sized,
{
    let mut ser = serde_json::Serializer::with_formatter(&mut *buf, GoCompatFormatter);
    value.serialize(&mut ser)
}

/// Serialize a type-erased value into `buf` the Go way (compact, HTML-escaped),
/// without a trailing newline.
pub(crate) fn write_value_erased(
    buf: &mut Vec<u8>,
    value: &dyn erased_serde::Serialize,
) -> erased_serde::Result<()> {
    let mut ser = serde_json::Serializer::with_formatter(&mut *buf, GoCompatFormatter);
    let mut erased = <dyn erased_serde::Serializer>::erase(&mut ser);
    value.erased_serialize(&mut erased)
}

// ---------------------------------------------------------------------------
// Raw `[]byte` passthrough — encoding side.
// ---------------------------------------------------------------------------

/// If `value` serializes as a bare byte string (i.e. it calls
/// `serialize_bytes`, as `serde_bytes` and other opaque-blob types do), return
/// those bytes so they can be carried raw — mirroring Go's `[]byte` special
/// case in `defaultDataConverter.ToData`. Any other shape returns `None`.
///
/// Note the parity boundary: a plain `Vec<u8>`/`&[u8]` serializes as a JSON
/// array of numbers under serde's derives (it calls `serialize_seq`), exactly
/// as it would need `serde_bytes` in Go-interop code to be treated as `[]byte`.
pub(crate) fn extract_raw_bytes(value: &dyn erased_serde::Serialize) -> Option<Vec<u8>> {
    let mut captured: Option<Vec<u8>> = None;
    {
        let sniffer = ByteSniffer { out: &mut captured };
        let mut erased = <dyn erased_serde::Serializer>::erase(sniffer);
        // A non-byte value makes the sniffer error out; we only care whether it
        // captured bytes, so the error is deliberately ignored.
        let _ = value.erased_serialize(&mut erased);
    }
    captured
}

/// Error used by [`ByteSniffer`] to reject any value that is not a byte string.
#[derive(Debug)]
struct NotBytes;

impl fmt::Display for NotBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("value is not a raw byte string")
    }
}

impl std::error::Error for NotBytes {}

impl serde::ser::Error for NotBytes {
    fn custom<T: fmt::Display>(_: T) -> Self {
        NotBytes
    }
}

/// A `Serializer` that succeeds only for a top-level `serialize_bytes` call,
/// capturing the bytes; every other value kind errors with [`NotBytes`].
struct ByteSniffer<'a> {
    out: &'a mut Option<Vec<u8>>,
}

impl Serializer for ByteSniffer<'_> {
    type Ok = ();
    type Error = NotBytes;
    type SerializeSeq = Impossible<(), NotBytes>;
    type SerializeTuple = Impossible<(), NotBytes>;
    type SerializeTupleStruct = Impossible<(), NotBytes>;
    type SerializeTupleVariant = Impossible<(), NotBytes>;
    type SerializeMap = Impossible<(), NotBytes>;
    type SerializeStruct = Impossible<(), NotBytes>;
    type SerializeStructVariant = Impossible<(), NotBytes>;

    fn serialize_bytes(self, v: &[u8]) -> Result<(), NotBytes> {
        *self.out = Some(v.to_vec());
        Ok(())
    }

    fn serialize_bool(self, _: bool) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_i8(self, _: i8) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_i16(self, _: i16) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_i32(self, _: i32) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_i64(self, _: i64) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_u8(self, _: u8) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_u16(self, _: u16) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_u32(self, _: u32) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_u64(self, _: u64) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_f32(self, _: f32) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_f64(self, _: f64) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_char(self, _: char) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_str(self, _: &str) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_none(self) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_some<T>(self, _: &T) -> Result<(), NotBytes>
    where
        T: ?Sized + Serialize,
    {
        Err(NotBytes)
    }
    fn serialize_unit(self) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_unit_struct(self, _: &'static str) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_unit_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
    ) -> Result<(), NotBytes> {
        Err(NotBytes)
    }
    fn serialize_newtype_struct<T>(self, _: &'static str, _: &T) -> Result<(), NotBytes>
    where
        T: ?Sized + Serialize,
    {
        Err(NotBytes)
    }
    fn serialize_newtype_variant<T>(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: &T,
    ) -> Result<(), NotBytes>
    where
        T: ?Sized + Serialize,
    {
        Err(NotBytes)
    }
    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_tuple_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleStruct, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_tuple_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeTupleVariant, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_struct(
        self,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStruct, NotBytes> {
        Err(NotBytes)
    }
    fn serialize_struct_variant(
        self,
        _: &'static str,
        _: u32,
        _: &'static str,
        _: usize,
    ) -> Result<Self::SerializeStructVariant, NotBytes> {
        Err(NotBytes)
    }
}

// ---------------------------------------------------------------------------
// Raw `[]byte` passthrough — decoding side.
// ---------------------------------------------------------------------------

/// A `Deserializer` that forwards everything to an inner `serde_json`
/// deserializer, **except** `deserialize_bytes`/`deserialize_byte_buf`, which
/// hand back the raw payload unchanged. This mirrors Go's `FromData` special
/// case: a lone `[]byte` target receives the payload bytes verbatim rather than
/// parsing them as JSON.
pub(crate) struct RawAwareDeserializer<'a, 'de> {
    inner: &'a mut serde_json::Deserializer<serde_json::de::SliceRead<'de>>,
    data: &'de [u8],
}

impl<'a, 'de> RawAwareDeserializer<'a, 'de> {
    pub(crate) fn new(
        inner: &'a mut serde_json::Deserializer<serde_json::de::SliceRead<'de>>,
        data: &'de [u8],
    ) -> Self {
        Self { inner, data }
    }
}

macro_rules! forward_simple {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                (&mut *self.inner).$method(visitor)
            }
        )*
    };
}

impl<'de> Deserializer<'de> for &mut RawAwareDeserializer<'_, 'de> {
    type Error = serde_json::Error;

    fn deserialize_bytes<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_borrowed_bytes(self.data)
    }

    fn deserialize_byte_buf<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        visitor.visit_byte_buf(self.data.to_vec())
    }

    forward_simple! {
        deserialize_any, deserialize_bool,
        deserialize_i8, deserialize_i16, deserialize_i32, deserialize_i64,
        deserialize_u8, deserialize_u16, deserialize_u32, deserialize_u64,
        deserialize_i128, deserialize_u128,
        deserialize_f32, deserialize_f64, deserialize_char,
        deserialize_str, deserialize_string,
        deserialize_option, deserialize_unit, deserialize_seq,
        deserialize_map, deserialize_identifier, deserialize_ignored_any,
    }

    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_unit_struct(name, visitor)
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_newtype_struct(name, visitor)
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_tuple(len, visitor)
    }

    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_tuple_struct(name, len, visitor)
    }

    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_struct(name, fields, visitor)
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        (&mut *self.inner).deserialize_enum(name, variants, visitor)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde::{Deserialize, Serialize};

    use super::*;

    #[test]
    fn test_write_value_escapes_html_and_control_chars_directly() {
        // Direct pin of `GoCompatFormatter`, bypassing `JsonDataConverter`
        // entirely — no trailing newline, no data-converter framing.
        let mut buf = Vec::new();
        write_value(&mut buf, &"<a>&\u{2028}\u{2029}\u{8}\u{c}").unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "\"\\u003ca\\u003e\\u0026\\u2028\\u2029\\u0008\\u000c\""
        );
    }

    #[derive(Serialize)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[derive(Serialize)]
    enum Tagged {
        Wrap(i32),
    }

    #[test]
    fn test_extract_raw_bytes_returns_bytes_for_byte_string_shape() {
        let bytes = serde_bytes::Bytes::new(&[1, 2, 3]);
        assert_eq!(extract_raw_bytes(&bytes), Some(vec![1, 2, 3]));
    }

    #[test]
    fn test_extract_raw_bytes_returns_none_for_struct_shape() {
        let value = Point { x: 1, y: 2 };
        assert_eq!(extract_raw_bytes(&value), None);
    }

    #[test]
    fn test_extract_raw_bytes_returns_none_for_enum_shape() {
        let value = Tagged::Wrap(5);
        assert_eq!(extract_raw_bytes(&value), None);
    }

    #[test]
    fn test_extract_raw_bytes_returns_none_for_seq_shape() {
        // A plain `Vec<u8>` serializes as a JSON array of numbers (`serialize_seq`),
        // not a byte string — the parity boundary documented on `extract_raw_bytes`.
        let value: Vec<u8> = vec![1, 2, 3];
        assert_eq!(extract_raw_bytes(&value), None);
    }

    #[test]
    fn test_raw_aware_deserializer_forwards_map_to_inner_json() {
        let data = br#"{"a":1,"b":2}"#;
        let mut json = serde_json::Deserializer::from_slice(data);
        let mut raw_aware = RawAwareDeserializer::new(&mut json, data);
        let map: BTreeMap<String, i32> = Deserialize::deserialize(&mut raw_aware).unwrap();

        let mut expected = BTreeMap::new();
        expected.insert("a".to_string(), 1);
        expected.insert("b".to_string(), 2);
        assert_eq!(map, expected);
    }

    #[derive(Debug, Deserialize, PartialEq)]
    enum Shape {
        Circle(f64),
        Square { side: f64 },
    }

    #[test]
    fn test_raw_aware_deserializer_forwards_enum_to_inner_json() {
        let data = br#"{"Circle":2.5}"#;
        let mut json = serde_json::Deserializer::from_slice(data);
        let mut raw_aware = RawAwareDeserializer::new(&mut json, data);
        let shape: Shape = Deserialize::deserialize(&mut raw_aware).unwrap();
        assert_eq!(shape, Shape::Circle(2.5));

        let data = br#"{"Square":{"side":3.0}}"#;
        let mut json = serde_json::Deserializer::from_slice(data);
        let mut raw_aware = RawAwareDeserializer::new(&mut json, data);
        let shape: Shape = Deserialize::deserialize(&mut raw_aware).unwrap();
        assert_eq!(shape, Shape::Square { side: 3.0 });
    }
}
