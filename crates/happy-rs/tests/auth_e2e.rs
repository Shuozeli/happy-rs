//! `happy-rs auth login` (mobile QR flow) approved by a simulated app on the local happy-server.
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;

use happy_client::api::auth_get_token;
use happy_client::Config;
use happy_protocol::{b64, crypto};
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn login_via_mobile_qr_approval() {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if reqwest::get(&url).await.is_err() {
        eprintln!("skipping: no server");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_happy-rs"))
        .args(["auth", "login"])
        .env("HAPPY_HOME_DIR", home.path())
        .env("HAPPY_SERVER_URL", &url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(b"1\n").unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut qr_lines = 0;
    let terminal_url = loop {
        let mut line = String::new();
        assert!(out.read_line(&mut line).unwrap() > 0, "no url printed");
        if line.contains('▀') || line.contains('▄') || line.contains('█') {
            qr_lines += 1;
        }
        if let Some(u) = line.trim().strip_prefix("happy://terminal?") {
            break u.to_owned();
        }
    };
    assert!(qr_lines > 10, "QR code rendered ({qr_lines} lines)");
    let terminal_pub: [u8; 32] = b64::decode_url(&terminal_url).unwrap().try_into().unwrap();

    // The app approves with the account's content key (V2 / dataKey response).
    let cfg = Config::new(tempfile::tempdir().unwrap().path(), &url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let app_token = auth_get_token(&cfg, &secret).await.unwrap();
    let payload = [vec![0u8], crypto::content_public_key_from_seed(&secret).to_vec()].concat();
    let r = reqwest::Client::new()
        .post(format!("{url}/v1/auth/response"))
        .bearer_auth(&app_token)
        .json(&json!({"publicKey": b64::encode(&terminal_pub), "response": b64::encode(&crypto::seal_for_public_key(&payload, &terminal_pub))}))
        .send()
        .await
        .unwrap();
    assert!(r.status().is_success());
    let status = tokio::task::spawn_blocking(move || {
        let mut rest = String::new();
        let _ = std::io::Read::read_to_string(&mut out, &mut rest);
        (child.wait().unwrap(), rest)
    })
    .await
    .unwrap();
    assert!(status.0.success(), "{}", status.1);
    assert!(status.1.contains("Machine ID:"), "{}", status.1);
    let c = Config::new(home.path(), &url, "1.2.6");
    let creds = happy_client::persistence::read_credentials(&c).expect("access.key written");
    assert!(matches!(creds.keys, happy_client::CredentialKeys::DataKey { .. }));
    assert!(happy_client::persistence::read_settings(&c).machine_id.is_some());
    // status reflects it
    let st = std::process::Command::new(env!("CARGO_BIN_EXE_happy-rs")).args(["auth", "status"]).env("HAPPY_HOME_DIR", home.path()).env("HAPPY_SERVER_URL", &url).output().unwrap();
    let s = String::from_utf8_lossy(&st.stdout);
    assert!(s.contains("✓ Authenticated") && s.contains("✓ Machine registered"), "{s}");
}
