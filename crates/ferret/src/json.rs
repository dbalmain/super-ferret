//! JSON output: one object per line, for `search --json` and the query log.
//!
//! Hand-written because the surface is small: objects of strings, integers,
//! nulls, arrays of strings and nested objects, written straight into a buffer.
//!
//! **Bytes that may not be UTF-8** (paths, query atoms) are written by
//! [`Object::bytes`] as two fields. `KEY` is always present and is the text
//! with each invalid sequence replaced by U+FFFD, so a consumer that only
//! reads strings still gets something readable. When, and only when, the
//! bytes are not valid UTF-8, `KEY_base64` follows with the exact bytes in
//! standard, padded base64 (RFC 4648 § 4). A consumer that needs the real
//! path reads `KEY_base64` when it is present and `KEY` otherwise.

use std::fmt::Write as _;

use crate::protocol::Value;

/// One JSON object being written into `out`. [`Object::end`] closes it.
pub struct Object<'a> {
    out: &'a mut Vec<u8>,
    empty: bool,
}

impl<'a> Object<'a> {
    /// Opens an object at the end of `out`.
    pub fn new(out: &'a mut Vec<u8>) -> Self {
        out.push(b'{');
        Self { out, empty: true }
    }

    fn key(&mut self, key: &str) {
        if !self.empty {
            self.out.push(b',');
        }
        self.empty = false;
        string(self.out, key);
        self.out.push(b':');
    }

    /// `"key":"value"`.
    pub fn str(&mut self, key: &str, value: &str) -> &mut Self {
        self.key(key);
        string(self.out, value);
        self
    }

    /// A finite numeric signal, or null if the source supplied a nonfinite
    /// value.
    pub fn number(&mut self, key: &str, value: f64) -> &mut Self {
        self.key(key);
        if value.is_finite() {
            self.out.extend_from_slice(value.to_string().as_bytes());
        } else {
            self.out.extend_from_slice(b"null");
        }
        self
    }

    /// `"key":"text"`, plus `"key_base64":"…"` when `value` is not UTF-8;
    /// see the module doc.
    pub fn bytes(&mut self, key: &str, value: &[u8]) -> &mut Self {
        self.key(key);
        match std::str::from_utf8(value) {
            Ok(text) => string(self.out, text),
            Err(_) => {
                string(self.out, &String::from_utf8_lossy(value));
                self.key(&format!("{key}_base64"));
                self.out.push(b'"');
                encode_base64(self.out, value);
                self.out.push(b'"');
            }
        }
        self
    }

    /// `"key":[…]`, each item written as by [`Object::bytes`] but inside an
    /// array: a string, or `{"base64":"…"}` for an item that is not UTF-8.
    pub fn byte_strings<'b>(
        &mut self,
        key: &str,
        items: impl IntoIterator<Item = &'b [u8]>,
    ) -> &mut Self {
        self.key(key);
        self.out.push(b'[');
        for (i, item) in items.into_iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            match std::str::from_utf8(item) {
                Ok(text) => string(self.out, text),
                Err(_) => {
                    self.out.extend_from_slice(b"{\"base64\":\"");
                    encode_base64(self.out, item);
                    self.out.extend_from_slice(b"\"}");
                }
            }
        }
        self.out.push(b']');
        self
    }

    /// `"key":null`, `"key":"text"`, or `"key":{"base64":"..."}` — the
    /// scalar counterpart of [`Object::byte_strings`]'s per-item encoding,
    /// used by the socket protocol's optional byte-valued fields (`cwd`; see
    /// `protocol.rs`). Not [`Object::bytes`]'s two-key output convention,
    /// which a scalar protocol field doesn't use.
    pub fn opt_byte_value(&mut self, key: &str, value: Option<&[u8]>) -> &mut Self {
        self.key(key);
        match value {
            None => self.out.extend_from_slice(b"null"),
            Some(v) => match std::str::from_utf8(v) {
                Ok(text) => string(self.out, text),
                Err(_) => {
                    self.out.extend_from_slice(b"{\"base64\":\"");
                    encode_base64(self.out, v);
                    self.out.extend_from_slice(b"\"}");
                }
            },
        }
        self
    }

    /// An array of integer counters or epoch ids.
    pub(crate) fn integers(
        &mut self,
        key: &str,
        values: impl IntoIterator<Item = u64>,
    ) -> &mut Self {
        self.key(key);
        self.out.push(b'[');
        for (i, value) in values.into_iter().enumerate() {
            if i != 0 {
                self.out.push(b',');
            }
            let _ = write!(Utf8(self.out), "{value}");
        }
        self.out.push(b']');
        self
    }

    /// An array of structured census rows.
    pub(crate) fn objects<T>(
        &mut self,
        key: &str,
        items: impl IntoIterator<Item = T>,
        mut fill: impl FnMut(&mut Object<'_>, T),
    ) -> &mut Self {
        self.key(key);
        self.out.push(b'[');
        for (i, item) in items.into_iter().enumerate() {
            if i != 0 {
                self.out.push(b',');
            }
            let mut object = Object::new(self.out);
            fill(&mut object, item);
            object.end();
        }
        self.out.push(b']');
        self
    }

    /// `"key":N`.
    pub fn int(&mut self, key: &str, value: impl Into<i128>) -> &mut Self {
        self.key(key);
        let _ = write!(Utf8(self.out), "{}", value.into());
        self
    }

    /// `"key":true` or `"key":false`.
    pub fn bool(&mut self, key: &str, value: bool) -> &mut Self {
        self.key(key);
        self.out
            .extend_from_slice(if value { b"true" } else { b"false" });
        self
    }

    /// `"key":null`.
    pub fn null(&mut self, key: &str) -> &mut Self {
        self.key(key);
        self.out.extend_from_slice(b"null");
        self
    }

    /// Appends fields produced by this module's writer to the open object.
    pub(crate) fn raw_fields(&mut self, fields: &[u8]) {
        if fields.is_empty() {
            return;
        }
        if !self.empty {
            self.out.push(b',');
        }
        self.empty = false;
        self.out.extend_from_slice(fields);
    }

    /// `"key":null`, or the string.
    pub fn opt_str(&mut self, key: &str, value: Option<&str>) -> &mut Self {
        match value {
            Some(v) => self.str(key, v),
            None => self.null(key),
        }
    }

    /// `"key":null`, or the number.
    pub fn opt_int(&mut self, key: &str, value: Option<impl Into<i128>>) -> &mut Self {
        match value {
            Some(v) => self.int(key, v),
            None => {
                self.key(key);
                self.out.extend_from_slice(b"null");
                self
            }
        }
    }

    /// `"key":value`, a value read by [`crate::protocol`] written back as
    /// it was: how a host copies fields another host encoded.
    pub(crate) fn value(&mut self, key: &str, value: &Value) -> &mut Self {
        self.key(key);
        write_value(self.out, value);
        self
    }

    /// `"key":{…}`, filled in by `fill`.
    pub fn object(&mut self, key: &str, fill: impl FnOnce(&mut Object<'_>)) -> &mut Self {
        self.key(key);
        let mut inner = Object::new(self.out);
        fill(&mut inner);
        inner.end();
        self
    }

    /// Closes the object.
    pub fn end(self) {
        self.out.push(b'}');
    }
}

fn write_value(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Num(number) => out.extend_from_slice(number.literal().as_bytes()),
        Value::Str(text) => string(out, text),
        Value::Arr(items) => {
            out.push(b'[');
            for (i, item) in items.iter().enumerate() {
                if i != 0 {
                    out.push(b',');
                }
                write_value(out, item);
            }
            out.push(b']');
        }
        Value::Obj(fields) => {
            let mut object = Object::new(out);
            for (key, value) in fields {
                object.value(key, value);
            }
            object.end();
        }
    }
}

/// `fmt::Write` into a byte buffer; only ever given ASCII here.
struct Utf8<'a>(&'a mut Vec<u8>);

impl std::fmt::Write for Utf8<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// A JSON string literal: `"`, `\` and control characters escaped.
fn string(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    for &b in text.as_bytes() {
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0..0x20 => {
                let _ = write!(Utf8(out), "\\u{b:04x}");
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

/// Standard base64 with padding.
pub(crate) fn encode_base64(out: &mut Vec<u8>, bytes: &[u8]) {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize]);
            } else {
                out.push(b'=');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object(fill: impl FnOnce(&mut Object<'_>)) -> String {
        let mut out = Vec::new();
        let mut object = Object::new(&mut out);
        fill(&mut object);
        object.end();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (input, expected) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ] {
            let mut out = Vec::new();
            encode_base64(&mut out, input.as_bytes());
            assert_eq!(out, expected.as_bytes(), "{input:?}");
        }
        let mut out = Vec::new();
        encode_base64(&mut out, &[0xff, 0xfe, 0x00]);
        assert_eq!(out, b"//4A");
    }

    #[test]
    // A copied value is written back as it was read, numbers by their
    // literal text, so a field one host encoded reaches another unchanged.
    fn parsed_values_are_written_back_exactly() {
        let line = r#"{"n":[0,-1,2.50,1e-3,18446744073709551616],"s":"a\"b","o":{"t":true,"f":false,"z":null}}"#;
        let value = crate::protocol::parse_object(line.as_bytes()).unwrap();
        let Value::Obj(fields) = &value else {
            unreachable!()
        };
        assert_eq!(
            object(|o| {
                for (key, value) in fields {
                    o.value(key, value);
                }
            }),
            line
        );
    }

    #[test]
    fn strings_escape_quotes_backslashes_and_controls() {
        assert_eq!(
            object(|o| {
                o.str("k", "a\"b\\c\nd\u{1}é");
            }),
            r#"{"k":"a\"b\\c\nd\u0001é"}"#
        );
    }

    #[test]
    fn bytes_add_base64_only_when_not_utf8() {
        assert_eq!(
            object(|o| {
                o.bytes("path", b"/a/b");
            }),
            r#"{"path":"/a/b"}"#
        );
        assert_eq!(
            object(|o| {
                o.bytes("path", b"/a\xff");
            }),
            r#"{"path":"/a�","path_base64":"L2H/"}"#
        );
    }

    #[test]
    fn numbers_nulls_arrays_and_nesting() {
        assert_eq!(
            object(|o| {
                o.int("a", -3i64)
                    .opt_int("b", None::<u32>)
                    .byte_strings("d", [&b"x"[..], b"\xff"])
                    .object("e", |inner| {
                        inner.int("f", 1u8);
                    });
            }),
            r#"{"a":-3,"b":null,"d":["x",{"base64":"/w=="}],"e":{"f":1}}"#
        );
    }
}
