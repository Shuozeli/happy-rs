//! Wire compatibility with the official Rust ACP crate pinned at the version matching
//! `@agentclientprotocol/sdk` 0.14.1 (`agent-client-protocol` 0.9.4 / schema 0.10.8, protocol v1):
//! - every request/notification the backend sends (recorded by the fake agent in the golden
//!   process scenarios) deserializes into the crate's typed request structs;
//! - every agent->client message that zod accepted in the golden schema cases is also accepted by
//!   the crate's types, and vice versa for the rejected ones (except where noted).

use agent_client_protocol as acp;
use serde_json::Value;

fn golden() -> Value {
    serde_json::from_str(include_str!("fixtures/golden.json")).unwrap()
}

fn typed_ok(method: &str, params: &Value) -> Result<(), String> {
    let p = params.clone();
    let r = match method {
        "initialize" => serde_json::from_value::<acp::InitializeRequest>(p).map(drop),
        "session/new" => serde_json::from_value::<acp::NewSessionRequest>(p).map(drop),
        "session/prompt" => serde_json::from_value::<acp::PromptRequest>(p).map(drop),
        "session/cancel" => serde_json::from_value::<acp::CancelNotification>(p).map(drop),
        "session/set_mode" => serde_json::from_value::<acp::SetSessionModeRequest>(p).map(drop),
        "session/set_model" => serde_json::from_value::<acp::SetSessionModelRequest>(p).map(drop),
        "session/set_config_option" => {
            serde_json::from_value::<acp::SetSessionConfigOptionRequest>(p).map(drop)
        }
        m => return Err(format!("unexpected method {m}")),
    };
    r.map_err(|e| e.to_string())
}

#[test]
fn outgoing_requests_match_official_types() {
    let mut n = 0;
    for c in golden()["process"].as_array().unwrap() {
        for r in c["received"].as_array().unwrap() {
            let m = &r["recv"];
            if let Some(method) = m["method"].as_str() {
                typed_ok(method, &m["params"])
                    .unwrap_or_else(|e| panic!("{} {method}: {e}", c["name"]));
                n += 1;
            } else if let Some(result) = m.get("result").filter(|r| r.get("outcome").is_some()) {
                // Our answers to session/request_permission.
                serde_json::from_value::<acp::RequestPermissionResponse>(result.clone()).unwrap();
                n += 1;
            }
        }
    }
    assert!(n > 20, "{n}");
    assert_eq!(serde_json::to_value(acp::ProtocolVersion::V1).unwrap(), 1);
    assert_eq!(
        acp::AGENT_METHOD_NAMES.session_set_model,
        "session/set_model"
    );
}

#[test]
fn incoming_messages_accepted_like_zod() {
    let mut agree = 0;
    let mut known_diffs = Vec::new();
    for c in golden()["schema"].as_array().unwrap() {
        let def = c["def"].as_str().unwrap();
        let input = c["input"].clone();
        let typed = match def {
            "SessionNotification" => {
                serde_json::from_value::<acp::SessionNotification>(input.clone()).is_ok()
            }
            "RequestPermissionRequest" => {
                serde_json::from_value::<acp::RequestPermissionRequest>(input.clone()).is_ok()
            }
            "ReadTextFileRequest" => {
                serde_json::from_value::<acp::ReadTextFileRequest>(input.clone()).is_ok()
            }
            "WriteTextFileRequest" => {
                serde_json::from_value::<acp::WriteTextFileRequest>(input.clone()).is_ok()
            }
            "CreateTerminalRequest" => {
                serde_json::from_value::<acp::CreateTerminalRequest>(input.clone()).is_ok()
            }
            _ => continue,
        };
        if typed == c["ok"].as_bool().unwrap() {
            agree += 1;
        } else {
            known_diffs.push(format!("{def} {input} zod={} typed={typed}", c["ok"]));
        }
    }
    for d in &known_diffs {
        eprintln!("typed-vs-zod difference: {d}");
    }
    // Known differences (3 of the cases): the typed crate accepts unknown tool `kind`s (they
    // become `other` via `#[serde(other)]`, zod rejects the message) and rejects negative /
    // fractional 64-bit counters that zod's plain `z.number()` accepts. Together with the lossy
    // re-serialization this is why incoming messages are validated with the SDK's schema instead
    // (see `schema.rs`).
    assert!(agree >= 35, "agree={agree}, diffs={known_diffs:#?}");
}
