//! Shared single-pass, stack-backed, zero-DOM RFC 8259 JSON validator and top-level
//! field extractor for exchange WebSocket codecs (Hyperliquid, Arcus, Lighter).
//!
//! Uses a fixed 128-byte stack container stack (matching `serde_json::Value`'s exact
//! 128-level recursion limit) instead of `serde_json::Deserializer::ignore_value` (which
//! heap-allocates `self.scratch: Vec<u8>` on nested containers). Normal streaming frames
//! perform **zero heap allocations** while preserving 100% `serde_json::Value` validity
//! and last-wins duplicate-key parity.

use serde::de::{DeserializeSeed, Visitor};
use std::borrow::Cow;
use std::fmt;

pub const JSON_WS: [char; 4] = [' ', '\t', '\n', '\r'];
const MAX_CONTAINER_DEPTH: usize = 128;

#[inline]
fn is_json_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() && is_json_ws(bytes[*pos]) {
        *pos += 1;
    }
}

#[inline]
pub fn starts_with_obj(raw: &str) -> bool {
    raw.trim_start_matches(JSON_WS).starts_with('{')
}

#[inline]
pub fn starts_with_arr(raw: &str) -> bool {
    raw.trim_start_matches(JSON_WS).starts_with('[')
}

#[inline]
pub fn starts_with_str(raw: &str) -> bool {
    raw.trim_start_matches(JSON_WS).starts_with('"')
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let d = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => return None,
        };
        val = (val << 4) | u16::from(d);
    }
    Some(val)
}

/// Scan a valid RFC 8259 JSON string starting at `bytes[*pos] == b'"'`, advancing `*pos`
/// past the closing quote. Returns `Some(has_escape)` on success or `None` if malformed.
fn scan_json_string(bytes: &[u8], pos: &mut usize) -> Option<bool> {
    if bytes.get(*pos) != Some(&b'"') {
        return None;
    }
    *pos += 1;
    let mut has_escape = false;
    while *pos < bytes.len() {
        match bytes[*pos] {
            b'"' => {
                *pos += 1;
                return Some(has_escape);
            }
            b'\\' => {
                has_escape = true;
                if *pos + 1 >= bytes.len() {
                    return None;
                }
                match bytes[*pos + 1] {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {
                        *pos += 2;
                    }
                    b'u' => {
                        let u1 = bytes.get(*pos + 2..*pos + 6).and_then(parse_hex4)?;
                        if (0xDC00..=0xDFFF).contains(&u1) {
                            return None;
                        }
                        if (0xD800..=0xDBFF).contains(&u1) {
                            if bytes.get(*pos + 6..*pos + 8) != Some(b"\\u") {
                                return None;
                            }
                            let u2 = bytes.get(*pos + 8..*pos + 12).and_then(parse_hex4)?;
                            if !(0xDC00..=0xDFFF).contains(&u2) {
                                return None;
                            }
                            *pos += 12;
                        } else {
                            *pos += 6;
                        }
                    }
                    _ => return None,
                }
            }
            c if c < 0x20 => return None,
            _ => *pos += 1,
        }
    }
    None
}

/// Scan a valid RFC 8259 JSON number and enforce `serde_json::Number`'s IEEE-754 `f64` range.
fn scan_json_number(raw: &str, bytes: &[u8], pos: &mut usize) -> bool {
    let start = *pos;
    if bytes.get(*pos) == Some(&b'-') {
        *pos += 1;
    }
    match bytes.get(*pos) {
        Some(&b'0') => {
            *pos += 1;
            if bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                return false;
            }
        }
        Some(b'1'..=b'9') => {
            *pos += 1;
            while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
                *pos += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(*pos) == Some(&b'.') {
        *pos += 1;
        if !bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
    }
    let mut has_exp = false;
    if matches!(bytes.get(*pos), Some(b'e' | b'E')) {
        has_exp = true;
        *pos += 1;
        if matches!(bytes.get(*pos), Some(b'+' | b'-')) {
            *pos += 1;
        }
        if !bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            return false;
        }
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos += 1;
        }
    }
    if has_exp || (*pos - start) > 300 {
        serde_json::from_str::<serde_json::Number>(&raw[start..*pos]).is_ok()
    } else {
        true
    }
}

/// Skip one complete JSON value starting at `bytes[*pos]` using a fixed 128-byte stack array
/// (`base_depth` counts already-opened enclosing containers). Zero heap allocations.
fn skip_json_value(raw: &str, bytes: &[u8], pos: &mut usize, base_depth: usize) -> bool {
    let mut stack = [0_u8; MAX_CONTAINER_DEPTH];
    let mut sp = base_depth;
    loop {
        skip_ws(bytes, pos);
        match bytes.get(*pos) {
            Some(&b'"') => {
                if scan_json_string(bytes, pos).is_none() {
                    return false;
                }
            }
            Some(b'-' | b'0'..=b'9') => {
                if !scan_json_number(raw, bytes, pos) {
                    return false;
                }
            }
            Some(&b't') => {
                if bytes.get(*pos..*pos + 4) != Some(b"true") {
                    return false;
                }
                *pos += 4;
            }
            Some(&b'f') => {
                if bytes.get(*pos..*pos + 5) != Some(b"false") {
                    return false;
                }
                *pos += 5;
            }
            Some(&b'n') => {
                if bytes.get(*pos..*pos + 4) != Some(b"null") {
                    return false;
                }
                *pos += 4;
            }
            Some(&b'[') => {
                if sp + 1 >= MAX_CONTAINER_DEPTH {
                    return false;
                }
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b']') {
                    *pos += 1;
                } else {
                    stack[sp] = b'[';
                    sp += 1;
                    continue;
                }
            }
            Some(&b'{') => {
                if sp + 1 >= MAX_CONTAINER_DEPTH {
                    return false;
                }
                *pos += 1;
                skip_ws(bytes, pos);
                if bytes.get(*pos) == Some(&b'}') {
                    *pos += 1;
                } else {
                    if scan_json_string(bytes, pos).is_none() {
                        return false;
                    }
                    skip_ws(bytes, pos);
                    if bytes.get(*pos) != Some(&b':') {
                        return false;
                    }
                    *pos += 1;
                    stack[sp] = b'{';
                    sp += 1;
                    continue;
                }
            }
            _ => return false,
        }

        while sp > base_depth {
            skip_ws(bytes, pos);
            match (stack[sp - 1], bytes.get(*pos)) {
                (b'[', Some(&b']')) | (b'{', Some(&b'}')) => {
                    *pos += 1;
                    sp -= 1;
                }
                (b'[', Some(&b',')) => {
                    *pos += 1;
                    break;
                }
                (b'{', Some(&b',')) => {
                    *pos += 1;
                    skip_ws(bytes, pos);
                    if scan_json_string(bytes, pos).is_none() {
                        return false;
                    }
                    skip_ws(bytes, pos);
                    if bytes.get(*pos) != Some(&b':') {
                        return false;
                    }
                    *pos += 1;
                    break;
                }
                _ => return false,
            }
        }
        if sp == base_depth {
            return true;
        }
    }
}

/// Zero-allocation full RFC 8259 + `serde_json::Value` validity check (128-level recursion
/// limit, UTF-16 surrogates, strict escapes, IEEE-754 `f64` number range, no trailing bytes).
pub fn is_valid_json_value(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    if !skip_json_value(raw, bytes, &mut pos, 0) {
        return false;
    }
    skip_ws(bytes, &mut pos);
    pos == bytes.len()
}

/// Zero-copy `Cow<'a, str>` deserializer that borrows unescaped JSON strings directly
/// from the input buffer (`visit_borrowed_str` -> 0 heap allocations) and only allocates
/// `Cow::Owned` when JSON escape sequences require unescaping.
#[derive(Debug, Default)]
pub struct ZeroCopyCowStr<'a>(pub Cow<'a, str>);

impl<'de: 'a, 'a> serde::Deserialize<'de> for ZeroCopyCowStr<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Cow<'de, str>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON string")
            }
            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(Cow::Borrowed(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(Cow::Owned(v.to_owned()))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(Cow::Owned(v))
            }
        }
        deserializer.deserialize_str(V).map(ZeroCopyCowStr)
    }
}

/// Parse a raw JSON string slice into `Cow<'a, str>` with zero heap allocation when unescaped.
#[inline]
pub fn parse_cow_str<'a>(raw: &'a str) -> Option<Cow<'a, str>> {
    let trimmed = raw.trim_matches(JSON_WS);
    let bytes = trimmed.as_bytes();
    let mut pos = 0usize;
    let has_escape = scan_json_string(bytes, &mut pos)?;
    if pos != bytes.len() {
        return None;
    }
    if !has_escape {
        Some(Cow::Borrowed(&trimmed[1..trimmed.len() - 1]))
    } else {
        serde_json::from_str::<String>(trimmed).ok().map(Cow::Owned)
    }
}

/// Parse a raw JSON unsigned integer slice into `u64` with zero heap allocation.
#[inline]
pub fn parse_u64(raw: &str) -> Option<u64> {
    let s = raw.trim_matches(JSON_WS);
    let bytes = s.as_bytes();
    if bytes.is_empty() || (bytes.len() > 1 && bytes[0] == b'0') {
        return None;
    }
    if !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Parse a raw JSON signed integer slice into `i64` matching `serde_json::Value::as_i64`
/// (rejecting `-0`, fractional, and exponential representations) with zero heap allocation.
#[inline]
pub fn parse_i64(raw: &str) -> Option<i64> {
    let s = raw.trim_matches(JSON_WS);
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let digits = if bytes[0] == b'-' {
        let rest = &bytes[1..];
        if rest.is_empty() || rest[0] == b'0' {
            return None;
        }
        rest
    } else {
        if bytes.len() > 1 && bytes[0] == b'0' {
            return None;
        }
        bytes
    };
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    s.parse::<i64>().ok()
}

/// Parse a raw JSON boolean literal with zero heap allocation.
#[inline]
pub fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim_matches(JSON_WS) {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Return `true` iff the raw JSON slice is the literal `null`.
#[inline]
pub fn is_json_null(raw: &str) -> bool {
    raw.trim_matches(JSON_WS) == "null"
}

pub fn deserialize_seeded<'de, S: DeserializeSeed<'de>>(
    raw: &'de str,
    seed: S,
) -> Result<S::Value, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(raw);
    let val = seed.deserialize(&mut de)?;
    de.end()?;
    Ok(val)
}

/// Result of a single-pass top-level JSON scan validated against `serde_json::Value` limits.
pub enum FastObjectScan<'a, const N: usize> {
    Malformed,
    NonObjectValid,
    Fields([Option<&'a str>; N]),
}

/// Zero-sized error returned when a raw JSON slice is malformed or has an unexpected root token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JsonScanError;

impl std::fmt::Display for JsonScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed or unexpected JSON token")
    }
}

impl std::error::Error for JsonScanError {}

/// Extract up to `N` named top-level JSON object fields as borrowed `&str` raw slices in a
/// single stack-backed pass using last-wins duplicate-key semantics matching `serde_json::Value`.
pub fn pick_fields<'a, const N: usize>(
    raw: &'a str,
    keys: [&'static str; N],
) -> Result<[Option<&'a str>; N], JsonScanError> {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return Err(JsonScanError);
    }
    pos += 1;
    skip_ws(bytes, &mut pos);
    let mut out = [None; N];
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
        skip_ws(bytes, &mut pos);
        return if pos == bytes.len() {
            Ok(out)
        } else {
            Err(JsonScanError)
        };
    }
    loop {
        let key_start = pos;
        let Some(has_escape) = scan_json_string(bytes, &mut pos) else {
            return Err(JsonScanError);
        };
        let key_raw = &raw[key_start..pos];
        skip_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return Err(JsonScanError);
        }
        pos += 1;
        skip_ws(bytes, &mut pos);
        let val_start = pos;
        if !skip_json_value(raw, bytes, &mut pos, 1) {
            return Err(JsonScanError);
        }
        let val_slice = &raw[val_start..pos];
        if !has_escape {
            let k = &key_raw[1..key_raw.len() - 1];
            if let Some(idx) = keys.iter().position(|&want| want == k) {
                out[idx] = Some(val_slice);
            }
        } else if let Ok(k) = serde_json::from_str::<String>(key_raw)
            && let Some(idx) = keys.iter().position(|&want| want == k.as_str())
        {
            out[idx] = Some(val_slice);
        }
        skip_ws(bytes, &mut pos);
        match bytes.get(pos) {
            Some(&b',') => {
                pos += 1;
                skip_ws(bytes, &mut pos);
            }
            Some(&b'}') => {
                pos += 1;
                skip_ws(bytes, &mut pos);
                return if pos == bytes.len() {
                    Ok(out)
                } else {
                    Err(JsonScanError)
                };
            }
            _ => return Err(JsonScanError),
        }
    }
}

/// Validate `raw` against full RFC 8259 + `serde_json::Value` limits and extract `N`
/// top-level object fields in ONE zero-allocation pass.
pub fn scan_top_level_fields<'a, const N: usize>(
    raw: &'a str,
    keys: [&'static str; N],
) -> FastObjectScan<'a, N> {
    if !starts_with_obj(raw) {
        return if is_valid_json_value(raw) {
            FastObjectScan::NonObjectValid
        } else {
            FastObjectScan::Malformed
        };
    }
    match pick_fields(raw, keys) {
        Ok(fields) => FastObjectScan::Fields(fields),
        Err(JsonScanError) => FastObjectScan::Malformed,
    }
}

/// Visit each top-level element of a JSON array as a borrowed raw JSON slice with zero heap allocation.
pub fn visit_array_raw<'a>(
    raw: &'a str,
    mut on_elem: impl FnMut(&'a str),
) -> Result<(), JsonScanError> {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'[') {
        return Err(JsonScanError);
    }
    pos += 1;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b']') {
        pos += 1;
        skip_ws(bytes, &mut pos);
        return if pos == bytes.len() {
            Ok(())
        } else {
            Err(JsonScanError)
        };
    }
    loop {
        skip_ws(bytes, &mut pos);
        let elem_start = pos;
        if !skip_json_value(raw, bytes, &mut pos, 1) {
            return Err(JsonScanError);
        }
        on_elem(&raw[elem_start..pos]);
        skip_ws(bytes, &mut pos);
        match bytes.get(pos) {
            Some(&b',') => pos += 1,
            Some(&b']') => {
                pos += 1;
                skip_ws(bytes, &mut pos);
                return if pos == bytes.len() {
                    Ok(())
                } else {
                    Err(JsonScanError)
                };
            }
            _ => return Err(JsonScanError),
        }
    }
}

/// Visit each `(key, raw_value)` entry of a JSON object with zero heap allocation for
/// unescaped keys. Returns `Err(JsonScanError)` if `raw` is not a valid JSON object, or `Ok(Err(e))`
/// if `on_entry` returns a domain error.
pub fn visit_object_raw<'a, E>(
    raw: &'a str,
    mut on_entry: impl FnMut(Cow<'a, str>, &'a str) -> Result<(), E>,
) -> Result<Result<(), E>, JsonScanError> {
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) != Some(&b'{') {
        return Err(JsonScanError);
    }
    pos += 1;
    skip_ws(bytes, &mut pos);
    if bytes.get(pos) == Some(&b'}') {
        pos += 1;
        skip_ws(bytes, &mut pos);
        return if pos == bytes.len() {
            Ok(Ok(()))
        } else {
            Err(JsonScanError)
        };
    }
    loop {
        let key_start = pos;
        let Some(has_escape) = scan_json_string(bytes, &mut pos) else {
            return Err(JsonScanError);
        };
        let key_raw = &raw[key_start..pos];
        skip_ws(bytes, &mut pos);
        if bytes.get(pos) != Some(&b':') {
            return Err(JsonScanError);
        }
        pos += 1;
        skip_ws(bytes, &mut pos);
        let val_start = pos;
        if !skip_json_value(raw, bytes, &mut pos, 1) {
            return Err(JsonScanError);
        }
        let val_slice = &raw[val_start..pos];
        let key = if !has_escape {
            Cow::Borrowed(&key_raw[1..key_raw.len() - 1])
        } else {
            Cow::Owned(serde_json::from_str::<String>(key_raw).map_err(|_| JsonScanError)?)
        };
        if let Err(err) = on_entry(key, val_slice) {
            return Ok(Err(err));
        }
        skip_ws(bytes, &mut pos);
        match bytes.get(pos) {
            Some(&b',') => {
                pos += 1;
                skip_ws(bytes, &mut pos);
            }
            Some(&b'}') => {
                pos += 1;
                skip_ws(bytes, &mut pos);
                return if pos == bytes.len() {
                    Ok(Ok(()))
                } else {
                    Err(JsonScanError)
                };
            }
            _ => return Err(JsonScanError),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_fields_supports_last_wins_duplicates_and_escaped_keys() {
        let raw = r#"{"a": 1, "b": "first", "\u0062": "second", "nested": {"x": [1,2]}, "a": 42}"#;
        let [a, b, missing] = pick_fields(raw, ["a", "b", "c"]).expect("valid object");
        assert_eq!(a, Some("42"));
        assert_eq!(b, Some("\"second\""));
        assert_eq!(missing, None);
        assert_eq!(parse_u64(a.expect("a")), Some(42));
        assert_eq!(parse_cow_str(b.expect("b")).as_deref(), Some("second"));
    }

    #[test]
    fn scan_top_level_fields_distinguishes_valid_non_object_from_malformed() {
        assert!(matches!(
            scan_top_level_fields("[1, 2, 3]", ["a"]),
            FastObjectScan::NonObjectValid
        ));
        assert!(matches!(
            scan_top_level_fields("{\"a\": 1} trailing", ["a"]),
            FastObjectScan::Malformed
        ));
        assert!(matches!(
            scan_top_level_fields("{\"a\": 1,}", ["a"]),
            FastObjectScan::Malformed
        ));
        assert!(matches!(
            scan_top_level_fields("{\"a\": true}", ["a"]),
            FastObjectScan::Fields([Some("true")])
        ));
    }

    #[test]
    fn visit_array_and_object_raw_enforce_rfc8259_and_domain_errors() {
        let mut elems = Vec::new();
        visit_array_raw(r#" [ 1 , "two" , {"k":3} ] "#, |e| elems.push(e)).expect("valid array");
        assert_eq!(elems, vec!["1", "\"two\"", "{\"k\":3}"]);
        assert_eq!(visit_array_raw("[1,]", |_| {}), Err(JsonScanError));

        let mut pairs = Vec::new();
        let res: Result<Result<(), &str>, JsonScanError> =
            visit_object_raw(r#"{"x":10,"y":-5}"#, |k, v| {
                pairs.push((k.into_owned(), v));
                Ok(())
            });
        assert_eq!(res, Ok(Ok(())));
        assert_eq!(pairs, vec![("x".to_owned(), "10"), ("y".to_owned(), "-5")]);
        assert_eq!(parse_i64("-5"), Some(-5));
        assert_eq!(parse_bool("false"), Some(false));

        let domain_err: Result<Result<(), &'static str>, JsonScanError> =
            visit_object_raw(r#"{"x":1}"#, |_, _| Err("bad"));
        assert_eq!(domain_err, Ok(Err("bad")));
        assert_eq!(
            visit_object_raw::<()>("not-json", |_, _| Ok(())),
            Err(JsonScanError)
        );
    }

    #[test]
    fn depth_limit_and_zero_copy_cow_str_behave_deterministically() {
        let ok_nested = format!("{}{}", "[".repeat(127), "]".repeat(127));
        let too_deep = format!("{}{}", "[".repeat(128), "]".repeat(128));
        assert!(serde_json::from_str::<serde_json::Value>(&ok_nested).is_ok());
        assert!(serde_json::from_str::<serde_json::Value>(&too_deep).is_err());
        assert!(is_valid_json_value(&ok_nested));
        assert!(!is_valid_json_value(&too_deep));

        let borrowed =
            deserialize_seeded("\"plain\"", std::marker::PhantomData::<ZeroCopyCowStr<'_>>)
                .expect("borrowed")
                .0;
        assert!(matches!(borrowed, Cow::Borrowed("plain")));
        let owned = deserialize_seeded("\"a\\nb\"", std::marker::PhantomData::<ZeroCopyCowStr<'_>>)
            .expect("escaped")
            .0;
        assert!(matches!(owned, Cow::Owned(ref s) if s == "a\nb"));
        assert_eq!(std::mem::size_of::<JsonScanError>(), 0);
    }
}
