//! Runner tests: `run_acp` / `run_gemini` in-process against the local happy-server
//! (`HAPPY_TEST_SERVER`, default http://127.0.0.1:3917) with the scriptable fake ACP agent,
//! driven by a simulated app (REST + user-scoped socket for RPC). Skipped when the server is not
//! reachable. Uses temp HAPPY home / `.gemini` dirs only.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use happy_acp::gemini::run::{run_gemini, GeminiRunOptions};
use happy_acp::run_acp::{run_acp, AcpRunOptions};
use happy_acp::runtime::CommonOptions;
use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::b64;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use serde_json::{json, Value};

fn server() -> String {
    std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into())
}

async fn server_up() -> bool {
    reqwest::Client::new()
        .get(server())
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status().is_success())
}

async fn wait<T>(what: &str, secs: u64, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn fake_agent() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_acp_agent.py")
}

/// A fresh account + credentials in a temp HAPPY home, and the app's view of it.
struct App {
    url: String,
    token: String,
    secret: [u8; 32],
    http: reqwest::Client,
    cfg: Config,
    _home: tempfile::TempDir,
}

struct AppSession {
    id: String,
    key: EncryptionKey,
    socket: socketio::Socket,
}

impl App {
    async fn new() -> Self {
        let url = server();
        let home = tempfile::tempdir().unwrap();
        let cfg = Config::new(home.path(), &url, "1.2.6");
        let secret: [u8; 32] = crypto::random_array();
        let token = auth_get_token(&cfg, &secret).await.unwrap();
        write_credentials(
            &cfg,
            &Credentials {
                token: token.clone(),
                keys: CredentialKeys::DataKey {
                    public_key: crypto::content_public_key_from_seed(&secret),
                    machine_key: crypto::random_array(),
                },
            },
        )
        .unwrap();
        happy_client::api::ensure_machine_id(&cfg, true)
            .await
            .unwrap();
        Self {
            url,
            token,
            secret,
            http: reqwest::Client::new(),
            cfg,
            _home: home,
        }
    }

    async fn get(&self, path: &str) -> Option<Value> {
        self.http
            .get(format!("{}{path}", self.url))
            .bearer_auth(&self.token)
            .send()
            .await
            .ok()?
            .json()
            .await
            .ok()
    }

    /// The session whose metadata path is `cwd`.
    async fn find_session(&self, cwd: &Path) -> AppSession {
        let content_secret = crypto::content_secret_key_from_seed(&self.secret);
        let (id, key) = wait("session", 30, async || {
            let v = self.get("/v1/sessions").await?;
            for s in v["sessions"].as_array()? {
                let k = crypto::unwrap_data_key(
                    &b64::decode(s["dataEncryptionKey"].as_str()?).ok()?,
                    &content_secret,
                )?;
                let key = EncryptionKey::new(k, Variant::DataKey);
                let md: Value = key.decrypt_b64(s["metadata"].as_str()?)?;
                if md["path"] == cwd.display().to_string() {
                    return Some((s["id"].as_str()?.to_owned(), key));
                }
            }
            None
        })
        .await;
        let mut o = socketio::ManagerOptions::default();
        o.engine.path = "/v1/updates".into();
        o.engine.transports = vec![socketio::TransportKind::Websocket];
        let m = socketio::Manager::new(&self.url, o);
        let socket = m.socket(
            "/",
            socketio::SocketOptions {
                auth: socketio::Auth::Static(
                    json!({"token": self.token, "clientType": "user-scoped"}),
                ),
                ..Default::default()
            },
        );
        let mut ev = socket.take_events().unwrap();
        while !matches!(
            ev.recv().await.unwrap(),
            socketio::SocketEvent::Connect { .. }
        ) {}
        tokio::spawn(async move { while ev.recv().await.is_some() {} });
        AppSession { id, key, socket }
    }

    async fn state(&self, s: &AppSession, field: &str) -> Option<Value> {
        let v = self.get("/v1/sessions").await?;
        let x = v["sessions"]
            .as_array()?
            .iter()
            .find(|x| x["id"] == s.id.as_str())?
            .clone();
        s.key.decrypt_b64::<Value>(x[field].as_str()?)
    }

    async fn send_user(&self, s: &AppSession, text: &str, meta: Value, local_id: &str) {
        let mut m = json!({"sentFrom": "e2e"});
        m.as_object_mut()
            .unwrap()
            .extend(meta.as_object().unwrap().clone());
        let user = json!({"role": "user", "content": {"type": "text", "text": text}, "meta": m});
        let r = self
            .http
            .post(format!("{}/v3/sessions/{}/messages", self.url, s.id))
            .bearer_auth(&self.token)
            .json(
                &json!({"messages": [{"content": s.key.encrypt_b64(&user), "localId": local_id}]}),
            )
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
    }

    async fn messages(&self, s: &AppSession) -> Vec<Value> {
        let Some(v) = self
            .get(&format!(
                "/v3/sessions/{}/messages?after_seq=0&limit=500",
                s.id
            ))
            .await
        else {
            return vec![];
        };
        v["messages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| s.key.decrypt_b64(m["content"]["c"].as_str()?))
                    .collect()
            })
            .unwrap_or_default()
    }

    async fn rpc(&self, s: &AppSession, method: &str, params: Value) -> Value {
        let r = s.socket.timeout(Duration::from_secs(10)).emit_with_ack("rpc-call", vec![json!({"method": format!("{}:{method}", s.id), "params": s.key.encrypt_b64(&params)}).into()]).await.unwrap();
        let v = r[0].to_json().unwrap();
        assert_eq!(v["ok"], true, "{v}");
        v["result"]
            .as_str()
            .and_then(|x| s.key.decrypt_b64::<Value>(x))
            .unwrap_or(Value::Null)
    }

    /// Approve the first pending permission request (`agentState.requests`).
    async fn approve_pending(&self, s: &AppSession, tool: &str) -> String {
        let id = wait("permission request", 30, async || {
            let st = self.state(s, "agentState").await?;
            st["requests"]
                .as_object()?
                .iter()
                .find(|(_, r)| r["tool"] == tool)
                .map(|(k, _)| k.clone())
        })
        .await;
        self.rpc(s, "permission", json!({"id": id, "approved": true}))
            .await;
        id
    }
}

fn read_log(p: &Path) -> Vec<Value> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn received_methods(log: &[Value]) -> Vec<String> {
    log.iter()
        .filter_map(|l| l["recv"]["method"].as_str().map(str::to_owned))
        .collect()
}

const PERM_OPTIONS: &str = r#"[{"optionId":"proceed_once","name":"Allow once","kind":"allow_once"},{"optionId":"proceed_always","name":"Allow always","kind":"allow_always"},{"optionId":"cancel","name":"Cancel","kind":"reject_once"}]"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_acp_session_protocol_turn() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let work = tempfile::tempdir().unwrap();
    let scenario = work.path().join("scenario.json");
    let log = work.path().join("agent.log");
    let opts: Value = serde_json::from_str(PERM_OPTIONS).unwrap();
    std::fs::write(
        &scenario,
        json!({
            "initialize": [{"result": {"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": true}}}}],
            "session_new": [{
                "steps": [{"notify": {"sessionUpdate": "available_commands_update", "availableCommands": [{"name": "init", "description": "Init"}, {"name": "review", "description": "Review"}]}}],
                "result": {"sessionId": "sess-acp", "configOptions": [
                    {"id": "mode", "name": "Mode", "type": "select", "category": "mode", "currentValue": "default", "options": [{"value": "default", "name": "Default"}, {"value": "yolo", "name": "YOLO", "description": "no prompts"}]},
                    {"id": "model", "name": "Model", "type": "select", "category": "model", "currentValue": "pro", "options": [{"value": "pro", "name": "Pro"}, {"value": "flash", "name": "Flash"}]}
                ]}
            }],
            "set_config_option": {"result": {"configOptions": [
                {"id": "mode", "name": "Mode", "type": "select", "category": "mode", "currentValue": "yolo", "options": [{"value": "default", "name": "Default"}, {"value": "yolo", "name": "YOLO", "description": "no prompts"}]},
                {"id": "model", "name": "Model", "type": "select", "category": "model", "currentValue": "pro", "options": [{"value": "pro", "name": "Pro"}, {"value": "flash", "name": "Flash"}]}
            ]}},
            "prompts": [[
                {"notify": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Thinking about it"}}},
                {"notify": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello from the fake agent"}}},
                {"notify": {"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Run ls", "kind": "execute", "status": "pending", "content": [], "locations": []}},
                {"request_permission": {"options": opts, "toolCall": {"toolCallId": "t1", "kind": "execute", "content": [{"type": "content", "content": {"type": "text", "text": "ls"}}]}}},
                {"notify": {"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "a.txt"}}]}},
                {"respond": {"stopReason": "end_turn"}}
            ]]
        })
        .to_string(),
    )
    .unwrap();
    let cfg = app.cfg.clone();
    let common = CommonOptions {
        started_by: Some("terminal".into()),
        working_directory: Some(work.path().to_path_buf()),
        lib_dir: None,
        mcp_bridge: None,
    };
    let opts = AcpRunOptions {
        agent_name: "fake".into(),
        command: "python3".into(),
        args: vec![
            fake_agent().display().to_string(),
            scenario.display().to_string(),
            log.display().to_string(),
        ],
        verbose: false,
        common,
    };
    let runner = tokio::spawn(run_acp(cfg, opts));

    let s = app.find_session(work.path()).await;
    let md = wait("session metadata", 30, async || {
        app.state(&s, "metadata")
            .await
            .filter(|m| m["slashCommands"].is_array() && m["models"].is_array())
    })
    .await;
    assert_eq!(md["flavor"], "acp");
    assert_eq!(md["slashCommands"], json!(["init", "review"]));
    assert_eq!(md["currentModelCode"], "pro");
    assert_eq!(
        md["operatingModes"],
        json!([{"code": "default", "value": "Default"}, {"code": "yolo", "value": "YOLO", "description": "no prompts"}])
    );

    app.send_user(
        &s,
        "please list files",
        json!({"permissionMode": "yolo", "model": "flash"}),
        "m1",
    )
    .await;
    let perm = app.approve_pending(&s, "execute").await;
    let bodies = wait("turn-end", 30, async || {
        let b = app.messages(&s).await;
        b.iter()
            .any(|m| m["role"] == "session" && m["content"]["ev"]["t"] == "turn-end")
            .then_some(b)
    })
    .await;
    let evs: Vec<Value> = bodies
        .iter()
        .filter(|b| b["role"] == "session")
        .map(|b| b["content"]["ev"].clone())
        .collect();
    let kinds: Vec<&str> = evs.iter().map(|e| e["t"].as_str().unwrap()).collect();
    eprintln!("envelopes: {kinds:?}");
    assert_eq!(kinds.first(), Some(&"turn-start"));
    assert!(evs
        .iter()
        .any(|e| e["t"] == "text" && e["thinking"] == true && e["text"] == "Thinking about it"));
    assert!(evs.iter().any(|e| e["t"] == "text"
        && e["thinking"].is_null()
        && e["text"] == "Hello from the fake agent"));
    let start = evs
        .iter()
        .find(|e| e["t"] == "tool-call-start" && e["name"] == "execute")
        .expect("tool-call-start");
    assert_eq!(start["description"], "Running execute");
    assert!(evs
        .iter()
        .any(|e| e["t"] == "tool-call-end" && e["call"] == start["call"]));
    assert_eq!(evs.last().unwrap()["status"], "completed");
    // The permission produces its own tool-result (callId = permission id) -> another tool-call-end.
    assert!(kinds.iter().filter(|k| **k == "tool-call-end").count() >= 2);
    assert!(bodies.iter().any(|b| b["role"] == "agent"
        && b["content"]["type"] == "event"
        && b["content"]["data"]["type"] == "ready"));
    let st = app.state(&s, "agentState").await.unwrap();
    assert_eq!(st["completedRequests"][&perm]["status"], "approved");
    assert_eq!(st["completedRequests"][&perm]["decision"], "approved");

    let agent_log = read_log(&log);
    let methods = received_methods(&agent_log);
    assert_eq!(&methods[..2], &["initialize", "session/new"]);
    let new = agent_log
        .iter()
        .find(|l| l["recv"]["method"] == "session/new")
        .unwrap();
    assert_eq!(new["recv"]["params"]["mcpServers"][0]["type"], "http");
    let sets: Vec<Value> = agent_log
        .iter()
        .filter(|l| l["recv"]["method"] == "session/set_config_option")
        .map(|l| l["recv"]["params"].clone())
        .collect();
    assert_eq!(
        sets,
        vec![
            json!({"sessionId": "sess-acp", "configId": "mode", "value": "yolo"}),
            json!({"sessionId": "sess-acp", "configId": "model", "value": "flash"})
        ]
    );
    let prompt = agent_log
        .iter()
        .find(|l| l["recv"]["method"] == "session/prompt")
        .unwrap();
    assert_eq!(
        prompt["recv"]["params"]["prompt"],
        json!([{"type": "text", "text": "please list files"}])
    );

    // change_title through the Happy MCP server -> summary metadata.
    let mcp_url = new["recv"]["params"]["mcpServers"][0]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let r: Value = reqwest::Client::new().post(&mcp_url).header("Accept", "application/json, text/event-stream").json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "change_title", "arguments": {"title": "Listing files"}}})).send().await.unwrap().json().await.unwrap();
    assert_eq!(
        r["result"]["content"][0]["text"], "Successfully changed chat title to: \"Listing files\"",
        "{r}"
    );
    wait("summary", 15, async || {
        app.state(&s, "metadata")
            .await
            .filter(|m| m["summary"]["text"] == "Listing files")
    })
    .await;

    let k = app.rpc(&s, "killSession", json!({})).await;
    assert_eq!(k["success"], true);
    let code = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("runner exits")
        .unwrap();
    // Killed while idle: the loop ends normally.
    assert_eq!(code.unwrap(), 0);
    let md = app.state(&s, "metadata").await.unwrap();
    assert_eq!(
        (
            md["lifecycleState"].clone(),
            md["archivedBy"].clone(),
            md["archiveReason"].clone()
        ),
        (json!("archived"), json!("cli"), json!("Session ended"))
    );
    assert!(received_methods(&read_log(&log)).contains(&"session/cancel".to_string()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_gemini_legacy_acp_messages_and_model_switch() {
    if !server_up().await {
        eprintln!("skipping: no happy-server at {}", server());
        return;
    }
    let app = App::new().await;
    let work = tempfile::tempdir().unwrap();
    let gemini_home = tempfile::tempdir().unwrap();
    let scenario = work.path().join("scenario.json");
    let log = work.path().join("agent.log");
    let opts: Value = serde_json::from_str(PERM_OPTIONS).unwrap();
    std::fs::write(
        &scenario,
        json!({
            "record_env": ["GEMINI_MODEL", "GEMINI_API_KEY", "NODE_ENV", "DEBUG"],
            "counter_file": work.path().join("prompt-counter").display().to_string(),
            "session_id": "sess-g",
            "initialize": [{"result": {"protocolVersion": 1, "agentCapabilities": {"mcpCapabilities": {"http": true}}}}],
            "prompts": [[
                {"notify": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "**Planning**"}}},
                {"notify": {"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": " the answer"}}},
                {"notify": {"sessionUpdate": "tool_call", "toolCallId": "run-1", "title": "Shell", "kind": "execute", "status": "in_progress"}},
                {"request_permission": {"options": opts, "toolCall": {"toolCallId": "run-1", "kind": "execute"}}},
                {"notify": {"sessionUpdate": "tool_call_update", "toolCallId": "run-1", "status": "completed", "content": [{"type": "content", "content": {"type": "text", "text": "done"}}]}},
                {"notify": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Here you go.\n<options><option>More</option>"}}},
                {"notify": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "<option>Stop</option></options>"}}},
                {"respond": {"stopReason": "end_turn"}}
            ], [
                {"notify": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Switched."}}},
                {"respond": {"stopReason": "end_turn"}}
            ]]
        })
        .to_string(),
    )
    .unwrap();
    let wrapper = work.path().join("gemini");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nexec python3 '{}' '{}' '{}' \"$@\"\n",
            fake_agent().display(),
            scenario.display(),
            log.display()
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cfg = app.cfg.clone();
    let common = CommonOptions {
        started_by: Some("daemon".into()),
        working_directory: Some(work.path().to_path_buf()),
        lib_dir: None,
        mcp_bridge: None,
    };
    let opts = GeminiRunOptions {
        common,
        gemini_command: Some(wrapper.display().to_string()),
        gemini_home: Some(gemini_home.path().to_path_buf()),
    };
    let runner = tokio::spawn(run_gemini(cfg, opts));

    let s = app.find_session(work.path()).await;
    let md = app.state(&s, "metadata").await.unwrap();
    assert_eq!(
        (
            md["flavor"].clone(),
            md["startedBy"].clone(),
            md["startedFromDaemon"].clone()
        ),
        (json!("gemini"), json!("daemon"), json!(true))
    );

    app.send_user(&s, "hello", json!({"appendSystemPrompt": "SYSTEM"}), "g1")
        .await;
    app.approve_pending(&s, "execute").await;
    let acp = |bodies: &[Value]| -> Vec<Value> {
        bodies
            .iter()
            .filter(|b| b["role"] == "agent" && b["content"]["type"] == "acp")
            .map(|b| b["content"]["data"].clone())
            .collect()
    };
    let first = wait("task_complete", 30, async || {
        let b = app.messages(&s).await;
        let a = acp(&b);
        a.iter()
            .any(|m| m["type"] == "task_complete")
            .then_some((b, a))
    })
    .await;
    let (bodies, msgs) = first;
    assert!(bodies
        .iter()
        .all(|b| b["content"]["provider"].is_null() || b["content"]["provider"] == "gemini"));
    let types: Vec<&str> = msgs.iter().map(|m| m["type"].as_str().unwrap()).collect();
    eprintln!("gemini acp messages: {types:?}");
    assert_eq!(types.iter().filter(|t| **t == "task_started").count(), 1);
    assert!(msgs.iter().any(|m| m["type"] == "tool-call"
        && m["name"] == "GeminiReasoning"
        && m["input"]["title"] == "Planning"));
    assert!(msgs
        .iter()
        .any(|m| m["type"] == "tool-call" && m["name"] == "execute" && m["callId"] == "run-1"));
    assert!(msgs.iter().any(|m| m["type"] == "tool-result"
        && m["callId"] == "run-1"
        && m["output"][0]["content"]["text"] == "done"));
    assert!(msgs
        .iter()
        .any(|m| m["type"] == "permission-request" && m["toolName"] == "execute"));
    assert!(msgs
        .iter()
        .any(|m| m["type"] == "thinking" && m["text"] == "**Planning**"));
    let text = msgs
        .iter()
        .find(|m| m["type"] == "message")
        .expect("final message");
    assert_eq!(
        text["message"],
        "Here you go.\n<options>\n    <option>More</option>\n    <option>Stop</option>\n</options>"
    );
    assert_eq!(text["options"], json!(["More", "Stop"]));
    assert_eq!(types.last(), Some(&"task_complete"));
    wait("ready", 10, async || {
        app.messages(&s)
            .await
            .iter()
            .any(|b| b["content"]["type"] == "event" && b["content"]["data"]["type"] == "ready")
            .then_some(())
    })
    .await;

    // Model switch: new backend (new agent process) with the history injected.
    app.send_user(
        &s,
        "use flash now",
        json!({"model": "gemini-2.5-flash"}),
        "g2",
    )
    .await;
    wait("second turn", 30, async || {
        (acp(&app.messages(&s).await)
            .iter()
            .filter(|m| m["type"] == "task_complete")
            .count()
            == 2)
            .then_some(())
    })
    .await;
    let agent_log = read_log(&log);
    let envs: Vec<&Value> = agent_log
        .iter()
        .filter(|l| l.get("env").is_some())
        .collect();
    assert_eq!(envs.len(), 2, "two agent processes");
    assert_eq!(envs[0]["env"]["GEMINI_MODEL"], "gemini-2.5-pro");
    assert_eq!(envs[1]["env"]["GEMINI_MODEL"], "gemini-2.5-flash");
    assert_eq!(
        (
            envs[0]["env"]["NODE_ENV"].clone(),
            envs[0]["env"]["DEBUG"].clone()
        ),
        (json!("production"), json!(""))
    );
    assert_eq!(envs[0]["argv"], json!(["--experimental-acp"]));
    let prompts: Vec<String> = agent_log
        .iter()
        .filter(|l| l["recv"]["method"] == "session/prompt")
        .map(|l| {
            l["recv"]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        prompts[0],
        format!(
            "SYSTEM\n\nhello\n\n{}",
            happy_acp::gemini::config::CHANGE_TITLE_INSTRUCTION
        )
    );
    assert!(
        prompts[1].starts_with("[PREVIOUS CONVERSATION CONTEXT]\n"),
        "{}",
        prompts[1]
    );
    assert!(prompts[1].contains("User: hello\n\nAssistant: Here you go.\n\nUser: use flash now"));
    assert!(prompts[1].ends_with("[END OF PREVIOUS CONTEXT]\n\nuse flash now"));
    let saved: Value = serde_json::from_str(
        &std::fs::read_to_string(gemini_home.path().join(".gemini/config.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved["model"], "gemini-2.5-flash");

    // Abort then kill.
    app.rpc(&s, "abort", json!({})).await;
    wait("turn_aborted", 10, async || {
        acp(&app.messages(&s).await)
            .iter()
            .any(|m| m["type"] == "turn_aborted")
            .then_some(())
    })
    .await;
    let k = app.rpc(&s, "killSession", json!({})).await;
    assert_eq!(k["success"], true);
    let code = tokio::time::timeout(Duration::from_secs(20), runner)
        .await
        .expect("runner exits")
        .unwrap();
    assert_eq!(code.unwrap(), 0);
    let md = app.state(&s, "metadata").await.unwrap();
    assert_eq!(
        (md["lifecycleState"].clone(), md["archiveReason"].clone()),
        (json!("archived"), json!("User terminated"))
    );
}

#[tokio::test]
async fn mcp_stdio_bridge_forwards_change_title() {
    let titles = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let t = titles.clone();
    let server = happy_claude::happy_mcp::HappyMcpServer::start(move |title| {
        t.lock().unwrap().push(title);
        Ok(())
    })
    .await
    .unwrap();
    let (client, bridge_side) = tokio::io::duplex(1 << 16);
    let (br, bw) = tokio::io::split(bridge_side);
    let url = server.url.clone();
    tokio::spawn(async move { happy_acp::mcp_bridge::serve(br, bw, url).await });
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let (cr, mut cw) = tokio::io::split(client);
    let mut lines = tokio::io::BufReader::new(cr).lines();
    let mut call = async |v: Value| -> Value {
        cw.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
    };
    let init = call(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}})).await;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "Happy MCP Bridge");
    let list = call(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
    assert_eq!(list["result"]["tools"][0]["name"], "change_title");
    let r = call(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "change_title", "arguments": {"title": "New title"}}})).await;
    assert_eq!(
        r["result"]["content"][0]["text"],
        "Successfully changed chat title to: \"New title\""
    );
    assert_eq!(*titles.lock().unwrap(), vec!["New title".to_string()]);
    let bad = call(json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "nope", "arguments": {}}})).await;
    assert!(bad["error"].is_object());
    assert_eq!(
        happy_acp::mcp_bridge::resolve_url(&["--url".into(), "http://x".into()]).as_deref(),
        Some("http://x")
    );
}
