//! `openclaw/runOpenClaw.ts`: `happy openclaw` — an OpenClaw gateway session served as a Happy
//! session using the session protocol (turn-start / text / tool-call-start / turn-end envelopes
//! via `AcpSessionManager`, exactly like the TS runner).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_runtime::queue::MessageQueue;
use happy_acp::message::{AgentMessage, AgentStatus};
use happy_acp::runtime::{self, MetadataUpdater, RunError};
use happy_acp::session_manager::AcpSessionManager;
use happy_client::session::SessionClientEvent;
use happy_client::{Config, SessionClient};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::{SessionEnvelope, TurnEndStatus};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::backend::{OpenClawBackend, OpenClawBackendOptions};
use crate::cli::OpenClawOptions;
use crate::socket::LogFn;
use crate::types::GatewayConfig;

pub const TURN_TIMEOUT_MS: u64 = 5 * 60 * 1000;
const OPENCLAW_EXEC_TIMEOUT: Duration = Duration::from_secs(10);

/// `openclawExec(...args)`: trimmed stdout, `None` on spawn failure, non-zero exit or timeout
/// (`execFileSync` semantics; stderr is inherited).
pub fn openclaw_exec(bin: &str, args: &[&str]) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut s);
        s
    });
    let deadline = Instant::now() + OPENCLAW_EXEC_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    status
        .success()
        .then(|| String::from_utf8_lossy(&out).trim().to_owned())
}

/// `queryGatewayUrl()`: `openclaw status --json` -> `gateway.url`, else
/// `openclaw config get gateway.port` -> `ws://127.0.0.1:<port>`.
pub fn query_gateway_url(bin: &str) -> Option<String> {
    if let Some(s) = openclaw_exec(bin, &["status", "--json"]) {
        if let Ok(v) = serde_json::from_str::<Value>(&s) {
            if let Some(u) = v["gateway"]["url"].as_str().filter(|u| !u.is_empty()) {
                return Some(u.to_owned());
            }
        }
    }
    let port = openclaw_exec(bin, &["config", "get", "gateway.port"])?;
    (!port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .then(|| format!("ws://127.0.0.1:{port}"))
}

/// `resolveConfigPath()`: `OPENCLAW_CONFIG_PATH` (if non-empty) >
/// `OPENCLAW_STATE_DIR/openclaw.json` > `~/.openclaw/openclaw.json`.
pub fn resolve_config_path(env: &dyn Fn(&str) -> Option<String>, home: &Path) -> PathBuf {
    if let Some(p) = env("OPENCLAW_CONFIG_PATH").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    let state_dir = env("OPENCLAW_STATE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".openclaw"));
    state_dir.join("openclaw.json")
}

/// `queryGatewayToken()`: `gateway.auth.token` from the openclaw config file (read only).
pub fn query_gateway_token(config_path: &Path) -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(config_path).ok()?).ok()?;
    v["gateway"]["auth"]["token"].as_str().map(str::to_owned)
}

/// Environment / probe inputs of [`resolve_gateway_config_with`].
pub struct GatewayProbe<'a> {
    pub env: &'a dyn Fn(&str) -> Option<String>,
    pub openclaw_bin: &'a str,
    pub home: &'a Path,
}

/// `resolveGatewayConfig(opts)`: CLI args > env vars > the openclaw binary / config file.
pub fn resolve_gateway_config_with(
    opts: &OpenClawOptions,
    probe: &GatewayProbe<'_>,
) -> Result<GatewayConfig, String> {
    let env = probe.env;
    let url = opts
        .gateway_url
        .clone()
        .or_else(|| env("OPENCLAW_GATEWAY_URL"))
        .or_else(|| query_gateway_url(probe.openclaw_bin))
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            "OpenClaw gateway not found. Either:\n  - Install and run openclaw locally\n  - Set OPENCLAW_GATEWAY_URL env var\n  - Pass --gateway-url".to_owned()
        })?;
    let token = opts
        .gateway_token
        .clone()
        .or_else(|| env("OPENCLAW_GATEWAY_TOKEN"))
        .or_else(|| query_gateway_token(&resolve_config_path(env, probe.home)));
    let password = opts
        .gateway_password
        .clone()
        .or_else(|| env("OPENCLAW_GATEWAY_PASSWORD"));
    Ok(GatewayConfig {
        url,
        token,
        password,
    })
}

/// [`resolve_gateway_config_with`] on the process environment.
pub fn resolve_gateway_config(opts: &OpenClawOptions) -> Result<GatewayConfig, String> {
    let home = happy_client::config::home_dir();
    resolve_gateway_config_with(
        opts,
        &GatewayProbe {
            env: &|k| std::env::var(k).ok(),
            openclaw_bin: opts.openclaw_bin.as_deref().unwrap_or("openclaw"),
            home: &home,
        },
    )
}

/// First `n` UTF-16 units (`String.prototype.slice(0, n)`).
pub(crate) fn js_prefix(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&u)
}

type PendingTurn = Arc<Mutex<Option<oneshot::Sender<Result<(), String>>>>>;

fn clear_pending_turn(p: &PendingTurn, err: Option<String>) {
    if let Some(tx) = p.lock().unwrap().take() {
        let _ = tx.send(match err {
            Some(e) => Err(e),
            None => Ok(()),
        });
    }
}

struct Shared {
    verbose: bool,
    log: LogFn,
    client: SessionClient,
    sm: Mutex<AcpSessionManager>,
    thinking: AtomicBool,
    in_turn: AtomicBool,
    should_exit: AtomicBool,
    pending_turn: PendingTurn,
    queue: MessageQueue<()>,
    abort: Mutex<CancellationToken>,
}

impl Shared {
    fn send_envelopes(&self, envs: Vec<SessionEnvelope>) {
        if !envs.is_empty() {
            self.client.send_envelopes(envs);
        }
    }

    /// `onBackendMessage`.
    fn on_backend_message(&self, msg: &AgentMessage) {
        if self.verbose {
            (self.log)(&format!(
                "Backend message: {}",
                js_prefix(&msg.to_value().to_string(), 200)
            ));
        }
        if let AgentMessage::Status { status, detail } = msg {
            // Stale post-abort events must not flip the thinking/turn state.
            if self.in_turn.load(Ordering::SeqCst) {
                let next = *status == AgentStatus::Running;
                if self.thinking.swap(next, Ordering::SeqCst) != next {
                    self.client.keep_alive(next, "remote");
                }
                if *status == AgentStatus::Idle {
                    clear_pending_turn(&self.pending_turn, None);
                }
            }
            if matches!(status, AgentStatus::Error | AgentStatus::Stopped) {
                let d = detail.as_deref().unwrap_or_default();
                (self.log)(&format!("Backend {}: {d}", status.as_str()));
                self.should_exit.store(true, Ordering::SeqCst);
                self.queue.close();
                clear_pending_turn(
                    &self.pending_turn,
                    Some(format!("OpenClaw backend {}: {d}", status.as_str())),
                );
            }
        }
        if let AgentMessage::Event { name, .. } = msg {
            if name == "openclaw-pairing-required" {
                (self.log)("Device pairing required. Approve device via: openclaw devices list");
            }
        }
        let envs = self.sm.lock().unwrap().map_message(msg);
        self.send_envelopes(envs);
    }
}

async fn handle_abort(sh: &Shared, backend: &OpenClawBackend) {
    (sh.log)("Abort requested");
    if backend.session_key().is_some() {
        if let Err(e) = backend.cancel().await {
            happy_acp::debug!("[openclaw] Abort failed: {e}");
        }
    }
    // End the turn — the gateway may not send final/error after abort.
    sh.in_turn.store(false, Ordering::SeqCst);
    sh.thinking.store(false, Ordering::SeqCst);
    sh.client.keep_alive(false, "remote");
    clear_pending_turn(&sh.pending_turn, None);
    let old = std::mem::take(&mut *sh.abort.lock().unwrap());
    old.cancel();
}

/// `runOpenClaw(opts)`. `Ok(0)` when the runner stopped (killed, backend stopped/errored after
/// start); `Err` mirrors the TS rejection (gateway not found, connection / pairing failure).
pub async fn run_openclaw(cfg: Config, opts: OpenClawOptions) -> Result<i32, RunError> {
    let verbose = opts.verbose;
    happy_acp::logger::init(&cfg.logs_dir());
    let log: LogFn = Arc::new(move |msg: &str| {
        happy_acp::logger::debug(format!("[openclaw] {msg}"));
        if verbose {
            println!("[openclaw] {msg}");
        }
    });
    let gateway_config = resolve_gateway_config(&opts).map_err(RunError::Agent)?;
    log(&format!("Gateway URL: {}", gateway_config.url));

    let boot = runtime::bootstrap(&cfg, "openclaw", &opts.common).await?;
    log(&format!("Happy Session ID: {}", boot.client.id()));
    let client = boot.client.clone();
    let queue: MessageQueue<()> = MessageQueue::new(|_: &()| String::new());
    let sh = Arc::new(Shared {
        verbose,
        log: log.clone(),
        client: client.clone(),
        sm: Mutex::new(AcpSessionManager::new()),
        thinking: AtomicBool::new(false),
        in_turn: AtomicBool::new(false),
        should_exit: AtomicBool::new(false),
        pending_turn: Default::default(),
        queue: queue.clone(),
        abort: Mutex::new(CancellationToken::new()),
    });

    let backend = OpenClawBackend::new(OpenClawBackendOptions {
        home_dir: opts
            .identity_home
            .clone()
            .unwrap_or_else(happy_client::config::home_dir),
        gateway_config,
        log: Some(log.clone()),
        ..Default::default()
    });
    let listener = {
        let sh = sh.clone();
        backend.on_message(move |m| sh.on_backend_message(m))
    };

    let mut events = boot.events;
    let events_task = {
        let queue = queue.clone();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                if let SessionClientEvent::UserMessage(m) = ev {
                    if !m.content.text.is_empty() {
                        let _ = queue.push(m.content.text.clone(), ());
                    }
                }
            }
        })
    };
    client.keep_alive(false, "remote");
    let keep_alive = {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                sh.client
                    .keep_alive(sh.thinking.load(Ordering::SeqCst), "remote");
            }
        })
    };
    {
        let (sh, backend) = (sh.clone(), backend.clone());
        client.rpc().register("abort", move |_| {
            let (sh, backend) = (sh.clone(), backend.clone());
            async move {
                handle_abort(&sh, &backend).await;
                Ok(Value::Null)
            }
        });
    }
    {
        let backend = backend.clone();
        client.rpc().register("openclaw-retry-pairing", move |_| {
            backend.retry_connect();
            async { Ok(Value::Null) }
        });
    }
    let kill = {
        let (sh, backend) = (sh.clone(), backend.clone());
        move || {
            let (sh, backend) = (sh.clone(), backend.clone());
            async move {
                sh.should_exit.store(true, Ordering::SeqCst);
                sh.queue.close();
                clear_pending_turn(&sh.pending_turn, Some("Session terminated".into()));
                handle_abort(&sh, &backend).await;
            }
        }
    };
    {
        let kill = kill.clone();
        client.rpc().register("killSession", move |_| {
            tokio::spawn(kill());
            async { Ok(json!({"success": true, "message": "Killing happy-cli process"})) }
        });
    }
    let signal_task = {
        let kill = kill.clone();
        tokio::spawn(async move {
            runtime::termination_signal().await;
            kill().await;
        })
    };

    let result = run_loop(&sh, &backend).await;

    // finally
    keep_alive.abort();
    signal_task.abort();
    events_task.abort();
    clear_pending_turn(
        &sh.pending_turn,
        Some("OpenClaw runner shutting down".into()),
    );
    backend.off_message(listener);
    backend.dispose();
    MetadataUpdater::new(client.clone())
        .update_and_wait(|mut m| {
            m.lifecycle_state = Some("archived".into());
            m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
            m.archived_by = Some("cli".into());
            m.archive_reason = Some("Session ended".into());
            m
        })
        .await;
    client.send_session_death();
    client.flush().await;
    client.close().await;
    result
}

async fn run_loop(sh: &Arc<Shared>, backend: &OpenClawBackend) -> Result<i32, RunError> {
    let session_key = backend.start_session().await.map_err(RunError::Agent)?;
    (sh.log)(&format!("Connected. Session key: {session_key}"));
    while !sh.should_exit.load(Ordering::SeqCst) {
        let token = sh.abort.lock().unwrap().clone();
        let Some(batch) = sh.queue.next_batch(Some(&token)).await else {
            if sh.should_exit.load(Ordering::SeqCst) {
                break;
            }
            if token.is_cancelled() {
                continue;
            }
            break;
        };
        (sh.log)(&format!(
            "Incoming prompt: {}",
            js_prefix(&batch.message, 200)
        ));
        sh.in_turn.store(true, Ordering::SeqCst);
        let envs = sh.sm.lock().unwrap().start_turn();
        sh.send_envelopes(envs);
        // waitForTurnEnd: armed before the prompt is sent.
        let (tx, rx) = oneshot::channel();
        *sh.pending_turn.lock().unwrap() = Some(tx);
        let turn = async {
            backend.send_prompt(&session_key, &batch.message).await?;
            const TIMEOUT: &str = "Timed out waiting for OpenClaw to finish the turn";
            match tokio::time::timeout(Duration::from_millis(TURN_TIMEOUT_MS), rx).await {
                Ok(Ok(r)) => r,
                Ok(Err(_)) => Err(TIMEOUT.into()),
                Err(_) => {
                    sh.pending_turn.lock().unwrap().take();
                    Err(TIMEOUT.into())
                }
            }
        };
        let status = match turn.await {
            Ok(()) => TurnEndStatus::Completed,
            Err(e) => {
                (sh.log)(&format!("Turn ended: {e}"));
                TurnEndStatus::Failed
            }
        };
        let envs = sh.sm.lock().unwrap().end_turn(status);
        sh.send_envelopes(envs);
        sh.in_turn.store(false, Ordering::SeqCst);
        sh.thinking.store(false, Ordering::SeqCst);
        sh.client.keep_alive(false, "remote");
        sh.client.send_session_event(LegacyEvent::Ready {});
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn probe_env<'a>(m: &'a HashMap<&'a str, &'a str>) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| m.get(k).map(|v| v.to_string())
    }

    #[test]
    fn gateway_resolution_priority() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".openclaw")).unwrap();
        std::fs::write(
            home.path().join(".openclaw/openclaw.json"),
            r#"{"gateway":{"auth":{"token":"cfg-token"},"port":1}}"#,
        )
        .unwrap();
        let none = "/nonexistent/openclaw-bin";
        let env = HashMap::new();
        let e = probe_env(&env);
        let p = GatewayProbe {
            env: &e,
            openclaw_bin: none,
            home: home.path(),
        };
        // No URL anywhere -> the TS error.
        let err = resolve_gateway_config_with(&OpenClawOptions::default(), &p).unwrap_err();
        assert!(err.starts_with("OpenClaw gateway not found."));
        // CLI url; token from the config file.
        let o = OpenClawOptions {
            gateway_url: Some("ws://cli".into()),
            ..Default::default()
        };
        let c = resolve_gateway_config_with(&o, &p).unwrap();
        assert_eq!(
            c,
            GatewayConfig {
                url: "ws://cli".into(),
                token: Some("cfg-token".into()),
                password: None
            }
        );
        // Env beats config file; CLI beats env.
        let env: HashMap<&str, &str> = [
            ("OPENCLAW_GATEWAY_URL", "ws://env"),
            ("OPENCLAW_GATEWAY_TOKEN", "env-token"),
            ("OPENCLAW_GATEWAY_PASSWORD", "env-pw"),
        ]
        .into();
        let e = probe_env(&env);
        let p = GatewayProbe {
            env: &e,
            openclaw_bin: none,
            home: home.path(),
        };
        let c = resolve_gateway_config_with(&OpenClawOptions::default(), &p).unwrap();
        assert_eq!(
            (c.url.as_str(), c.token.as_deref(), c.password.as_deref()),
            ("ws://env", Some("env-token"), Some("env-pw"))
        );
        let o = OpenClawOptions {
            gateway_token: Some("cli-token".into()),
            gateway_password: Some("cli-pw".into()),
            ..Default::default()
        };
        let c = resolve_gateway_config_with(&o, &p).unwrap();
        assert_eq!(
            (c.token.as_deref(), c.password.as_deref()),
            (Some("cli-token"), Some("cli-pw"))
        );
        // Config path overrides.
        let env: HashMap<&str, &str> = [("OPENCLAW_STATE_DIR", "/s")].into();
        assert_eq!(
            resolve_config_path(&probe_env(&env), home.path()),
            PathBuf::from("/s/openclaw.json")
        );
        let env: HashMap<&str, &str> = [
            ("OPENCLAW_STATE_DIR", "/s"),
            ("OPENCLAW_CONFIG_PATH", "/c.json"),
        ]
        .into();
        assert_eq!(
            resolve_config_path(&probe_env(&env), home.path()),
            PathBuf::from("/c.json")
        );
        let env: HashMap<&str, &str> = [("OPENCLAW_CONFIG_PATH", "")].into();
        assert_eq!(
            resolve_config_path(&probe_env(&env), home.path()),
            home.path().join(".openclaw/openclaw.json")
        );
    }

    #[cfg(unix)]
    #[test]
    fn gateway_url_from_binary() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let bin = d.path().join("openclaw");
        let write = |script: &str| {
            std::fs::write(&bin, script).unwrap();
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        write("#!/bin/sh\nif [ \"$1\" = status ]; then echo '{\"gateway\":{\"url\":\"ws://status:9\"}}'; fi\n");
        assert_eq!(
            query_gateway_url(bin.to_str().unwrap()).as_deref(),
            Some("ws://status:9")
        );
        write("#!/bin/sh\nif [ \"$1\" = status ]; then exit 1; fi\necho ' 18789 '\n");
        assert_eq!(
            query_gateway_url(bin.to_str().unwrap()).as_deref(),
            Some("ws://127.0.0.1:18789")
        );
        write("#!/bin/sh\necho 'not json'\n");
        assert_eq!(query_gateway_url(bin.to_str().unwrap()), None);
        assert_eq!(query_gateway_url("/nonexistent/openclaw"), None);
    }
}
