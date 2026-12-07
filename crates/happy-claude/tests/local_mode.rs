//! Local (terminal) mode against the local happy-server with a fake interactive claude.
//! Needs the server at HAPPY_TEST_SERVER (default http://127.0.0.1:3917); skipped otherwise.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use agent_runtime::queue::MessageQueue;
use happy_claude::local_launcher::{claude_local_launcher, LocalResult};
use happy_claude::mode::EnhancedMode;
use happy_claude::sender::ClaudeSender;
use happy_claude::session::{ClaudeSession, ClaudeSessionOptions, RunMode};
use happy_client::api::auth_get_token;
use happy_client::*;
use happy_protocol::crypto;
use happy_protocol::state::{Metadata, PermissionMode};
use serde_json::Value;

#[tokio::test(flavor = "multi_thread")]
async fn local_mode_forwards_transcript_and_switches_on_app_message() {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if reqwest::get(&url).await.is_err() {
        eprintln!("skipping: no server");
        return;
    }
    let cfg_dir = tempfile::tempdir().unwrap();
    unsafe { std::env::set_var("CLAUDE_CONFIG_DIR", cfg_dir.path()) };
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let argv = work.path().join("argv.txt");
    unsafe { std::env::set_var("FAKE_ARGV", &argv) };
    let cfg = Config::new(home.path(), &url, "1.2.6");
    let secret: [u8; 32] = crypto::random_array();
    let token = auth_get_token(&cfg, &secret).await.unwrap();
    let api = ApiClient::new(cfg, Credentials { token: token.clone(), keys: CredentialKeys::Legacy { secret } });
    let md = Metadata { path: work.path().display().to_string(), host: "h".into(), home_dir: "/h".into(), happy_home_dir: "/h".into(), happy_lib_dir: "/l".into(), happy_tools_dir: "/t".into(), ..Default::default() };
    let s = api.get_or_create_session(&uuid_like(), &md, None).await.unwrap().unwrap();
    let key = s.key.clone();
    let (client, _ev) = SessionClient::connect(api.clone(), s);
    let queue: MessageQueue<EnhancedMode> = MessageQueue::new(|m: &EnhancedMode| m.hash());
    let session = ClaudeSession::new(ClaudeSessionOptions {
        path: work.path().to_path_buf(),
        api: api.clone(),
        client: client.clone(),
        queue: queue.clone(),
        session_id: None,
        claude_env_vars: BTreeMap::new(),
        claude_args: vec![],
        mcp_servers: BTreeMap::new(),
        allowed_tools: vec!["mcp__happy__change_title".into()],
        hook_settings_path: None,
        claude_path: Some(std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_local_claude.sh"))),
        mode: RunMode::Local,
        sandbox: None,
    });
    let sender = Arc::new(ClaudeSender::new(client.clone()));

    // 1) Claude exits on its own: transcript lines reach the app, result = Exit(0).
    let r = claude_local_launcher(session.clone(), sender.clone(), None).await;
    assert_eq!(r, LocalResult::Exit(0));
    let args = std::fs::read_to_string(&argv).unwrap();
    assert!(args.contains("--session-id") && args.contains("--append-system-prompt") && args.contains("--allowedTools"), "{args}");
    let sid = session.session_id().expect("session id from --session-id");
    client.flush().await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let msgs: Value = api.http.get(format!("{url}/v3/sessions/{}/messages?after_seq=0&limit=100", client.id())).bearer_auth(&token).send().await.unwrap().json().await.unwrap();
    let texts: Vec<String> = msgs["messages"].as_array().unwrap().iter().filter_map(|m| key.decrypt_b64::<Value>(m["content"]["c"].as_str()?)).filter(|b| b["content"]["ev"]["t"] == "text").map(|b| b["content"]["ev"]["text"].as_str().unwrap().to_owned()).collect();
    assert!(texts.contains(&"typed locally".to_string()) && texts.contains(&"local reply".to_string()), "{texts:?}");

    // 2) A remote message while claude runs -> claude is stopped and the launcher switches.
    unsafe { std::env::set_var("FAKE_WAIT", "1") };
    let (s2, q2) = (session.clone(), queue.clone());
    let pusher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        q2.push("from the app", EnhancedMode { permission_mode: PermissionMode::Default, model: None, fallback_model: None, custom_system_prompt: None, append_system_prompt: None, allowed_tools: None, disallowed_tools: None, effort: None }).unwrap();
        drop(s2);
    });
    let r = tokio::time::timeout(Duration::from_secs(10), claude_local_launcher(session.clone(), sender.clone(), None)).await.unwrap();
    pusher.await.unwrap();
    assert_eq!(r, LocalResult::Switch);
    let args = std::fs::read_to_string(&argv).unwrap();
    assert!(args.contains(&format!("--resume\n{sid}")), "second run resumes the same claude session: {args}");
    unsafe { std::env::remove_var("FAKE_WAIT") };
    client.close().await;
}

fn uuid_like() -> String {
    format!("t-{}", happy_protocol::cuid2::create_id())
}
