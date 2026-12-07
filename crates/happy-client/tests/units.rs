use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use happy_client::persistence::*;
use happy_client::*;
use serde_json::{json, Value};

fn cfg() -> (tempfile::TempDir, Config) {
    let d = tempfile::tempdir().unwrap();
    let c = Config::new(d.path(), "http://x", "1.0.0");
    (d, c)
}

#[test]
fn credentials_files_match_ts_format() {
    let (_d, c) = cfg();
    // Exactly what TS writeCredentialsDataKey writes.
    let ts = "{\n  \"encryption\": {\n    \"publicKey\": \"AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=\",\n    \"machineKey\": \"AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI=\"\n  },\n  \"token\": \"tok\"\n}";
    std::fs::write(c.private_key_file(), ts).unwrap();
    let creds = read_credentials(&c).unwrap();
    assert_eq!(creds.keys, CredentialKeys::DataKey { public_key: [1; 32], machine_key: [2; 32] });
    write_credentials(&c, &creds).unwrap();
    assert_eq!(std::fs::read_to_string(c.private_key_file()).unwrap(), ts, "byte-identical rewrite");
    let legacy = Credentials { token: "t".into(), keys: CredentialKeys::Legacy { secret: [3; 32] } };
    write_credentials(&c, &legacy).unwrap();
    assert_eq!(std::fs::read_to_string(c.private_key_file()).unwrap(), "{\n  \"secret\": \"AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM=\",\n  \"token\": \"t\"\n}");
    assert_eq!(read_credentials(&c).unwrap(), legacy);
    std::fs::write(c.private_key_file(), "{\"token\":\"t\"}").unwrap();
    assert!(read_credentials(&c).is_none(), "neither secret nor encryption");
}

#[tokio::test]
async fn settings_update_preserves_unknown_and_locks() {
    let (_d, c) = cfg();
    assert_eq!(read_settings(&c), Settings::default());
    std::fs::write(c.settings_file(), r#"{"onboardingCompleted":true,"machineId":"m1","futureKey":{"a":1}}"#).unwrap();
    let s = read_settings(&c);
    assert_eq!((s.schema_version, s.onboarding_completed, s.machine_id.as_deref()), (1, true, Some("m1")));
    // Concurrent updaters serialize through the lock file.
    let n = Arc::new(AtomicU32::new(0));
    let futs: Vec<_> = (0..10)
        .map(|_| {
            let (c, n) = (c.clone(), n.clone());
            tokio::spawn(async move {
                update_settings(&c, |mut s| {
                    let k = s.extra.get("counter").and_then(Value::as_u64).unwrap_or(0);
                    s.extra.insert("counter".into(), json!(k + 1));
                    n.fetch_add(1, Ordering::SeqCst);
                    s
                })
                .await
                .unwrap()
            })
        })
        .collect();
    for f in futs {
        f.await.unwrap();
    }
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(c.settings_file()).unwrap()).unwrap();
    assert_eq!(raw["counter"], 10);
    assert_eq!(raw["futureKey"], json!({"a": 1}));
    assert!(!c.home_dir.join("settings.json.lock").exists());
    // Stale lock (>10s) is broken.
    std::fs::write(c.home_dir.join("settings.json.lock"), "").unwrap();
    let old = std::time::SystemTime::now() - Duration::from_secs(30);
    std::fs::File::options().write(true).open(c.home_dir.join("settings.json.lock")).unwrap().set_modified(old).unwrap();
    update_settings(&c, |s| s).await.unwrap();
}

#[tokio::test]
async fn daemon_lock_and_state() {
    let (_d, c) = cfg();
    let lock = acquire_daemon_lock(&c, 2, Duration::from_millis(10)).await.unwrap();
    assert_eq!(std::fs::read_to_string(c.daemon_lock_file()).unwrap(), std::process::id().to_string());
    assert!(acquire_daemon_lock(&c, 2, Duration::from_millis(10)).await.is_none(), "held by a live pid");
    drop(lock);
    std::fs::write(c.daemon_lock_file(), "999999999").unwrap();
    assert!(acquire_daemon_lock(&c, 2, Duration::from_millis(10)).await.is_some(), "stale pid lock broken");
    let st = DaemonLocalState { pid: 1, http_port: 2, start_time: "s".into(), started_with_cli_version: "v".into(), last_heartbeat: None, daemon_log_path: None };
    write_daemon_state(&c, &st).unwrap();
    assert_eq!(read_daemon_state(&c).unwrap(), st);
    clear_daemon_state(&c);
    assert!(read_daemon_state(&c).is_none());
}

#[test]
fn persisted_sessions_prune_after_14_days() {
    let (_d, c) = cfg();
    let md: happy_protocol::state::Metadata = serde_json::from_value(json!({"path": "/p", "host": "h", "homeDir": "/h", "happyHomeDir": "/h/.happy", "happyLibDir": "/l", "happyToolsDir": "/t"})).unwrap();
    let mk = |saved_at| PersistedSession { encryption_key: "k".into(), encryption_variant: "dataKey".into(), seq: 1, metadata_version: 2, agent_state_version: 3, metadata: md.clone(), saved_at, extra: Default::default() };
    let now = happy_protocol::session::now_ms();
    persist_session(&c, "new", mk(now)).unwrap();
    persist_session(&c, "old", mk(now - 15 * 24 * 3600 * 1000)).unwrap();
    let all = read_persisted_sessions(&c);
    assert_eq!(all.keys().collect::<Vec<_>>(), vec!["new"]);
}

#[test]
fn pricing_matches_ts() {
    use happy_client::pricing::*;
    // TS: calculateCost({input_tokens:1e6, output_tokens:1e6, cache_creation:1e6, cache_read:1e6}, model)
    // TS matches the literal "4.5", so dashed ids like claude-opus-4-5-* resolve to 4-opus pricing.
    let c = calculate_cost(1_000_000, 1_000_000, 1_000_000, 1_000_000, Some("claude-opus-4-5-20251101"));
    assert_eq!((c.input, c.output), (15.0 + 18.75 + 1.5, 75.0));
    let c = calculate_cost(1_000_000, 1_000_000, 1_000_000, 1_000_000, Some("claude-4.5-opus"));
    assert_eq!((c.input, c.output, c.total), (5.0 + 6.25 + 0.5, 25.0, 36.75));
    assert_eq!(price_for(Some("claude-sonnet-4-20250514")), price_for(Some("claude-4-sonnet")));
    assert_eq!(price_for(Some("claude-3-5-haiku-20241022")).input, 0.8);
    assert_eq!(price_for(Some("unknown")), price_for(Some("claude-3-5-sonnet-20241022")));
    assert_eq!(price_for(None).input, 3.0);
}

#[tokio::test]
async fn invalidate_sync_coalesces_and_retries() {
    let runs = Arc::new(AtomicU32::new(0));
    let fails = Arc::new(AtomicU32::new(2));
    let (r, f) = (runs.clone(), fails.clone());
    let sync = happy_client::sync::InvalidateSync::new(move || {
        let (r, f) = (r.clone(), f.clone());
        async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            r.fetch_add(1, Ordering::SeqCst);
            if f.load(Ordering::SeqCst) > 0 {
                f.fetch_sub(1, Ordering::SeqCst);
                return Err("transient".into());
            }
            Ok(())
        }
    });
    for _ in 0..10 {
        sync.invalidate();
    }
    sync.invalidate_and_await().await;
    // 2 failures retried by backoff + 1 success + exactly one coalesced re-run.
    assert_eq!(runs.load(Ordering::SeqCst), 4);
    sync.stop();
    sync.invalidate_and_await().await; // returns immediately once stopped
}

#[test]
fn push_helpers() {
    use happy_client::push::*;
    assert!(is_expo_push_token("ExponentPushToken[abc]") && is_expo_push_token("ExpoPushToken[x]"));
    assert!(is_expo_push_token("12345678-abcd-abcd-abcd-123456789012"));
    assert!(!is_expo_push_token("nope"));
    let md: happy_protocol::state::Metadata = serde_json::from_value(json!({"path": "/a/b/proj/", "host": "h", "homeDir": "", "happyHomeDir": "", "happyLibDir": "", "happyToolsDir": ""})).unwrap();
    assert_eq!(session_title(Some(&md)), "proj");
    assert_eq!(session_title(None), "Session");
}

/// Read-only: the real ~/.happy written by the TS CLI parses.
#[test]
fn reads_real_happy_home_if_present() {
    let c = Config::new(happy_client::config::home_dir().join(".happy"), "http://x", "1");
    if !c.private_key_file().exists() {
        return;
    }
    assert!(read_credentials(&c).is_some(), "access.key parses");
    let s = read_settings(&c);
    assert!(s.machine_id.is_some());
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(c.sessions_file()).unwrap_or("{\"sessions\":{}}".into())).unwrap();
    let total = raw["sessions"].as_object().map(|o| o.len()).unwrap_or(0);
    let parsed = read_persisted_sessions(&c).len();
    eprintln!("sessions.json: {parsed}/{total} parsed (14-day window)");
}
