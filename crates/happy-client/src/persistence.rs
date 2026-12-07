//! `persistence.ts`: credentials (`access.key`), settings (`settings.json` with the lock-file
//! protocol), daemon state + lock, persisted sessions (`sessions.json`). File formats are
//! identical so the TS CLI and happy-rs can share one home directory.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use happy_protocol::b64;
use happy_protocol::state::Metadata;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Config;

pub const SUPPORTED_SCHEMA_VERSION: u64 = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialKeys {
    Legacy { secret: [u8; 32] },
    DataKey { public_key: [u8; 32], machine_key: [u8; 32] },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credentials {
    pub token: String,
    pub keys: CredentialKeys,
}

#[derive(Serialize, Deserialize)]
struct RawCredentials {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encryption: Option<RawEncryption>,
    token: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawEncryption {
    public_key: String,
    machine_key: String,
}

/// `readCredentials()`: `None` if missing or invalid.
pub fn read_credentials(cfg: &Config) -> Option<Credentials> {
    let raw: RawCredentials = serde_json::from_str(&std::fs::read_to_string(cfg.private_key_file()).ok()?).ok()?;
    if let Some(secret) = raw.secret.filter(|s| !s.is_empty()) {
        return Some(Credentials { token: raw.token, keys: CredentialKeys::Legacy { secret: b64::decode_array(&secret)? } });
    }
    let e = raw.encryption?;
    Some(Credentials {
        token: raw.token,
        keys: CredentialKeys::DataKey { public_key: b64::decode_array(&e.public_key)?, machine_key: b64::decode_array(&e.machine_key)? },
    })
}

/// `writeCredentialsLegacy` / `writeCredentialsDataKey` (pretty JSON, 2-space indent, TS key order).
pub fn write_credentials(cfg: &Config, creds: &Credentials) -> std::io::Result<()> {
    std::fs::create_dir_all(&cfg.home_dir)?;
    let raw = match &creds.keys {
        CredentialKeys::Legacy { secret } => RawCredentials { secret: Some(b64::encode(secret)), encryption: None, token: creds.token.clone() },
        CredentialKeys::DataKey { public_key, machine_key } => RawCredentials {
            secret: None,
            encryption: Some(RawEncryption { public_key: b64::encode(public_key), machine_key: b64::encode(machine_key) }),
            token: creds.token.clone(),
        },
    };
    std::fs::write(cfg.private_key_file(), serde_json::to_string_pretty(&raw).unwrap())
}

pub fn clear_credentials(cfg: &Config) -> std::io::Result<()> {
    match std::fs::remove_file(cfg.private_key_file()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// `settings.json`. Unknown keys are preserved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub schema_version: u64,
    pub onboarding_completed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id_confirmed_by_server: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_auto_start_when_running_happy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chrome_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webapp_url: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema_version: SUPPORTED_SCHEMA_VERSION,
            onboarding_completed: false,
            machine_id: None,
            machine_id_confirmed_by_server: None,
            daemon_auto_start_when_running_happy: None,
            chrome_mode: None,
            sandbox_config: None,
            server_url: None,
            webapp_url: None,
            extra: Map::new(),
        }
    }
}

/// `readSettings()`: defaults merged with the file; defaults on any error.
pub fn read_settings(cfg: &Config) -> Settings {
    let Ok(s) = std::fs::read_to_string(cfg.settings_file()) else { return Settings::default() };
    let Ok(Value::Object(mut raw)) = serde_json::from_str::<Value>(&s) else { return Settings::default() };
    raw.entry("schemaVersion").or_insert(Value::from(1));
    raw.entry("onboardingCompleted").or_insert(Value::Bool(false));
    serde_json::from_value(Value::Object(raw)).unwrap_or_default()
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("Failed to acquire settings lock after 5 seconds")]
    Lock,
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// `updateSettings(updater)`: O_EXCL lock file (`settings.json.lock`, 50 x 100ms, stale after 10s),
/// read, update, write tmp + rename.
pub async fn update_settings(cfg: &Config, updater: impl FnOnce(Settings) -> Settings) -> Result<Settings, SettingsError> {
    let lock = cfg.home_dir.join("settings.json.lock");
    let tmp = cfg.home_dir.join("settings.json.tmp");
    std::fs::create_dir_all(&cfg.home_dir)?;
    let mut acquired = None;
    for _ in 0..50 {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&lock) {
            Ok(f) => {
                acquired = Some(f);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Ok(m) = std::fs::metadata(&lock) {
                    if m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).is_some_and(|age| age > Duration::from_secs(10)) {
                        let _ = std::fs::remove_file(&lock);
                    }
                }
            }
            Err(e) => return Err(e.into()),
        }
    }
    let Some(_handle) = acquired else { return Err(SettingsError::Lock) };
    let result = (|| -> Result<Settings, SettingsError> {
        let updated = updater(read_settings(cfg));
        std::fs::write(&tmp, serde_json::to_string_pretty(&updated).unwrap())?;
        std::fs::rename(&tmp, cfg.settings_file())?;
        Ok(updated)
    })();
    let _ = std::fs::remove_file(&lock);
    result
}

/// `daemon.state.json`
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonLocalState {
    pub pid: u32,
    pub http_port: u16,
    pub start_time: String,
    pub started_with_cli_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_heartbeat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_log_path: Option<String>,
}

pub fn read_daemon_state(cfg: &Config) -> Option<DaemonLocalState> {
    serde_json::from_str(&std::fs::read_to_string(cfg.daemon_state_file()).ok()?).ok()
}

pub fn write_daemon_state(cfg: &Config, s: &DaemonLocalState) -> std::io::Result<()> {
    std::fs::write(cfg.daemon_state_file(), serde_json::to_string_pretty(s).unwrap())
}

pub fn clear_daemon_state(cfg: &Config) {
    let _ = std::fs::remove_file(cfg.daemon_state_file());
    let _ = std::fs::remove_file(cfg.daemon_lock_file());
}

/// Held daemon lock; released (file removed) on drop.
#[derive(Debug)]
pub struct DaemonLock {
    path: std::path::PathBuf,
}

impl Drop for DaemonLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `acquireDaemonLock`: atomic hard-link of a pid temp file; stale locks (dead/invalid pid) are
/// removed. `None` after `max_attempts`.
pub async fn acquire_daemon_lock(cfg: &Config, max_attempts: u32, delay_increment: Duration) -> Option<DaemonLock> {
    let lock = cfg.daemon_lock_file();
    let tmp = cfg.home_dir.join(format!("daemon.state.json.lock.{}.tmp", std::process::id()));
    let mut attempt = 1;
    while attempt <= max_attempts {
        let res = (|| -> std::io::Result<()> {
            std::fs::File::create(&tmp)?.write_all(std::process::id().to_string().as_bytes())?;
            std::fs::hard_link(&tmp, &lock)?;
            Ok(())
        })();
        let _ = std::fs::remove_file(&tmp);
        match res {
            Ok(()) => return Some(DaemonLock { path: lock }),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = match std::fs::read_to_string(&lock).ok().and_then(|s| s.trim().parse::<i32>().ok()) {
                    Some(pid) if pid > 0 => !pid_alive(pid as u32),
                    _ => true,
                };
                if stale && std::fs::remove_file(&lock).is_ok() {
                    continue; // retry without counting
                }
            }
            Err(_) => {}
        }
        if attempt == max_attempts {
            return None;
        }
        tokio::time::sleep(delay_increment * attempt).await;
        attempt += 1;
    }
    None
}

/// `process.kill(pid, 0)`.
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        std::process::Command::new("kill").arg("-0").arg(pid.to_string()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// One `sessions.json` record (daemon-side resume data).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedSession {
    pub encryption_key: String,
    pub encryption_variant: String,
    pub seq: u64,
    pub metadata_version: u64,
    pub agent_state_version: u64,
    pub metadata: Metadata,
    pub saved_at: i64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

const SESSION_MAX_AGE_MS: i64 = 14 * 24 * 60 * 60 * 1000;

/// `readPersistedSessions()`: entries younger than 14 days.
pub fn read_persisted_sessions(cfg: &Config) -> BTreeMap<String, PersistedSession> {
    #[derive(Deserialize)]
    struct File {
        sessions: BTreeMap<String, Value>,
    }
    let Some(f) = std::fs::read_to_string(cfg.sessions_file()).ok().and_then(|s| serde_json::from_str::<File>(&s).ok()) else { return BTreeMap::new() };
    let now = happy_protocol::session::now_ms();
    f.sessions
        .into_iter()
        .filter_map(|(k, v)| serde_json::from_value::<PersistedSession>(v).ok().map(|s| (k, s)))
        .filter(|(_, s)| now - s.saved_at < SESSION_MAX_AGE_MS)
        .collect()
}

/// `persistSession(id, session)`: tmp + rename.
pub fn persist_session(cfg: &Config, id: &str, session: PersistedSession) -> std::io::Result<()> {
    let mut all = read_persisted_sessions(cfg);
    all.insert(id.to_owned(), session);
    write_atomic(&cfg.sessions_file(), &serde_json::to_string_pretty(&serde_json::json!({ "sessions": all })).unwrap())
}

pub fn write_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, content).and_then(|_| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}
