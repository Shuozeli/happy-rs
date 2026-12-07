//! `openclaw/openclawAuth.ts`: Ed25519 device identity + device auth token, stored as JSON under
//! `<homeDir>/openclaw/` (the TS runner passes `os.homedir()`, so the files are
//! `~/openclaw/device-identity.json` and `~/openclaw/device-auth-token.json` — shared with
//! happy-cli, so a device paired by one is paired for both).

use std::path::{Path, PathBuf};

use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, URL_SAFE_NO_PAD};
use base64::engine::DecodePaddingMode;
use base64::Engine;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

pub const OPENCLAW_DIR_NAME: &str = "openclaw";
pub const DEVICE_IDENTITY_FILE: &str = "device-identity.json";
pub const DEVICE_AUTH_TOKEN_FILE: &str = "device-auth-token.json";

/// `DeviceIdentity` (keys base64url, no padding; `deviceId` = hex SHA-256 of the public key).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdentity {
    pub device_id: String,
    pub public_key: String,
    pub private_key: String,
}

/// `StoredDeviceAuthToken`.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredDeviceAuthToken {
    pub token: String,
    pub role: String,
    pub scopes: Vec<String>,
    pub created_at_ms: i64,
}

/// `base64UrlEncode`.
pub fn base64_url_encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

const LENIENT_STANDARD: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// `base64UrlDecode` (`-`/`_` mapped to `+`/`/`, padding optional). `None` where `atob` throws.
pub fn base64_url_decode(input: &str) -> Option<Vec<u8>> {
    let normalized: String = input
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            c => c,
        })
        .collect();
    LENIENT_STANDARD
        .decode(normalized.trim_end_matches('='))
        .ok()
}

/// `fingerprintPublicKey`: lowercase hex SHA-256.
pub fn fingerprint_public_key(public_key: &[u8]) -> String {
    Sha256::digest(public_key)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

pub fn openclaw_dir(home_dir: &Path) -> PathBuf {
    home_dir.join(OPENCLAW_DIR_NAME)
}

fn read_json_file(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// `writeJsonFile`: `JSON.stringify(data, null, 2)` (no trailing newline), creating the directory.
fn write_json_file(path: &Path, data: &Value) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_string_pretty(data).unwrap())
}

/// Identity from a 32-byte Ed25519 secret key (seed), as `generateDeviceIdentity` derives it.
pub fn identity_from_secret(secret: &[u8; 32]) -> DeviceIdentity {
    let sk = SigningKey::from_bytes(secret);
    let public = sk.verifying_key().to_bytes();
    DeviceIdentity {
        device_id: fingerprint_public_key(&public),
        public_key: base64_url_encode(&public),
        private_key: base64_url_encode(secret),
    }
}

fn generate_device_identity() -> DeviceIdentity {
    let secret: [u8; 32] = rand::random();
    identity_from_secret(&secret)
}

/// `loadOrCreateDeviceIdentity(homeDir)`: a stored v1 identity is reused (its `deviceId` is
/// re-derived from the public key and the file rewritten when it differs); otherwise a new one
/// is generated and stored.
pub fn load_or_create_device_identity(home_dir: &Path) -> std::io::Result<DeviceIdentity> {
    let path = openclaw_dir(home_dir).join(DEVICE_IDENTITY_FILE);
    if let Some(Value::Object(stored)) = read_json_file(&path) {
        let v1 = stored.get("version").and_then(Value::as_f64) == Some(1.0);
        if let (true, Some(Value::String(public_key)), Some(Value::String(private_key))) =
            (v1, stored.get("publicKey"), stored.get("privateKey"))
        {
            // `atob` throws on invalid input; TS would reject the whole connect then.
            let derived =
                fingerprint_public_key(&base64_url_decode(public_key).ok_or_else(|| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid character")
                })?);
            if stored.get("deviceId").and_then(Value::as_str) != Some(derived.as_str()) {
                let mut updated: Map<String, Value> = stored.clone();
                updated.insert("deviceId".into(), Value::String(derived.clone()));
                write_json_file(&path, &Value::Object(updated))?;
            }
            return Ok(DeviceIdentity {
                device_id: derived,
                public_key: public_key.clone(),
                private_key: private_key.clone(),
            });
        }
    }
    let identity = generate_device_identity();
    write_json_file(
        &path,
        &json!({
            "version": 1,
            "deviceId": identity.device_id,
            "publicKey": identity.public_key,
            "privateKey": identity.private_key,
            "createdAtMs": happy_protocol::session::now_ms(),
        }),
    )?;
    Ok(identity)
}

/// `loadDeviceAuthToken(homeDir)`: the stored token file (any JSON object; only the fields used
/// by the connect handshake are read).
pub fn load_device_auth_token(home_dir: &Path) -> Option<StoredDeviceAuthToken> {
    let v = read_json_file(&openclaw_dir(home_dir).join(DEVICE_AUTH_TOKEN_FILE))?;
    if v.is_null() {
        return None;
    }
    Some(StoredDeviceAuthToken {
        token: v["token"].as_str().unwrap_or_default().to_owned(),
        role: v["role"].as_str().unwrap_or_default().to_owned(),
        scopes: v["scopes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default(),
        created_at_ms: v["createdAtMs"].as_i64().unwrap_or_default(),
    })
}

/// `storeDeviceAuthToken(homeDir, {token, role, scopes})`.
pub fn store_device_auth_token(
    home_dir: &Path,
    token: &str,
    role: &str,
    scopes: &[String],
) -> std::io::Result<()> {
    write_json_file(
        &openclaw_dir(home_dir).join(DEVICE_AUTH_TOKEN_FILE),
        &json!({
            "token": token,
            "role": role,
            "scopes": scopes,
            "createdAtMs": happy_protocol::session::now_ms(),
        }),
    )
}

/// `clearDeviceIdentity(homeDir)`.
pub fn clear_device_identity(home_dir: &Path) {
    let dir = openclaw_dir(home_dir);
    let _ = std::fs::remove_file(dir.join(DEVICE_IDENTITY_FILE));
    let _ = std::fs::remove_file(dir.join(DEVICE_AUTH_TOKEN_FILE));
}

/// Inputs of `buildDeviceAuthPayload`.
#[derive(Debug, Clone)]
pub struct DeviceAuthPayload<'a> {
    pub device_id: &'a str,
    pub client_id: &'a str,
    pub client_mode: &'a str,
    pub role: &'a str,
    pub scopes: &'a [String],
    pub signed_at_ms: i64,
    pub token: Option<&'a str>,
    pub nonce: &'a str,
}

/// `buildDeviceAuthPayload`: `v2|deviceId|clientId|clientMode|role|scopes,…|signedAtMs|token|nonce`.
pub fn build_device_auth_payload(p: &DeviceAuthPayload<'_>) -> String {
    [
        "v2",
        p.device_id,
        p.client_id,
        p.client_mode,
        p.role,
        &p.scopes.join(","),
        &p.signed_at_ms.to_string(),
        p.token.unwrap_or(""),
        p.nonce,
    ]
    .join("|")
}

/// `signPayload(privateKeyBase64Url, payload)`: Ed25519 signature, base64url.
pub fn sign_payload(private_key_b64url: &str, payload: &str) -> Result<String, String> {
    let key = base64_url_decode(private_key_b64url).ok_or("Invalid character")?;
    let secret: [u8; 32] = key
        .as_slice()
        .try_into()
        .map_err(|_| format!("expected 32 bytes, got {}", key.len()))?;
    let sig = SigningKey::from_bytes(&secret).sign(payload.as_bytes());
    Ok(base64_url_encode(&sig.to_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    fn a(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn generate_and_persist_identity() {
        let home = tempfile::tempdir().unwrap();
        let i1 = load_or_create_device_identity(home.path()).unwrap();
        assert_eq!(i1.device_id.len(), 64);
        assert!(!i1.public_key.is_empty() && !i1.private_key.is_empty());
        let i2 = load_or_create_device_identity(home.path()).unwrap();
        assert_eq!(i1, i2);
        let stored: Value = serde_json::from_str(
            &std::fs::read_to_string(home.path().join("openclaw/device-identity.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["version"], 1);
        assert_eq!(stored["deviceId"], i1.device_id.as_str());
    }

    #[test]
    fn rederives_device_id() {
        let home = tempfile::tempdir().unwrap();
        let id = identity_from_secret(&[7; 32]);
        let p = home.path().join("openclaw/device-identity.json");
        write_json_file(
            &p,
            &json!({"version": 1, "deviceId": "stale", "publicKey": id.public_key, "privateKey": id.private_key, "createdAtMs": 1, "extra": true}),
        )
        .unwrap();
        assert_eq!(load_or_create_device_identity(home.path()).unwrap(), id);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(v["deviceId"], id.device_id.as_str());
        assert_eq!(v["extra"], true);
    }

    #[test]
    fn v2_payload() {
        let scopes = a(&["operator.admin"]);
        let mut p = DeviceAuthPayload {
            device_id: "abc123",
            client_id: "node-host",
            client_mode: "backend",
            role: "operator",
            scopes: &scopes,
            signed_at_ms: 1700000000000,
            token: None,
            nonce: "testnonce",
        };
        assert_eq!(
            build_device_auth_payload(&p),
            "v2|abc123|node-host|backend|operator|operator.admin|1700000000000||testnonce"
        );
        let scopes2 = a(&["operator.admin", "operator.approvals"]);
        p.scopes = &scopes2;
        p.token = Some("mytoken");
        assert_eq!(
            build_device_auth_payload(&p),
            "v2|abc123|node-host|backend|operator|operator.admin,operator.approvals|1700000000000|mytoken|testnonce"
        );
    }

    #[test]
    fn signatures_verify() {
        let home = tempfile::tempdir().unwrap();
        let id = load_or_create_device_identity(home.path()).unwrap();
        let msg = "v2|test|node-host|backend|operator|operator.admin|1700000000000||nonce123";
        let sig = sign_payload(&id.private_key, msg).unwrap();
        let sig = Signature::from_slice(&base64_url_decode(&sig).unwrap()).unwrap();
        let pk: [u8; 32] = base64_url_decode(&id.public_key)
            .unwrap()
            .try_into()
            .unwrap();
        VerifyingKey::from_bytes(&pk)
            .unwrap()
            .verify(msg.as_bytes(), &sig)
            .unwrap();
    }

    #[test]
    fn b64url() {
        assert_eq!(base64_url_encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(base64_url_decode("-_8").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(base64_url_decode("-_8=").unwrap(), vec![0xfb, 0xff]);
        assert_eq!(base64_url_decode("+/8").unwrap(), vec![0xfb, 0xff]);
        assert!(base64_url_decode("*").is_none());
    }
}
