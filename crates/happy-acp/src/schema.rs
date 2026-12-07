//! Incoming-message validation with the semantics of the TS SDK's zod schemas.
//!
//! `@agentclientprotocol/sdk` 0.14.1 runs every request/notification the agent sends to the
//! client through `zod.parse` before calling the client handlers: unknown keys are stripped,
//! unknown enum values / union variants reject the whole message, `.default()`s are filled in, and
//! explicit `null`s are kept. Responses are *not* validated. The typed structs of the Rust crate
//! (`agent-client-protocol` 0.9.4) differ on exactly the fields happy-cli forwards (they drop
//! `kind: "other"`, `status: "pending"`, empty `content`/`locations` arrays and `null`s on
//! re-serialization, and coerce unknown tool kinds to `other`), so the normalization here is
//! driven by the SDK's own JSON Schema (`schema/acp-schema-0.14.1.json`, shipped in the npm
//! package next to the generated zod code) and checked against the real zod parser by the golden
//! tests.

use std::sync::OnceLock;

use serde_json::{Map, Value};

static SCHEMA: OnceLock<Value> = OnceLock::new();

fn schema() -> &'static Value {
    SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!("../schema/acp-schema-0.14.1.json"))
            .expect("bundled ACP schema")
    })
}

fn defs() -> &'static Map<String, Value> {
    schema()["$defs"].as_object().expect("$defs")
}

/// `z<Def>.parse(value)`: the normalized value or a validation error (path + reason).
pub fn parse(def: &str, value: &Value) -> Result<Value, String> {
    let node = defs()
        .get(def)
        .ok_or_else(|| format!("unknown schema type {def}"))?;
    parse_node(node, value, def)
}

fn resolve(r: &str) -> Result<&'static Value, String> {
    let name = r
        .strip_prefix("#/$defs/")
        .ok_or_else(|| format!("unsupported $ref {r}"))?;
    defs().get(name).ok_or_else(|| format!("unknown $ref {r}"))
}

fn type_matches(t: &str, v: &Value) -> bool {
    match t {
        "null" => v.is_null(),
        "boolean" => v.is_boolean(),
        "string" => v.is_string(),
        "object" => v.is_object(),
        "array" => v.is_array(),
        "number" => v.is_number(),
        "integer" => match v {
            Value::Number(n) => {
                n.is_i64()
                    || n.is_u64()
                    || n.as_f64()
                        .is_some_and(|f| f.fract() == 0.0 && f.is_finite())
            }
            _ => false,
        },
        _ => true,
    }
}

/// zod `mergeValues` for intersections (`a.and(b)`): objects merge key-wise (a's keys first).
fn merge(a: Value, b: Value, path: &str) -> Result<Value, String> {
    match (a, b) {
        (Value::Object(mut a), Value::Object(b)) => {
            for (k, bv) in b {
                let merged = match a.remove(&k) {
                    Some(av) => merge(av, bv, path)?,
                    None => bv,
                };
                a.insert(k, merged);
            }
            Ok(Value::Object(a))
        }
        (Value::Array(a), Value::Array(b)) => {
            if a.len() != b.len() {
                return Err(format!("{path}: unmergable intersection"));
            }
            a.into_iter()
                .zip(b)
                .map(|(x, y)| merge(x, y, path))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        (a, b) if a == b => Ok(a),
        _ => Err(format!("{path}: unmergable intersection")),
    }
}

fn parse_node(node: &Value, v: &Value, path: &str) -> Result<Value, String> {
    let obj = match node {
        Value::Bool(true) => return Ok(v.clone()),
        Value::Bool(false) => return Err(format!("{path}: never")),
        Value::Object(o) => o,
        _ => return Err(format!("{path}: bad schema node")),
    };
    let mut parts: Vec<Value> = Vec::new();
    if let Some(Value::String(r)) = obj.get("$ref") {
        parts.push(parse_node(resolve(r)?, v, path)?);
    }
    if let Some(Value::Array(all)) = obj.get("allOf") {
        for n in all {
            parts.push(parse_node(n, v, path)?);
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let Some(Value::Array(alts)) = obj.get(key) {
            let mut last = None;
            let mut ok = None;
            for n in alts {
                match parse_node(n, v, path) {
                    Ok(r) => {
                        ok = Some(r);
                        break;
                    }
                    Err(e) => last = Some(e),
                }
            }
            match ok {
                Some(r) => parts.push(r),
                None => {
                    return Err(last.unwrap_or_else(|| format!("{path}: no union variant matched")))
                }
            }
        }
    }
    let has_base = [
        "type",
        "properties",
        "const",
        "enum",
        "items",
        "additionalProperties",
        "required",
    ]
    .iter()
    .any(|k| obj.contains_key(*k));
    if has_base || parts.is_empty() {
        parts.push(parse_base(obj, v, path)?);
    }
    let mut it = parts.into_iter();
    let first = it.next().unwrap();
    it.try_fold(first, |acc, p| merge(acc, p, path))
}

fn parse_base(obj: &Map<String, Value>, v: &Value, path: &str) -> Result<Value, String> {
    // The SDK's zod generator emits plain `z.number()` for 64-bit integers (no int/range checks).
    let lax = matches!(
        obj.get("format").and_then(Value::as_str),
        Some("int64" | "uint64")
    );
    let type_matches = |t: &str, v: &Value| {
        if lax && t == "integer" {
            v.is_number()
        } else {
            type_matches(t, v)
        }
    };
    if let Some(c) = obj.get("const") {
        if c != v {
            return Err(format!("{path}: expected {c}"));
        }
    }
    if let Some(Value::Array(e)) = obj.get("enum") {
        if !e.contains(v) {
            return Err(format!("{path}: invalid enum value"));
        }
    }
    match obj.get("type") {
        Some(Value::String(t)) if !type_matches(t, v) => {
            return Err(format!("{path}: expected {t}"))
        }
        Some(Value::Array(ts))
            if !ts
                .iter()
                .filter_map(Value::as_str)
                .any(|t| type_matches(t, v)) =>
        {
            return Err(format!(
                "{path}: expected one of {}",
                Value::Array(ts.clone())
            ))
        }
        _ => {}
    }
    if let (Value::Number(n), false) = (v, lax) {
        if let (Some(min), Some(x)) = (obj.get("minimum").and_then(Value::as_f64), n.as_f64()) {
            if x < min {
                return Err(format!("{path}: below minimum"));
            }
        }
        if let (Some(max), Some(x)) = (obj.get("maximum").and_then(Value::as_f64), n.as_f64()) {
            if x > max {
                return Err(format!("{path}: above maximum"));
            }
        }
    }
    match v {
        Value::Object(input)
            if obj.contains_key("properties")
                || obj.contains_key("additionalProperties")
                || obj.contains_key("required") =>
        {
            let mut out = Map::new();
            let props = obj.get("properties").and_then(Value::as_object);
            let required: Vec<&str> = obj
                .get("required")
                .and_then(Value::as_array)
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if let Some(props) = props {
                for (k, ps) in props {
                    match input.get(k) {
                        Some(pv) => {
                            out.insert(k.clone(), parse_node(ps, pv, &format!("{path}.{k}"))?);
                        }
                        None => {
                            if required.contains(&k.as_str()) {
                                return Err(format!("{path}.{k}: required"));
                            }
                            if let Some(d) = ps.get("default") {
                                out.insert(k.clone(), d.clone());
                            }
                        }
                    }
                }
            }
            for r in &required {
                if !input.contains_key(*r) && !props.is_some_and(|p| p.contains_key(*r)) {
                    return Err(format!("{path}.{r}: required"));
                }
            }
            match obj.get("additionalProperties") {
                Some(Value::Bool(true)) => {
                    for (k, x) in input {
                        if !out.contains_key(k) && !props.is_some_and(|p| p.contains_key(k)) {
                            out.insert(k.clone(), x.clone());
                        }
                    }
                }
                Some(s @ Value::Object(_)) => {
                    for (k, x) in input {
                        if !props.is_some_and(|p| p.contains_key(k)) {
                            out.insert(k.clone(), parse_node(s, x, &format!("{path}.{k}"))?);
                        }
                    }
                }
                _ => {}
            }
            Ok(Value::Object(out))
        }
        Value::Array(items) if obj.contains_key("items") => {
            let is = &obj["items"];
            items
                .iter()
                .enumerate()
                .map(|(i, x)| parse_node(is, x, &format!("{path}[{i}]")))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array)
        }
        other => Ok(other.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_and_keeps_nulls() {
        let r = parse("SessionNotification", &json!({"sessionId": "s", "update": {"sessionUpdate": "tool_call_update", "toolCallId": "x", "status": "completed", "content": null, "extra": 1, "kind": "execute"}})).unwrap();
        assert_eq!(
            r,
            json!({"sessionId": "s", "update": {"content": null, "kind": "execute", "status": "completed", "toolCallId": "x", "sessionUpdate": "tool_call_update"}})
        );
        assert!(parse(
            "SessionNotification",
            &json!({"sessionId": "s", "update": {"sessionUpdate": "weird"}})
        )
        .is_err());
        assert!(parse("SessionNotification", &json!({"sessionId": "s", "update": {"sessionUpdate": "tool_call", "toolCallId": "x", "title": "t", "kind": "bogus"}})).is_err());
        let p = parse("RequestPermissionRequest", &json!({"sessionId": "s", "options": [], "toolCall": {"toolCallId": "t", "id": "zz", "kind": "other", "content": []}})).unwrap();
        assert_eq!(
            p["toolCall"],
            json!({"content": [], "kind": "other", "toolCallId": "t"})
        );
    }
}
