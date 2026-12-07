//! `deterministicStringify` / `hashObject` from `happy-cli/src/utils/deterministicJson.ts`,
//! reproducing JS `JSON.stringify` output exactly: keys sorted by UTF-16 code units (JS default
//! sort), JS `Number.prototype.toString` formatting, `undefined` omitted (Rust: absent / skipped).

use std::cmp::Ordering;

use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::b64;

/// JS `Array.prototype.sort()` default comparator on strings.
pub fn js_string_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// JS `Number.prototype.toString()` (and JSON number output) for an f64.
pub fn js_number(f: f64) -> String {
    if !f.is_finite() {
        return "null".into(); // JSON.stringify(NaN/Infinity) -> null
    }
    if f == 0.0 {
        return "0".into(); // includes -0
    }
    let neg = f < 0.0;
    // Rust's LowerExp prints the shortest round-trip digits: "d.ddddeN".
    let e = format!("{:e}", f.abs());
    let (mant, exp) = e.split_once('e').unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let body = if k <= n && n <= 21 {
        format!("{digits}{}", "0".repeat((n - k) as usize))
    } else if 0 < n && n <= 21 {
        format!("{}.{}", &digits[..n as usize], &digits[n as usize..])
    } else if -6 < n && n <= 0 {
        format!("0.{}{digits}", "0".repeat((-n) as usize))
    } else {
        let sign = if n - 1 < 0 { '-' } else { '+' };
        let e = (n - 1).abs();
        if k == 1 {
            format!("{digits}e{sign}{e}")
        } else {
            format!("{}.{}e{sign}{e}", &digits[..1], &digits[1..])
        }
    };
    if neg { format!("-{body}") } else { body }
}

/// Deterministic, JS-compatible JSON of any serializable value.
pub fn stringify<T: Serialize + ?Sized>(value: &T) -> String {
    let v = serde_json::to_value(value).expect("serializable");
    let mut out = String::new();
    write_value(&v, &mut out);
    out
}

fn write_value(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i.unsigned_abs() <= (1u64 << 53) {
                    out.push_str(&i.to_string());
                    return;
                }
            }
            if let Some(u) = n.as_u64() {
                if u <= (1u64 << 53) {
                    out.push_str(&u.to_string());
                    return;
                }
            }
            out.push_str(&js_number(n.as_f64().unwrap_or(f64::NAN)));
        }
        Value::String(s) => out.push_str(&serde_json::to_string(s).unwrap()),
        Value::Array(a) => {
            out.push('[');
            for (i, x) in a.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(x, out);
            }
            out.push(']');
        }
        Value::Object(o) => {
            let mut keys: Vec<&String> = o.keys().collect();
            keys.sort_by(|a, b| js_string_cmp(a, b));
            out.push('{');
            for (i, k) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(k).unwrap());
                out.push(':');
                write_value(&o[k], out);
            }
            out.push('}');
        }
    }
}

pub enum HashEncoding {
    Hex,
    Base64,
    Base64Url,
}

/// TS `hashObject(obj, undefined, encoding)`: sha256 of [`stringify`].
pub fn hash_object<T: Serialize + ?Sized>(value: &T, encoding: HashEncoding) -> String {
    let d = Sha256::digest(stringify(value).as_bytes());
    match encoding {
        HashEncoding::Hex => d.iter().map(|b| format!("{b:02x}")).collect(),
        HashEncoding::Base64 => b64::encode(&d),
        HashEncoding::Base64Url => b64::encode_url(&d),
    }
}

/// TS `objectKey(obj)`.
pub fn object_key<T: Serialize + ?Sized>(value: &T) -> String {
    hash_object(value, HashEncoding::Base64Url)
}
