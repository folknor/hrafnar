//! A filesystem path as a record stores it, exactly.
//!
//! Records are JSON, whose strings are Unicode, and a Unix path is bytes. A
//! path that is valid UTF-8 is stored as a plain JSON string, byte for byte
//! what rows held before this type existed, so every such row reads and
//! writes unchanged. Any other path is stored as `{"unix_bytes": "<hex>"}`,
//! never as a lossy spelling: a lossy spelling can name a different file
//! (`\xff`, `\xfe` and a literal U+FFFD all decode alike), so a lookup or a
//! span check reading it back could open or accept the wrong one. A
//! malformed encoding is a decode error, not a guess.
//!
//! A legacy row written lossily holds whatever spelling it held, and is read
//! literally; the bytes it lost cannot be recovered.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedPath(PathBuf);

impl RecordedPath {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

impl AsRef<Path> for RecordedPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl std::ops::Deref for RecordedPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl From<PathBuf> for RecordedPath {
    fn from(path: PathBuf) -> Self {
        Self(path)
    }
}

impl From<&Path> for RecordedPath {
    fn from(path: &Path) -> Self {
        Self(path.to_path_buf())
    }
}

impl From<&str> for RecordedPath {
    fn from(path: &str) -> Self {
        Self(PathBuf::from(path))
    }
}

#[derive(serde::Serialize)]
struct Bytes {
    unix_bytes: String,
}

impl serde::Serialize for RecordedPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.to_str() {
            Some(text) => serializer.serialize_str(text),
            None => Bytes {
                unix_bytes: crate::harness::span::hex(self.0.as_os_str().as_bytes()),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for RecordedPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Exactly the two shapes: a string, or an object with the one key.
        // (A derived struct would also take a positional array.)
        use serde::de::Error;
        let bytes = match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::String(text) => text.into_bytes(),
            serde_json::Value::Object(map) => match (map.len(), map.get("unix_bytes")) {
                (1, Some(serde_json::Value::String(hex))) => unhex(hex).ok_or_else(|| {
                    D::Error::custom("unix_bytes is not an even run of hex digits")
                })?,
                _ => {
                    return Err(D::Error::custom(
                        "a recorded path object holds only unix_bytes",
                    ));
                }
            },
            _ => {
                return Err(D::Error::custom(
                    "a recorded path is a string or {\"unix_bytes\"}",
                ));
            }
        };
        // No path holds a NUL, in either form: one that did could be
        // neither opened nor passed in the environment.
        if bytes.contains(&0) {
            return Err(serde::de::Error::custom("a recorded path holds a NUL byte"));
        }
        Ok(Self(PathBuf::from(OsString::from_vec(bytes))))
    }
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    // Hex digits only: `from_str_radix` alone would take a leading `+`.
    if digits.len() % 2 != 0 || !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    digits
        .chunks(2)
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(path: &RecordedPath) -> (String, RecordedPath) {
        let json = serde_json::to_string(path).expect("serialize");
        let back = serde_json::from_str(&json).expect("deserialize");
        (json, back)
    }

    #[test]
    fn a_utf8_path_is_a_plain_string_as_rows_always_held() {
        let path = RecordedPath::from("/home/u/.codex");
        let (json, back) = round_trip(&path);
        assert_eq!(json, r#""/home/u/.codex""#);
        assert_eq!(back, path);
    }

    #[test]
    fn a_non_utf8_path_keeps_its_bytes_and_stays_distinct() {
        let at = |b: &[u8]| RecordedPath::new(OsString::from_vec(b.to_vec()));
        let ff = at(b"/h/\xff");
        let (json, back) = round_trip(&ff);
        assert_eq!(json, r#"{"unix_bytes":"2f682fff"}"#);
        assert_eq!(back, ff);
        // Paths a lossy spelling would merge stay apart.
        assert_ne!(round_trip(&at(b"/h/\xfe")).1, back);
        assert_ne!(round_trip(&RecordedPath::from("/h/\u{fffd}")).1, back);
    }

    #[test]
    fn a_malformed_encoding_is_an_error() {
        for bad in [
            r#"{"unix_bytes":"2f6"}"#,
            r#"{"unix_bytes":"zz"}"#,
            r#"{"unix_bytes":"+f"}"#,
            r#"{"unix_bytes":"2f00"}"#,
            r#""/saved\u0000home""#,
            r#"{"unix_bytes":"2f","extra":1}"#,
            r#"["2fff"]"#,
            r#"7"#,
        ] {
            assert!(serde_json::from_str::<RecordedPath>(bad).is_err(), "{bad}");
        }
    }
}
