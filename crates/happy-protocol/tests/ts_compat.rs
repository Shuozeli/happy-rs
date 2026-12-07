//! Conformance against the real TypeScript implementation.
//! - TS -> Rust: `tests/vectors/ts_vectors.json` (regenerate: `tsx tests/vectors/gen.mts <happy root>`).
//! - Rust -> TS: writes Rust output and runs `tests/vectors/verify.mts` with the TS code (skipped if
//!   tsx / the happy checkout are missing; set HAPPY_ROOT to override ~/projects/happy).

use std::path::PathBuf;

use ed25519_dalek::{Signature, VerifyingKey};
use happy_protocol::crypto::*;
use happy_protocol::session::SessionEnvelope;
use happy_protocol::*;
use serde_json::{json, Value};

fn vectors() -> Value {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/ts_vectors.json");
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn k32(v: &Value) -> [u8; 32] {
    b64::decode_array(v.as_str().unwrap()).unwrap()
}

fn bytes(v: &Value) -> Vec<u8> {
    b64::decode(v.as_str().unwrap()).unwrap()
}

#[test]
fn ts_legacy_and_datakey_decrypt() {
    let v = vectors();
    let legacy = EncryptionKey::new(k32(&v["legacy"]["key"]), Variant::Legacy);
    assert_eq!(legacy.decrypt_b64::<Value>(v["legacy"]["bundle"].as_str().unwrap()).unwrap(), v["legacy"]["plaintext"]);
    let dk = EncryptionKey::new(k32(&v["dataKey"]["key"]), Variant::DataKey);
    assert_eq!(dk.decrypt_b64::<Value>(v["dataKey"]["bundle"].as_str().unwrap()).unwrap(), v["dataKey"]["plaintext"]);
    // Wrong variant / key must fail, not garble.
    assert!(EncryptionKey::new(k32(&v["dataKey"]["key"]), Variant::Legacy).decrypt_b64::<Value>(v["dataKey"]["bundle"].as_str().unwrap()).is_none());
    assert!(EncryptionKey::new([9; 32], Variant::DataKey).decrypt_b64::<Value>(v["dataKey"]["bundle"].as_str().unwrap()).is_none());
}

#[test]
fn ts_blob_sealed_and_wrapped_key() {
    let v = vectors();
    assert_eq!(secretbox_open(&k32(&v["blob"]["key"]), &bytes(&v["blob"]["bundle"])).unwrap(), bytes(&v["blob"]["data"]));

    let seed = bytes(&v["sealed"]["seed"]);
    assert_eq!(content_public_key_from_seed(&seed), k32(&v["sealed"]["recipientPub"]));
    let sk = content_secret_key_from_seed(&seed);
    assert_eq!(open_sealed(&bytes(&v["sealed"]["bundle"]), &sk).unwrap(), bytes(&v["sealed"]["data"]));
    assert_eq!(unwrap_data_key(&bytes(&v["wrappedDataKey"]["wrapped"]), &sk).unwrap(), k32(&v["wrappedDataKey"]["key"]));
}

#[test]
fn ts_auth_challenge_verifies() {
    let v = vectors();
    let seed = k32(&v["auth"]["seed"]);
    let ours = auth_challenge(&seed);
    assert_eq!(ours.public_key, k32(&v["auth"]["publicKey"]), "same ed25519 key from seed");
    let vk = VerifyingKey::from_bytes(&ours.public_key).unwrap();
    let sig: [u8; 64] = bytes(&v["auth"]["signature"]).try_into().unwrap();
    vk.verify_strict(&bytes(&v["auth"]["challenge"]), &Signature::from_bytes(&sig)).unwrap();
}

#[test]
fn ts_derive_key() {
    for c in vectors()["deriveKey"].as_array().unwrap() {
        let path: Vec<&str> = c["path"].as_array().unwrap().iter().map(|p| p.as_str().unwrap()).collect();
        let key = derive_key(&bytes(&c["master"]), c["usage"].as_str().unwrap(), &path);
        let hex: String = key.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, c["key"].as_str().unwrap(), "{c}");
    }
}

#[test]
fn ts_deterministic_json_and_hash() {
    let v = vectors();
    for h in v["hashes"].as_array().unwrap() {
        // ts_vectors.json went through JSON.stringify, so `-0` arrived as 0; values are otherwise exact.
        assert_eq!(djson::stringify(&h["value"]), h["json"].as_str().unwrap());
        assert_eq!(djson::hash_object(&h["value"], djson::HashEncoding::Hex), h["hex"].as_str().unwrap());
        assert_eq!(djson::object_key(&h["value"]), h["b64url"].as_str().unwrap());
    }
    // `{isPlan:false, model:undefined}` == ModeHashInput with model None.
    assert_eq!(mode_hash(&ModeHashInput { is_plan: false, ..Default::default() }), v["undefinedHash"]["hex"].as_str().unwrap());
    // First hash case is a real mode-hash input.
    assert_eq!(
        mode_hash(&ModeHashInput { model: Some("opus"), effort: Some("medium"), ..Default::default() }),
        v["hashes"][0]["hex"].as_str().unwrap()
    );
}

#[test]
fn ts_cuid2() {
    let v = vectors();
    for id in v["cuids"].as_array().unwrap() {
        let id = id.as_str().unwrap();
        assert!(cuid2::is_cuid(id) && id.len() == 24 && id.as_bytes()[0].is_ascii_lowercase());
    }
    for c in v["isCuid"].as_array().unwrap() {
        assert_eq!(cuid2::is_cuid(c["s"].as_str().unwrap()), c["ok"].as_bool().unwrap(), "{c}");
    }
    let ours = cuid2::create_id();
    assert!(cuid2::is_cuid(&ours) && ours.len() == 24 && ours.as_bytes()[0].is_ascii_lowercase(), "{ours}");
}

#[test]
fn ts_envelope_round_trips_byte_exact() {
    let v = vectors();
    let env: SessionEnvelope = serde_json::from_value(v["envelope"].clone()).unwrap();
    env.validate().unwrap();
    assert_eq!(serde_json::to_string(&env).unwrap(), serde_json::to_string(&v["envelope"]).unwrap());
}

#[test]
fn ts_strip_task_notifications() {
    for c in vectors()["strip"].as_array().unwrap() {
        assert_eq!(messages::strip_leading_task_notification_wrappers(c["s"].as_str().unwrap()), c["out"].as_str().unwrap());
    }
}

#[test]
fn rust_to_ts() {
    let root = std::env::var("HAPPY_ROOT").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(std::env::var("HOME").unwrap()).join("projects/happy"));
    let tsx = root.join("node_modules/.bin/tsx");
    if !tsx.exists() {
        eprintln!("skipping: {} missing", tsx.display());
        return;
    }
    let value = json!({"text": "héllo 你好 🚀", "n": 42, "arr": [1, null, true], "nested": {"a": "b"}});
    let legacy = EncryptionKey::new([1; 32], Variant::Legacy);
    let dk = EncryptionKey::random_data_key();
    let blob_key = [5u8; 32];
    let seed = [7u8; 32];
    let session_key = [200u8; 32];
    let auth = auth_challenge(&seed);
    let hashes = vectors()["hashes"].clone();
    let doc = json!({
        "legacy": {"key": b64::encode(&legacy.key), "bundle": legacy.encrypt_b64(&value)},
        "dataKey": {"key": b64::encode(&dk.key), "bundle": dk.encrypt_b64(&value)},
        "blob": {"key": b64::encode(&blob_key), "bundle": b64::encode(&secretbox_seal(&blob_key, b"blob bytes"))},
        "wrap": {"seed": b64::encode(&seed), "wrapped": b64::encode(&wrap_data_key(&session_key, &content_public_key_from_seed(&seed)))},
        "auth": {"seed": b64::encode(&seed), "challenge": b64::encode(&auth.challenge), "publicKey": b64::encode(&auth.public_key), "signature": b64::encode(&auth.signature)},
        "hashes": hashes,
    });
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("rust_vectors.json");
    std::fs::write(&f, doc.to_string()).unwrap();
    let node_bin = PathBuf::from(std::env::var("HOME").unwrap()).join(".nvm/versions/node/v24.12.0/bin");
    let path = format!("{}:{}", node_bin.display(), std::env::var("PATH").unwrap_or_default());
    let out = std::process::Command::new(&tsx)
        .env("PATH", path)
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/verify.mts"))
        .arg(&root)
        .arg(&f)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(r["legacy"], value);
    assert_eq!(r["dataKey"], value);
    assert_eq!(r["blob"], b64::encode(b"blob bytes"));
    assert_eq!(r["wrap"], b64::encode(&session_key));
    assert_eq!(r["authValid"], true);
    assert_eq!(r["authPubMatches"], true);
    for (i, h) in doc["hashes"].as_array().unwrap().iter().enumerate() {
        assert_eq!(r["hashes"][i]["json"], djson::stringify(&h["value"]));
        assert_eq!(r["hashes"][i]["hex"], djson::hash_object(&h["value"], djson::HashEncoding::Hex));
    }
}
