//! Shared golden-test harness: runs a case (same JSON format as `tests/golden/gen.mts`) through
//! the Rust port, normalizes nondeterministic fields and compares with the TS results.

#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use happy_protocol::session::TurnEndStatus;
use serde_json::{json, Map, Value};
use session_mappers::{
    close_claude_turn_with_status, convert_sdk_to_log, map_claude_log_message_to_session_envelopes,
    ClaudeSessionProtocolState, ConversionContext, PermissionResponseForLookup, PermissionResponseLookup,
    SdkToLogConverter,
};

fn strings(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array).map(|a| a.iter().map(|s| s.as_str().unwrap().to_owned()).collect()).unwrap_or_default()
}

fn init_state(init: Option<&Value>) -> ClaudeSessionProtocolState {
    let mut s = ClaudeSessionProtocolState::default();
    let Some(init) = init else { return s };
    s.current_turn_id = init.get("currentTurnId").and_then(Value::as_str).map(str::to_owned);
    if let Some(pairs) = init.get("providerSubagentToSessionSubagent").and_then(Value::as_array) {
        for p in pairs {
            s.provider_subagent_to_session_subagent
                .insert(p[0].as_str().unwrap().to_owned(), p[1].as_str().unwrap().to_owned());
        }
    }
    s.hidden_parent_tool_calls.extend(strings(init.get("hiddenParentToolCalls")));
    s.started_subagents.extend(strings(init.get("startedSubagents")));
    s.active_subagents.extend(strings(init.get("activeSubagents")));
    s
}

fn status(v: &Value) -> TurnEndStatus {
    serde_json::from_value(v.clone()).unwrap()
}

fn context(v: &Value) -> ConversionContext {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    ConversionContext { session_id: s("sessionId").unwrap(), cwd: s("cwd").unwrap(), version: s("version"), git_branch: s("gitBranch") }
}

fn responses(v: Option<&Value>) -> Option<Box<dyn PermissionResponseLookup + Send + Sync>> {
    let m = v?.as_object()?;
    let map: HashMap<String, PermissionResponseForLookup> = m
        .iter()
        .map(|(k, r)| {
            let s = |key: &str| r.get(key).and_then(Value::as_str).map(str::to_owned);
            (k.clone(), PermissionResponseForLookup { approved: r["approved"].as_bool().unwrap_or(false), mode: s("mode"), reason: s("reason") })
        })
        .collect();
    Some(Box::new(map))
}

fn err(e: impl std::fmt::Display) -> Value {
    json!({ "error": e.to_string() })
}

/// Run one case through the Rust port, producing results in the TS JSON shape.
pub fn run_case(case: &Value) -> Vec<Value> {
    let ops = case["ops"].as_array().unwrap();
    let mut out = Vec::new();
    if case["kind"] == "mapper" {
        let mut state = init_state(case.get("init"));
        for op in ops {
            let r = if op["op"] == "map" {
                map_claude_log_message_to_session_envelopes(&op["msg"], &mut state)
            } else {
                close_claude_turn_with_status(&mut state, status(&op["status"]))
            };
            out.push(match r {
                Ok(r) => json!({ "currentTurnId": r.current_turn_id, "envelopes": serde_json::to_value(&r.envelopes).unwrap() }),
                Err(e) => err(e),
            });
        }
    } else {
        let ctx = context(&case["context"]);
        let mut conv = SdkToLogConverter::new(ctx.clone(), responses(case.get("responses")));
        for op in ops {
            let line = match op["op"].as_str().unwrap() {
                "convert" => conv.convert(&op["msg"]),
                "oneoff" => convert_sdk_to_log(&op["msg"], ctx.clone(), responses(case.get("responses"))),
                "sidechainUser" => Ok(Some(conv.convert_sidechain_user_message(op["toolUseId"].as_str().unwrap(), op["content"].as_str().unwrap()))),
                "interrupted" => Ok(Some(conv.generate_interrupted_tool_result(op["toolUseId"].as_str().unwrap(), op.get("parentToolUseId").and_then(Value::as_str)))),
                "reset" => {
                    conv.reset_parent_chain();
                    Ok(None)
                }
                "updateSessionId" => {
                    conv.update_session_id(op["sessionId"].as_str().unwrap());
                    Ok(None)
                }
                other => panic!("unknown op {other}"),
            };
            out.push(match line {
                Ok(l) => json!({ "line": l }),
                Err(e) => err(e),
            });
        }
    }
    out
}

/// Maps random values to stable placeholders in order of first appearance.
#[derive(Default)]
struct Renamer(HashMap<String, String>, usize);

impl Renamer {
    fn rename(&mut self, prefix: &str, v: &mut Value) {
        if let Value::String(s) = v {
            let n = self.0.len();
            let name = self.0.entry(s.clone()).or_insert_with(|| format!("<{prefix}{n}>")).clone();
            *s = name;
        }
    }
}

/// Normalize a case's results in place: envelope `id`/`time`, turn ids, random tool-call ids
/// (calls that do not occur in the case input), converter `uuid`/`parentUuid`/`timestamp`.
pub fn normalize(case: &Value, results: &mut [Value]) {
    let mut input_strings = HashSet::new();
    collect_strings(&case["ops"], &mut input_strings);
    let mut turns = Renamer::default();
    let mut calls = Renamer::default();
    let mut uuids = Renamer::default();
    for r in results.iter_mut() {
        if r.get("error").is_some() {
            *r = json!({ "error": true });
            continue;
        }
        if let Some(t) = r.get_mut("currentTurnId") {
            turns.rename("turn", t);
        }
        if let Some(envs) = r.get_mut("envelopes").and_then(Value::as_array_mut) {
            for e in envs {
                e["id"] = json!("<id>");
                e["time"] = json!(0);
                if let Some(t) = e.get_mut("turn") {
                    turns.rename("turn", t);
                }
                if let Some(c) = e.get_mut("ev").and_then(|ev| ev.get_mut("call")) {
                    if !input_strings.contains(c.as_str().unwrap()) {
                        calls.rename("call", c);
                    }
                }
            }
        }
        if let Some(line) = r.get_mut("line").and_then(Value::as_object_mut) {
            for k in ["uuid", "parentUuid"] {
                if let Some(v) = line.get_mut(k) {
                    uuids.rename("uuid", v);
                }
            }
            if line.contains_key("timestamp") {
                line.insert("timestamp".into(), json!("<ts>"));
            }
        }
    }
}

fn collect_strings<'a>(v: &'a Value, out: &mut HashSet<&'a str>) {
    match v {
        Value::String(s) => {
            out.insert(s);
        }
        Value::Array(a) => a.iter().for_each(|v| collect_strings(v, out)),
        Value::Object(m) => m.values().for_each(|v| collect_strings(v, out)),
        _ => {}
    }
}

/// Deep equality with JS number semantics (1 == 1.0). `ordered` also requires identical object
/// key order (used for converter output, whose key order is part of the contract).
pub fn js_eq(a: &Value, b: &Value, ordered: bool) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (x.as_u64(), y.as_u64()) {
            (Some(x), Some(y)) => x == y,
            _ => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(x, y)| js_eq(x, y, ordered)),
        (Value::Object(x), Value::Object(y)) => obj_eq(x, y, ordered),
        _ => a == b,
    }
}

fn obj_eq(x: &Map<String, Value>, y: &Map<String, Value>, ordered: bool) -> bool {
    if x.len() != y.len() {
        return false;
    }
    if ordered && !x.keys().eq(y.keys()) {
        return false;
    }
    x.iter().all(|(k, v)| y.get(k).is_some_and(|w| js_eq(v, w, ordered)))
}

/// Compare TS vs Rust results of one case; returns a description of the first mismatch.
pub fn compare_case(case: &Value, ts: &[Value]) -> Result<usize, String> {
    let mut ts = ts.to_vec();
    let mut rs = run_case(case);
    normalize(case, &mut ts);
    normalize(case, &mut rs);
    let ordered = case["kind"] == "converter";
    if ts.len() != rs.len() {
        return Err(format!("result count {} (ts) vs {} (rust)", ts.len(), rs.len()));
    }
    let mut envelopes = 0;
    for (i, (t, r)) in ts.iter().zip(&rs).enumerate() {
        if !js_eq(t, r, ordered) {
            let snip = |v: &Value| v.to_string().chars().take(1500).collect::<String>();
            let line = case["ops"][i].get("msg").and_then(|m| m.get("uuid")).cloned().unwrap_or(Value::Null);
            return Err(format!("op #{i} (msg uuid {line}) differs\n  ts:   {}\n  rust: {}", snip(t), snip(r)));
        }
        envelopes += t.get("envelopes").and_then(Value::as_array).map_or(0, Vec::len) + usize::from(t.get("line").is_some_and(|l| !l.is_null()));
    }
    Ok(envelopes)
}

pub fn happy_root() -> PathBuf {
    std::env::var_os("HAPPY_ROOT").map(PathBuf::from).unwrap_or_else(|| home().join("projects/happy"))
}

pub fn home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// `tsx` from the happy checkout, plus a PATH with node >= 20 if the nvm install exists.
pub fn tsx() -> Option<(PathBuf, String)> {
    let tsx = happy_root().join("node_modules/.bin/tsx");
    if !tsx.exists() {
        return None;
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    let nvm = home().join(".nvm/versions/node/v24.12.0/bin");
    if nvm.exists() {
        path = format!("{}:{path}", nvm.display());
    }
    Some((tsx, path))
}
