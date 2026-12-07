//! Offline start: server down at launch -> claude runs locally -> server comes back -> session
//! created and the offline transcript synced. Uses the fake terminal claude and the local server.
use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::Value;

#[tokio::test(flavor = "multi_thread")]
async fn offline_start_then_sync() {
    let real = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if reqwest::get(&real).await.is_err() {
        eprintln!("skipping: no server");
        return;
    }
    let real_port: u16 = real.rsplit(':').next().unwrap().parse().unwrap();
    // A port with nothing listening yet.
    let port = { std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port() };
    let url = format!("http://127.0.0.1:{port}");
    let (home, work, cfgdir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let cfg = Config::new(home.path(), &real, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    write_credentials(&cfg, &Credentials { token: token.clone(), keys: CredentialKeys::Legacy { secret } }).unwrap();
    happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
    let fake = concat!(env!("CARGO_MANIFEST_DIR"), "/../happy-claude/tests/fake_local_claude.sh");
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_happy-rs"))
        .args(["claude", "--happy-starting-mode", "local"])
        .current_dir(work.path())
        .env("HAPPY_HOME_DIR", home.path())
        .env("HAPPY_SERVER_URL", &url)
        .env("HAPPY_CLAUDE_PATH", fake)
        .env("CLAUDE_CONFIG_DIR", cfgdir.path())
        .env("FAKE_ARGV", work.path().join("argv"))
        .env("FAKE_WAIT", "1")
        .stderr(std::fs::File::create("/tmp/claude-1000/offline-stderr.log").unwrap())
        .spawn()
        .unwrap();
    // Always clean up the spawned processes, even if an assertion fails.
    struct Cleanup(u32);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new("pkill").args(["-TERM", "-P", &self.0.to_string()]).status();
            let _ = std::process::Command::new("kill").arg(self.0.to_string()).status();
        }
    }
    let _cleanup = Cleanup(child.id());
    // Server "comes back" after 6s: a TCP relay to the real local server.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    tokio::spawn(async move {
        while let Ok((mut a, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut b) = tokio::net::TcpStream::connect(("127.0.0.1", real_port)).await {
                    let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
                }
            });
        }
    });
    // The app sees the session and the transcript typed while offline.
    let key = EncryptionKey::new(secret, Variant::Legacy);
    let http = reqwest::Client::new();
    let end = Instant::now() + Duration::from_secs(90);
    let texts = loop {
        assert!(Instant::now() < end, "never synced; happy-rs stderr:\n{}", std::fs::read_to_string("/tmp/claude-1000/offline-stderr.log").unwrap_or_default());
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Ok(v) = http.get(format!("{real}/v1/sessions")).bearer_auth(&token).send().await else { continue };
        let v: Value = v.json().await.unwrap();
        let Some(s) = v["sessions"].as_array().and_then(|a| a.first().cloned()) else { continue };
        let m: Value = http.get(format!("{real}/v3/sessions/{}/messages?after_seq=0&limit=50", s["id"].as_str().unwrap())).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
        let t: Vec<String> = m["messages"].as_array().unwrap().iter().filter_map(|x| key.decrypt_b64::<Value>(x["content"]["c"].as_str()?)).filter_map(|b| b["content"]["ev"]["text"].as_str().map(str::to_owned)).collect();
        if t.len() >= 2 {
            break t;
        }
    };
    assert!(texts.contains(&"typed locally".to_string()) && texts.contains(&"local reply".to_string()), "{texts:?}");
    // End the local claude -> happy-rs exits cleanly.
    let _ = std::process::Command::new("pkill").args(["-TERM", "-P", &child.id().to_string()]).status();
    let st = tokio::task::spawn_blocking(move || child.wait().unwrap()).await.unwrap();
    assert!(st.success(), "{st:?}");
}
