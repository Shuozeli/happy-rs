use happy_protocol::api::*;
use happy_protocol::messages::*;
use happy_protocol::session::*;
use happy_protocol::state::*;
use happy_protocol::*;
use serde_json::{json, Value};

#[test]
fn js_number_formatting() {
    use happy_protocol::djson::js_number;
    for (f, s) in [
        (0.1, "0.1"), (1e21, "1e+21"), (1e20, "100000000000000000000"), (1e-7, "1e-7"), (1.5e-7, "1.5e-7"),
        (0.000001, "0.000001"), (-1.25, "-1.25"), (5e-324, "5e-324"), (1e300, "1e+300"), (-0.0, "0"),
        (123.456, "123.456"), (2f64.powi(53), "9007199254740992"), (f64::NAN, "null"), (1.7976931348623157e308, "1.7976931348623157e+308"),
    ] {
        assert_eq!(js_number(f), s, "{f}");
    }
}

#[test]
fn utf16_key_order() {
    // U+1F600 (surrogates D83D..) sorts before U+FF61 in JS, after it in UTF-8 byte order.
    assert_eq!(djson::stringify(&json!({"\u{FF61}": 1, "\u{1F600}": 2})), "{\"😀\":2,\"｡\":1}");
}

#[test]
fn encryption_round_trip_and_tamper() {
    for variant in [Variant::Legacy, Variant::DataKey] {
        let k = EncryptionKey::new(crypto::random_array(), variant);
        let v = json!({"a": [1, 2, {"b": "ü"}]});
        let mut bundle = k.encrypt_json(&v);
        assert_eq!(k.decrypt_json::<Value>(&bundle).unwrap(), v);
        let last = bundle.len() - 1;
        bundle[last] ^= 1;
        assert!(k.decrypt_json::<Value>(&bundle).is_none(), "{variant:?} tamper detected");
        assert!(k.decrypt_bytes(&[]).is_none());
        assert!(k.decrypt_json::<Value>(&k.encrypt_bytes(b"")).is_none(), "TS 'undefined' (0-byte) -> None");
    }
    let dk = EncryptionKey::random_data_key();
    let b = dk.encrypt_bytes(b"x");
    assert_eq!((b[0], b.len()), (0, 1 + 12 + 1 + 16));
    let mut v1 = b.clone();
    v1[0] = 1;
    assert!(dk.decrypt_bytes(&v1).is_none(), "version byte must be 0");
}

#[test]
fn wrap_unwrap() {
    let seed = [3u8; 32];
    let key = [42u8; 32];
    let w = wrap_data_key_rt(&key, &seed);
    assert_eq!(w.0[0], 0);
    assert_eq!(w.0.len(), 1 + 32 + 24 + 32 + 16);
    assert_eq!(w.1, key);
}

fn wrap_data_key_rt(key: &[u8; 32], seed: &[u8; 32]) -> (Vec<u8>, [u8; 32]) {
    let w = crypto::wrap_data_key(key, &crypto::content_public_key_from_seed(seed));
    let k = crypto::unwrap_data_key(&w, &crypto::content_secret_key_from_seed(seed)).unwrap();
    (w, k)
}

#[test]
fn envelope_rules() {
    let ok = create_envelope(SessionRole::Agent, SessionEvent::Stop {}, EnvelopeOptions::default()).unwrap();
    assert!(cuid2::is_cuid(&ok.id) && ok.time > 1_600_000_000_000);
    assert!(create_envelope(SessionRole::User, SessionEvent::Service { text: "x".into() }, Default::default()).unwrap_err().0.contains("service"));
    assert!(create_envelope(SessionRole::User, SessionEvent::Start { title: None }, Default::default()).unwrap_err().0.contains("start events"));
    let bad_sub = EnvelopeOptions { subagent: Some("Not-Cuid".into()), ..Default::default() };
    assert!(create_envelope(SessionRole::Agent, SessionEvent::text("x"), bad_sub).is_err());
    // Empty optional strings are dropped like TS truthiness checks.
    let e = create_envelope(SessionRole::Agent, SessionEvent::text("x"), EnvelopeOptions { turn: Some(String::new()), ..Default::default() }).unwrap();
    assert!(e.turn.is_none());
    // Wire shape of unit-like events.
    assert_eq!(serde_json::to_value(SessionEvent::TurnStart {}).unwrap(), json!({"t": "turn-start"}));
    assert_eq!(serde_json::to_value(SessionEvent::TurnEnd { status: TurnEndStatus::Cancelled }).unwrap(), json!({"t": "turn-end", "status": "cancelled"}));
    assert_eq!(serde_json::to_value(SessionEvent::text("hi")).unwrap(), json!({"t": "text", "text": "hi"}));
}

#[test]
fn message_meta_nullable() {
    let m: MessageMeta = serde_json::from_value(json!({"model": null, "effort": "high", "permissionMode": "yolo"})).unwrap();
    assert_eq!(m.model, Nullable::Null);
    assert_eq!(m.effort, Nullable::Value("high".into()));
    assert_eq!(m.fallback_model, Nullable::Absent);
    assert_eq!(serde_json::to_value(&m).unwrap(), json!({"permissionMode": "yolo", "model": null, "effort": "high"}));
}

#[test]
fn message_content_shapes() {
    let cli = MessageContent::cli_envelope(create_envelope(SessionRole::Agent, SessionEvent::text("x"), Default::default()).unwrap());
    let v = serde_json::to_value(&cli).unwrap();
    assert_eq!(v["role"], "session");
    assert_eq!(v["meta"], json!({"sentFrom": "cli"}));
    let ev = serde_json::to_value(MessageContent::legacy_event(LegacyEvent::Message { message: "Aborted by user".into() })).unwrap();
    assert_eq!(ev["role"], "agent");
    assert_eq!(ev["content"]["type"], "event");
    assert_eq!(ev["content"]["data"], json!({"type": "message", "message": "Aborted by user"}));
    assert!(ev.get("meta").is_none());
    assert_eq!(serde_json::to_value(LegacyEvent::Ready {}).unwrap(), json!({"type": "ready"}));
}

#[test]
fn inbound_classification() {
    let u = Inbound::classify(json!({"role": "user", "content": {"type": "text", "text": "hi"}, "localKey": "k", "meta": {"sentFrom": "ios", "model": null}}));
    let Inbound::User(u) = u else { panic!() };
    assert_eq!((u.content.text.as_str(), u.local_key.as_deref()), ("hi", Some("k")));
    let f = Inbound::classify(json!({"role": "session", "content": {"type": "session", "data": {"id": "x", "time": 1, "role": "user",
        "ev": {"t": "file", "ref": "r", "name": "a.png", "size": 10, "image": {"width": 2, "height": 3}}}}}));
    assert!(matches!(f, Inbound::File(InboundFile { ev: SessionEvent::File { .. }, .. })));
    assert!(matches!(Inbound::classify(json!({"role": "agent", "content": {"type": "output"}})), Inbound::Other(_)));
}

#[test]
fn updates() {
    let c: UpdateContainer = serde_json::from_value(json!({"id": "u", "seq": 5, "createdAt": 1, "body": {
        "t": "new-message", "sid": "s", "message": {"id": "m", "seq": 9, "localId": null, "content": {"t": "encrypted", "c": "AAA="}, "createdAt": 1, "updatedAt": 2}}})).unwrap();
    assert!(matches!(c.typed_body(), Some(UpdateBody::NewMessage { message: SessionMessage { seq: 9, .. }, .. })));
    let s: UpdateBody = serde_json::from_value(json!({"t": "update-session", "id": "s", "agentState": {"version": 3, "value": null}, "metadata": null})).unwrap();
    assert!(matches!(s, UpdateBody::UpdateSession { metadata: None, agent_state: Some(Versioned { version: 3, value: None }), .. }));
    let unknown = UpdateContainer { id: "u".into(), seq: 1, created_at: 1, body: json!({"t": "new-feature"}) };
    assert!(unknown.typed_body().is_none());
}

#[test]
fn metadata_and_state_preserve_unknown_fields() {
    let raw = json!({"path": "/p", "host": "h", "homeDir": "/h", "happyHomeDir": "/h/.happy", "happyLibDir": "/l", "happyToolsDir": "/t",
        "lifecycleState": "archiveRequested", "dangerouslySkipPermissions": null, "futureField": {"x": 1}});
    let m: Metadata = serde_json::from_value(raw.clone()).unwrap();
    assert!(m.is_archive_signal());
    assert_eq!(m.dangerously_skip_permissions, Nullable::Null);
    assert_eq!(serde_json::to_value(&m).unwrap(), raw);

    let st = json!({"controlledByUser": false, "requests": {"t1": {"tool": "Bash", "arguments": {"command": "ls"}, "createdAt": 1}},
        "completedRequests": {"t0": {"tool": "Write", "arguments": {}, "createdAt": 1, "completedAt": 2, "status": "approved", "mode": "acceptEdits", "decision": "approved_for_session"}},
        "agentGoalStatus": {"source": "claude", "observedAt": 1, "status": "active", "sourceSessionId": "s", "text": "goal"}, "other": 1});
    let a: AgentState = serde_json::from_value(st.clone()).unwrap();
    assert_eq!(a.completed_requests.as_ref().unwrap()["t0"].mode, Some(PermissionMode::AcceptEdits));
    assert_eq!(serde_json::to_value(&a).unwrap(), st);
    assert_eq!(PermissionMode::Yolo.to_claude(), PermissionMode::BypassPermissions);
    assert_eq!(PermissionMode::parse("safe-yolo").unwrap().to_claude(), PermissionMode::Default);
}

#[test]
fn cas_ack() {
    let a: CasAck = serde_json::from_value(json!({"result": "version-mismatch", "version": 7, "agentState": "enc"})).unwrap();
    assert_eq!(a.outcome("agentState"), CasOutcome::VersionMismatch { version: 7, value: Some("enc".into()) });
    let e: CasAck = serde_json::from_value(json!({"result": "error"})).unwrap();
    assert_eq!(e.outcome("metadata"), CasOutcome::Error);
    assert_eq!(rpc_method("sid", "bash"), "sid:bash");
}
