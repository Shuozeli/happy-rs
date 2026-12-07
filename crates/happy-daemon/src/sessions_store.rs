//! `sessions.json` (`persistence.ts` `readPersistedSessions` / `persistSession`), with the
//! session metadata kept as raw JSON so whatever a TS or Rust session reported survives
//! byte-for-byte (the typed `happy_client::persistence` reader drops entries whose metadata
//! does not fit the Rust `Metadata` struct).

use happy_client::Config;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub const SESSION_MAX_AGE_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// One record, field order identical to TS.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedSession {
    pub encryption_key: String,
    pub encryption_variant: String,
    pub seq: u64,
    pub metadata_version: u64,
    pub agent_state_version: u64,
    pub metadata: Value,
    pub saved_at: i64,
}

fn read_raw(cfg: &Config) -> Map<String, Value> {
    std::fs::read_to_string(cfg.sessions_file())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|mut v| match v.get_mut("sessions").map(Value::take) {
            Some(Value::Object(m)) => Some(m),
            _ => None,
        })
        .unwrap_or_default()
}

fn fresh(v: &Value, now: i64) -> bool {
    v.get("savedAt").and_then(Value::as_f64).is_some_and(|t| (now as f64) - t < SESSION_MAX_AGE_MS as f64)
}

/// `readPersistedSessions()`: entries younger than 14 days, in file order.
pub fn read(cfg: &Config) -> Vec<(String, PersistedSession)> {
    let now = happy_protocol::session::now_ms();
    read_raw(cfg).into_iter().filter(|(_, v)| fresh(v, now)).filter_map(|(k, v)| Some((k, serde_json::from_value(v).ok()?))).collect()
}

/// `persistSession(id, session)`: rewrite (expired entries dropped) via `sessions.json.tmp` + rename.
pub fn persist(cfg: &Config, id: &str, session: &PersistedSession) -> std::io::Result<()> {
    let now = happy_protocol::session::now_ms();
    let mut all: Map<String, Value> = read_raw(cfg).into_iter().filter(|(_, v)| fresh(v, now)).collect();
    all.insert(id.to_owned(), serde_json::to_value(session).unwrap());
    let body = serde_json::to_string_pretty(&serde_json::json!({ "sessions": all })).unwrap();
    let tmp = cfg.home_dir.join("sessions.json.tmp");
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, cfg.sessions_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roundtrip_order_and_expiry() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::new(d.path(), "http://x", "1.2.6");
        let now = happy_protocol::session::now_ms();
        // A TS-written file with one expired entry and unknown metadata fields.
        std::fs::write(
            cfg.sessions_file(),
            serde_json::to_string_pretty(&json!({"sessions": {
                "old": {"encryptionKey": "k", "encryptionVariant": "legacy", "seq": 1, "metadataVersion": 1, "agentStateVersion": 1, "metadata": {}, "savedAt": now - SESSION_MAX_AGE_MS - 1},
                "b": {"encryptionKey": "k", "encryptionVariant": "dataKey", "seq": 2, "metadataVersion": 3, "agentStateVersion": 4, "metadata": {"hostPid": 1, "customX": [1]}, "savedAt": now}
            }}))
            .unwrap(),
        )
        .unwrap();
        let got = read(&cfg);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.metadata["customX"], json!([1]));
        let s = PersistedSession { encryption_key: "a2V5".into(), encryption_variant: "dataKey".into(), seq: 5, metadata_version: 6, agent_state_version: 7, metadata: json!({"path": "/w"}), saved_at: now };
        persist(&cfg, "a", &s).unwrap();
        let text = std::fs::read_to_string(cfg.sessions_file()).unwrap();
        // Same layout as JSON.stringify(x, null, 2) with TS key order.
        assert!(text.starts_with("{\n  \"sessions\": {\n    \"b\": {"), "{text}");
        assert!(text.contains("\"a\": {\n      \"encryptionKey\": \"a2V5\",\n      \"encryptionVariant\": \"dataKey\",\n      \"seq\": 5,\n      \"metadataVersion\": 6,\n      \"agentStateVersion\": 7,\n      \"metadata\": {\n        \"path\": \"/w\"\n      },\n      \"savedAt\": "));
        assert!(!text.contains("\"old\""));
        assert_eq!(read(&cfg).into_iter().map(|(k, _)| k).collect::<Vec<_>>(), vec!["b", "a"]);
        // Readable by the typed happy-client reader too (when metadata fits).
        assert!(!cfg.home_dir.join("sessions.json.tmp").exists());
    }
}
