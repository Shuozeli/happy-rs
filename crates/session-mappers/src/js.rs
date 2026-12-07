//! Small helpers reproducing JavaScript semantics the ported code depends on.

use indexmap::IndexMap;
use serde_json::{Map, Value};

/// JS truthiness of an optional JSON value (`None` = `undefined`).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `typeof v === 'string' && v.length > 0`.
pub fn non_empty_str(v: Option<&Value>) -> Option<&str> {
    match v {
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// `typeof v === 'string'`.
pub fn as_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
}

/// ECMAScript WhiteSpace + LineTerminator (what `String.prototype.trim` strips). Differs from
/// Rust's `char::is_whitespace`: JS strips U+FEFF but not U+0085.
pub fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\u{0009}' | '\u{000A}' | '\u{000B}' | '\u{000C}' | '\u{000D}' | '\u{0020}' | '\u{00A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

/// `String.prototype.trim`.
pub fn trim(s: &str) -> &str {
    s.trim_matches(is_js_whitespace)
}

/// `s.length` (UTF-16 code units).
pub fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `s.slice(0, n)` on UTF-16 code units. A surrogate pair split at the boundary would yield a lone
/// surrogate in JS; Rust strings cannot hold one, so it becomes U+FFFD (what
/// `String.prototype.toWellFormed` / any UTF-8 encoder on the wire produces).
pub fn utf16_prefix(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// A JS object literal under construction: ordered keys, where a value of `None` is a property
/// whose value is `undefined` (it keeps its position for later overrides but is dropped by
/// `JSON.stringify`). `set` on an existing key keeps the key's position, like spread/assignment.
#[derive(Debug, Default, Clone)]
pub struct JsObj(IndexMap<String, Option<Value>>);

impl JsObj {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, key: &str, value: Option<Value>) {
        if let Some(slot) = self.0.get_mut(key) {
            *slot = value;
        } else {
            self.0.insert(key.to_owned(), value);
        }
    }

    pub fn put(&mut self, key: &str, value: impl Into<Value>) {
        self.set(key, Some(value.into()));
    }

    /// `{ ...v }` for a JSON value: objects contribute their own keys, arrays their indices,
    /// strings one key per UTF-16 code unit (a lone surrogate becomes U+FFFD); other primitives
    /// contribute nothing.
    pub fn spread(&mut self, v: Option<&Value>) {
        match v {
            Some(Value::Object(m)) => {
                for (k, val) in m {
                    self.set(k, Some(val.clone()));
                }
            }
            Some(Value::Array(a)) => {
                for (i, val) in a.iter().enumerate() {
                    self.set(&i.to_string(), Some(val.clone()));
                }
            }
            Some(Value::String(s)) => {
                for (i, unit) in s.encode_utf16().enumerate() {
                    self.set(&i.to_string(), Some(Value::String(String::from_utf16_lossy(&[unit]))));
                }
            }
            _ => {}
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).and_then(Option::as_ref)
    }

    /// The JSON serialization: undefined-valued keys dropped and JS property order applied
    /// (array-index keys first in ascending numeric order, then the rest in insertion order).
    pub fn into_value(self) -> Value {
        let mut index_keys: Vec<(u32, String, Value)> = Vec::new();
        let mut rest = Vec::new();
        for (k, v) in self.0 {
            let Some(v) = v else { continue };
            match array_index(&k) {
                Some(i) => index_keys.push((i, k, v)),
                None => rest.push((k, v)),
            }
        }
        index_keys.sort_by_key(|(i, _, _)| *i);
        let mut m = Map::new();
        for (_, k, v) in index_keys {
            m.insert(k, v);
        }
        for (k, v) in rest {
            m.insert(k, v);
        }
        Value::Object(m)
    }
}

/// ECMAScript array index: canonical decimal `0..=2^32-2`.
fn array_index(k: &str) -> Option<u32> {
    if k.is_empty() || (k.len() > 1 && k.starts_with('0')) || !k.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    k.parse::<u32>().ok().filter(|i| *i != u32::MAX)
}

/// `new Date().toISOString()`.
pub fn iso_timestamp_now() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
    iso_timestamp(ms)
}

/// `new Date(ms).toISOString()` for years 0..=9999.
pub fn iso_timestamp(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rem = ms.rem_euclid(86_400_000);
    let (h, mi, s, milli) = (rem / 3_600_000, rem / 60_000 % 60, rem / 1000 % 60, rem % 1000);
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso() {
        assert_eq!(iso_timestamp(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_timestamp(1_796_577_911_308), "2026-12-06T17:25:11.308Z");
        assert_eq!(iso_timestamp(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }

    #[test]
    fn trim_matches_js() {
        assert_eq!(trim("\u{FEFF} a \u{0085}"), "a \u{0085}");
        assert_eq!(utf16_len("a😀"), 3);
        assert_eq!(utf16_prefix("a😀", 2), "a\u{FFFD}");
    }
}
