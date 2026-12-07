//! Read-only live conformance check against the relay:
//! decrypts real sessions (keys from ~/.happy/sessions.json) and machines (machineKey), parses
//! everything into the typed schemas, and checks each re-serializes to the identical JSON
//! (no field lost or altered). Prints counts only, never content.
//!
//! cargo run -p happy-protocol --example live_decode [server_url]
use std::collections::BTreeMap;

use happy_protocol::api::GetMessagesResponse;
use happy_protocol::messages::MessageContent;
use happy_protocol::state::{AgentState, DaemonState, MachineMetadata, Metadata};
use happy_protocol::*;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

fn round_trips<T: DeserializeOwned + Serialize>(v: &Value) -> Result<T, String> {
    let t: T = serde_json::from_value(v.clone()).map_err(|e| format!("parse: {e}"))?;
    let back = serde_json::to_value(&t).unwrap();
    if &back != v {
        let mut paths = Vec::new();
        diff("", v, &back, &mut paths);
        return Err(format!("differs at {}", paths.join(", ")));
    }
    Ok(t)
}

fn diff(path: &str, a: &Value, b: &Value, out: &mut Vec<String>) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys().filter(|k| !x.contains_key(*k))) {
                match (x.get(k), y.get(k)) {
                    (Some(p), Some(q)) => diff(&format!("{path}.{k}"), p, q, out),
                    (Some(p), None) => out.push(format!("{path}.{k} dropped({})", kind(p))),
                    (None, Some(_)) => out.push(format!("{path}.{k} added")),
                    _ => {}
                }
            }
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            for (i, (p, q)) in x.iter().zip(y).enumerate() {
                diff(&format!("{path}[{i}]"), p, q, out);
            }
        }
        _ if a != b => out.push(format!("{path} changed({}->{})", kind(a), kind(b))),
        _ => {}
    }
}

fn kind(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn main() {
    let server = std::env::args().nth(1).unwrap_or_else(|| "https://api.cluster-fluster.com".into());
    let home = std::env::var("HOME").unwrap();
    let creds: Value = serde_json::from_str(&std::fs::read_to_string(format!("{home}/.happy/access.key")).unwrap()).unwrap();
    let token = creds["token"].as_str().unwrap().to_owned();
    let local: Value = serde_json::from_str(&std::fs::read_to_string(format!("{home}/.happy/sessions.json")).unwrap()).unwrap();
    let http = reqwest::blocking::Client::new();
    let get = |path: &str| -> Value {
        http.get(format!("{server}{path}")).bearer_auth(&token).header("X-Happy-Client", "happy-rs/live-decode").send().unwrap().error_for_status().unwrap().json().unwrap()
    };
    let mut stats: BTreeMap<String, usize> = BTreeMap::new();
    let mut bump = |k: String| *stats.entry(k).or_default() += 1;

    // Machines: dataKey variant uses machineKey directly.
    if let Some(mk) = creds["encryption"]["machineKey"].as_str().and_then(b64::decode_array::<32>) {
        let key = EncryptionKey::new(mk, Variant::DataKey);
        for m in get("/v1/machines").as_array().unwrap() {
            match m["metadata"].as_str().and_then(|c| key.decrypt_b64::<Value>(c)) {
                None => bump("machine: not ours (other machineKey)".into()),
                Some(md) => {
                    bump(format!("machine metadata: {}", round_trips::<MachineMetadata>(&md).map(|_| "ok".to_string()).unwrap_or_else(|e| e)));
                    if let Some(ds) = m["daemonState"].as_str().and_then(|c| key.decrypt_b64::<Value>(c)) {
                        bump(format!("machine daemonState: {}", round_trips::<DaemonState>(&ds).map(|_| "ok".to_string()).unwrap_or_else(|e| e)));
                    }
                }
            }
        }
    }

    // Sessions with locally known keys.
    let remote = get("/v1/sessions");
    let remote: BTreeMap<&str, &Value> = remote["sessions"].as_array().unwrap().iter().map(|s| (s["id"].as_str().unwrap(), s)).collect();
    for (sid, rec) in local["sessions"].as_object().unwrap() {
        let (Some(k), Some(var)) = (rec["encryptionKey"].as_str().and_then(b64::decode_array::<32>), rec["encryptionVariant"].as_str()) else { continue };
        let key = EncryptionKey::new(k, if var == "legacy" { Variant::Legacy } else { Variant::DataKey });
        let Some(s) = remote.get(sid.as_str()) else {
            bump("session: not in latest 150".into());
            continue;
        };
        match s["metadata"].as_str().and_then(|c| key.decrypt_b64::<Value>(c)) {
            None => bump("session metadata: DECRYPT FAILED".into()),
            Some(md) => bump(format!("session metadata: {}", round_trips::<Metadata>(&md).map(|_| "ok".to_string()).unwrap_or_else(|e| e))),
        }
        if let Some(c) = s["agentState"].as_str() {
            match key.decrypt_b64::<Value>(c) {
                None => bump("agentState: DECRYPT FAILED".into()),
                Some(Value::Null) => bump("agentState: null".into()),
                Some(st) => bump(format!("agentState: {}", round_trips::<AgentState>(&st).map(|_| "ok".to_string()).unwrap_or_else(|e| e))),
            }
        }
        let seq = s["seq"].as_u64().unwrap_or(0);
        let page: GetMessagesResponse =
            serde_json::from_value(get(&format!("/v3/sessions/{sid}/messages?after_seq={}&limit=100", seq.saturating_sub(100)))).unwrap();
        for m in page.messages {
            let Some(body) = key.decrypt_b64::<Value>(&m.content.c) else {
                bump("message: DECRYPT FAILED".into());
                continue;
            };
            match round_trips::<MessageContent>(&body) {
                Ok(MessageContent::Session(p)) => {
                    let valid = p.content.validate().is_ok();
                    bump(format!("msg session/{}{}", p.content.ev.tag(), if valid { "" } else { " INVALID" }));
                }
                Ok(MessageContent::User(_)) => bump("msg user".into()),
                Ok(MessageContent::Agent(a)) => bump(format!("msg agent/{}", a.content.kind)),
                Err(e) => bump(format!("msg {} FAILED: {e}", body["role"])),
            }
        }
    }
    for (k, n) in stats {
        println!("{n:6}  {k}");
    }
}
