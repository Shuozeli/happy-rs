//! `daemon/run.ts`: the daemon process. Lock, `daemon.state.json`, machine registration +
//! machine socket, session spawning and tracking (`/session-started` webhook matched on
//! `metadata.hostPid`), resume-in-place, `sessions.json`, heartbeat, self-restart, shutdown.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use happy_client::config::{detect_cli_availability, hostname, platform};
use happy_client::persistence::{acquire_daemon_lock, read_credentials, read_daemon_state, read_settings, write_daemon_state, DaemonLocalState};
use happy_client::{ApiClient, Config, MachineClient};
use happy_protocol::crypto::{EncryptionKey, Variant};
use happy_protocol::state::{DaemonState, MachineMetadata, ResumeSupport};
use indexmap::IndexMap;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use crate::control_client::{self, kill, pid_alive};
use crate::control_server::{BoxFut, ControlHandler, ControlServer};
use crate::env::{self, Env};
use crate::types::*;
use crate::{dlog, sessions_store};

pub const SPAWN_WEBHOOK_TIMEOUT: Duration = Duration::from_secs(15);

/// How to start a session process: `<program> <prefix_args...> <agent> --happy-starting-mode
/// remote --started-by daemon ...`. Default: this `happy-rs` executable. For the TS CLI:
/// `["node", "--no-warnings", "--no-deprecation", "<pkg>/dist/index.mjs"]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Launcher {
    pub program: PathBuf,
    pub prefix_args: Vec<String>,
}

impl Launcher {
    pub fn current_exe() -> Self {
        Self { program: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("happy-rs")), prefix_args: vec![] }
    }

    /// Parse a launcher spec: a JSON string array, or whitespace-separated words.
    pub fn parse(spec: &str) -> Option<Self> {
        let words: Vec<String> = if spec.trim_start().starts_with('[') { serde_json::from_str(spec).ok()? } else { spec.split_whitespace().map(str::to_owned).collect() };
        let (first, rest) = words.split_first()?;
        Some(Self { program: PathBuf::from(first), prefix_args: rest.to_vec() })
    }

    /// `HAPPY_DAEMON_SESSION_COMMAND` if set, else the current executable.
    pub fn from_env() -> Self {
        std::env::var("HAPPY_DAEMON_SESSION_COMMAND").ok().and_then(|s| Self::parse(&s)).unwrap_or_else(Self::current_exe)
    }

    /// Shell command line for tmux (`exec` so the pane PID is the session's `hostPid`).
    pub fn shell_command(&self, args: &[String]) -> String {
        std::iter::once(self.program.display().to_string()).chain(self.prefix_args.iter().cloned()).chain(args.iter().cloned()).map(|a| env::shell_escape(&a)).collect::<Vec<_>>().join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct DaemonOptions {
    pub cfg: Config,
    pub launcher: Launcher,
    /// Reported as `happyLibDir`; tools for the common RPCs live in `<lib>/tools/unpacked`.
    pub lib_dir: PathBuf,
    /// Executable used to hand off to a new daemon after an upgrade (`<exe> daemon start`).
    pub self_exe: PathBuf,
    pub webhook_timeout: Duration,
    pub heartbeat_interval: Duration,
    /// Restart when `self_exe` is replaced on disk (TS: `dist/index.mjs` mtime changed).
    pub watch_upgrades: bool,
}

impl DaemonOptions {
    pub fn from_env(cfg: Config) -> Self {
        let self_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("happy-rs"));
        Self {
            cfg,
            launcher: Launcher::from_env(),
            lib_dir: self_exe.parent().map(Path::to_path_buf).unwrap_or_default(),
            self_exe,
            webhook_timeout: SPAWN_WEBHOOK_TIMEOUT,
            heartbeat_interval: Duration::from_millis(std::env::var("HAPPY_DAEMON_HEARTBEAT_INTERVAL").ok().and_then(|v| v.parse().ok()).unwrap_or(60_000)),
            watch_upgrades: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownSource {
    HappyApp,
    HappyCli,
    OsSignal,
    Exception,
    /// Internal: the executable was replaced; hand off to a fresh daemon.
    Upgrade,
}

impl ShutdownSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HappyApp => "happy-app",
            Self::HappyCli => "happy-cli",
            Self::OsSignal => "os-signal",
            Self::Exception => "exception",
            Self::Upgrade => "upgrade",
        }
    }
}

type Awaiter = oneshot::Sender<Result<String, String>>;

#[derive(Default)]
struct State {
    /// `pidToTrackedSession` (insertion order = JS Map order for `/list`).
    children: IndexMap<u32, TrackedSession>,
    /// `sessionIdToFinishedSession`
    finished: HashMap<String, TrackedSession>,
    /// `pidToAwaiter`
    awaiters: HashMap<u32, Awaiter>,
}

pub struct Daemon {
    pub cfg: Config,
    launcher: Launcher,
    webhook_timeout: Duration,
    /// Daemon environment minus session-scoped keys (`ambientEnvironment`).
    ambient: Env,
    state: Mutex<State>,
    shutdown: mpsc::UnboundedSender<(ShutdownSource, Option<String>)>,
    token: Mutex<Option<String>>,
}

/// Spawn a detached process (own session, stdio ignored): TS `detached: true, stdio: 'ignore'`.
pub fn spawn_detached(program: &Path, args: &[String], cwd: Option<&Path>, env: &Env) -> std::io::Result<tokio::process::Child> {
    let mut c = tokio::process::Command::new(program);
    c.args(args).env_clear().envs(env).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    #[cfg(unix)]
    unsafe {
        c.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    c.spawn()
}

fn mkdir_error(directory: &str, e: &std::io::Error) -> String {
    let mut m = format!("Unable to create directory at '{directory}'. ");
    m += match e.raw_os_error() {
        Some(libc::EACCES) => "Permission denied. You don't have write access to create a folder at this location. Try using a different path or check your permissions.",
        Some(libc::ENOTDIR) => "A file already exists at this path or in the parent path. Cannot create a directory here. Please choose a different location.",
        Some(libc::ENOSPC) => "No space left on device. Your disk is full. Please free up some space and try again.",
        Some(libc::EROFS) => "The file system is read-only. Cannot create directories here. Please choose a writable location.",
        _ => {
            return format!("{m}System error: {e}. Please verify the path is valid and you have the necessary permissions.");
        }
    };
    m
}

/// `appendDaemonSpawnModeArgs`.
pub fn append_mode_args(args: &mut Vec<String>, o: &SpawnSessionOptions, agent: &str) {
    if agent != "claude" && agent != "codex" {
        return;
    }
    if let Some(p) = &o.permission_mode {
        if agent == "codex" || p != "default" {
            args.extend(["--permission-mode".into(), p.clone()]);
        }
    }
    if let Some(m) = o.model_mode.as_ref().filter(|m| *m != "default") {
        args.extend(["--model".into(), m.clone()]);
    }
    if let Some(e) = &o.effort_level {
        args.extend(["--effort".into(), e.clone()]);
    }
}

/// `buildResumeLaunch(session, {startedBy: 'daemon', claudeStartingMode: 'remote'})` -> (cwd, args).
pub fn build_resume_launch(session_id: &str, md: &Value) -> Result<(Option<String>, Vec<String>), String> {
    let s = |k: &str| md.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let flavor = md.get("flavor").and_then(Value::as_str);
    let cwd = md.get("path").and_then(Value::as_str).map(str::to_owned);
    if flavor == Some("codex") || s("codexThreadId").is_some() {
        let id = s("codexThreadId").ok_or_else(|| format!("Happy session {session_id} is missing its Codex thread ID."))?;
        return Ok((cwd, vec!["codex".into(), "--resume".into(), id, "--started-by".into(), "daemon".into()]));
    }
    if flavor == Some("claude") || s("claudeSessionId").is_some() {
        let id = s("claudeSessionId").ok_or_else(|| format!("Happy session {session_id} is missing its Claude session ID."))?;
        return Ok((cwd, ["claude", "--happy-starting-mode", "remote", "--started-by", "daemon", "--resume"].iter().map(|s| s.to_string()).chain([id]).collect()));
    }
    Err(format!("Happy session {session_id} uses unsupported flavor \"{}\".", flavor.unwrap_or("unknown")))
}

/// JS `parseInt` of the digits after `PID-`.
fn parse_pid_ref(session_id: &str) -> Option<u32> {
    let rest = session_id.strip_prefix("PID-")?.trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

impl Daemon {
    pub fn new(opts: &DaemonOptions, shutdown: mpsc::UnboundedSender<(ShutdownSource, Option<String>)>) -> Arc<Self> {
        let mut st = State::default();
        // Sessions survive daemon restarts for resume.
        for (id, s) in sessions_store::read(&opts.cfg) {
            let Some(key) = happy_protocol::b64::decode_array::<32>(&s.encryption_key) else { continue };
            st.finished.insert(
                id.clone(),
                TrackedSession {
                    happy_session_id: Some(id),
                    metadata: Some(s.metadata),
                    encryption: Some(SessionEncryption { key, variant: s.encryption_variant, seq: s.seq, metadata_version: s.metadata_version, agent_state_version: s.agent_state_version }),
                    ..TrackedSession::new(STARTED_BY_PERSISTED, 0)
                },
            );
        }
        if !st.finished.is_empty() {
            dlog!("[DAEMON RUN] Loaded {} persisted sessions from disk", st.finished.len());
        }
        Arc::new(Self {
            cfg: opts.cfg.clone(),
            launcher: opts.launcher.clone(),
            webhook_timeout: opts.webhook_timeout,
            ambient: env::sanitize(&env::process_env()),
            state: Mutex::new(st),
            shutdown,
            token: Mutex::new(read_credentials(&opts.cfg).map(|c| c.token)),
        })
    }

    pub fn request_shutdown(&self, source: ShutdownSource, message: Option<String>) {
        dlog!("[DAEMON RUN] Requesting shutdown (source: {}, errorMessage: {message:?})", source.as_str());
        let _ = self.shutdown.send((source, message));
    }

    pub fn children(&self) -> Vec<TrackedSession> {
        self.state.lock().unwrap().children.values().cloned().collect()
    }

    pub fn finished(&self, session_id: &str) -> Option<TrackedSession> {
        self.state.lock().unwrap().finished.get(session_id).cloned()
    }

    /// `onHappySessionWebhook`.
    pub fn on_session_webhook(&self, session_id: String, metadata: Value, encryption: Option<SessionEncryption>) {
        let Some(pid) = metadata.get("hostPid").and_then(Value::as_u64).filter(|p| *p > 0).map(|p| p as u32) else {
            dlog!("[DAEMON RUN] Session webhook missing hostPid for sessionId: {session_id}");
            return;
        };
        dlog!("[DAEMON RUN] Session webhook: {session_id}, PID: {pid}, started by: {}, hasEncryption: {}", metadata.get("startedBy").and_then(Value::as_str).unwrap_or("unknown"), encryption.is_some());
        if let Some(e) = &encryption {
            let rec = sessions_store::PersistedSession {
                encryption_key: happy_protocol::b64::encode(&e.key),
                encryption_variant: e.variant.clone(),
                seq: e.seq,
                metadata_version: e.metadata_version,
                agent_state_version: e.agent_state_version,
                metadata: metadata.clone(),
                saved_at: happy_protocol::session::now_ms(),
            };
            if let Err(err) = sessions_store::persist(&self.cfg, &session_id, &rec) {
                dlog!("[DAEMON RUN] Failed to persist session {session_id}: {err}");
            }
        }
        let mut st = self.state.lock().unwrap();
        match st.children.get_mut(&pid) {
            Some(existing) if existing.started_by == STARTED_BY_DAEMON => {
                existing.happy_session_id = Some(session_id.clone());
                existing.metadata = Some(metadata);
                existing.encryption = encryption;
                if let Some(a) = st.awaiters.remove(&pid) {
                    let _ = a.send(Ok(session_id));
                }
            }
            Some(_) => {}
            None => {
                let t = TrackedSession { happy_session_id: Some(session_id.clone()), metadata: Some(metadata), encryption, ..TrackedSession::new(STARTED_BY_EXTERNAL, pid) };
                st.children.insert(pid, t);
                dlog!("[DAEMON RUN] Registered externally-started session {session_id}");
            }
        }
    }

    /// `onChildExited`: keep resumable data, drop tracking; fail a pending spawn early.
    pub fn on_child_exited(&self, pid: u32, status: &str) {
        let mut st = self.state.lock().unwrap();
        if let Some(s) = st.children.shift_remove(&pid) {
            if let (Some(id), Some(_)) = (&s.happy_session_id, &s.encryption) {
                dlog!("[DAEMON RUN] Process PID {pid} exited, preserved session {id} for resume");
                st.finished.insert(id.clone(), s);
            }
        }
        if let Some(a) = st.awaiters.remove(&pid) {
            let _ = a.send(Err(format!("Session process exited before reporting (PID {pid}, {status})")));
        }
    }

    /// `stopSession`: by Happy session id or `PID-<n>`; SIGTERM + untrack.
    pub fn stop_session(&self, session_id: &str) -> bool {
        let by_pid = parse_pid_ref(session_id);
        let mut st = self.state.lock().unwrap();
        let found = st.children.iter().find(|(pid, s)| s.happy_session_id.as_deref() == Some(session_id) || by_pid == Some(**pid)).map(|(pid, _)| *pid);
        let Some(pid) = found else {
            dlog!("[DAEMON RUN] Session {session_id} not found");
            return false;
        };
        let sent = kill(pid, libc::SIGTERM);
        dlog!("[DAEMON RUN] Sent SIGTERM to session {session_id} (PID {pid}): {sent}");
        st.children.shift_remove(&pid);
        true
    }

    /// Heartbeat: drop children whose PID is gone.
    pub fn prune_dead(&self) {
        self.state.lock().unwrap().children.retain(|pid, _| {
            let alive = pid_alive(*pid);
            if !alive {
                dlog!("[DAEMON RUN] Removing stale session with PID {pid} (process no longer exists)");
            }
            alive
        });
    }

    async fn await_webhook(&self, pid: u32, rx: oneshot::Receiver<Result<String, String>>, tmux: bool) -> SpawnSessionResult {
        let suffix = if tmux { " (tmux)" } else { "" };
        match tokio::time::timeout(self.webhook_timeout, rx).await {
            Ok(Ok(Ok(session_id))) => SpawnSessionResult::Success { session_id },
            Ok(Ok(Err(e))) => SpawnSessionResult::error(e),
            _ => {
                self.state.lock().unwrap().awaiters.remove(&pid);
                dlog!("[DAEMON RUN] Session webhook timeout for PID {pid}{suffix}");
                SpawnSessionResult::error(format!("Session webhook timeout for PID {pid}{suffix}"))
            }
        }
    }

    /// `spawnTrackedHappyProcess`.
    async fn spawn_tracked(self: &Arc<Self>, args: Vec<String>, cwd: &Path, env: &Env, directory_created: bool, message: Option<String>) -> SpawnSessionResult {
        let argv: Vec<String> = self.launcher.prefix_args.iter().cloned().chain(args).collect();
        dlog!("[DAEMON RUN] Spawning: {} {} in {}", self.launcher.program.display(), argv.join(" "), cwd.display());
        let (pid, rx, mut child) = {
            let mut st = self.state.lock().unwrap();
            let child = match spawn_detached(&self.launcher.program, &argv, Some(cwd), env) {
                Ok(c) => c,
                Err(e) => return SpawnSessionResult::error(format!("Failed to spawn session: {e}")),
            };
            let Some(pid) = child.id() else { return SpawnSessionResult::error("Failed to spawn Happy process - no PID returned") };
            st.children.insert(pid, TrackedSession { is_child: true, directory_created, message, ..TrackedSession::new(STARTED_BY_DAEMON, pid) });
            let (tx, rx) = oneshot::channel();
            st.awaiters.insert(pid, tx);
            (pid, rx, child)
        };
        dlog!("[DAEMON RUN] Spawned process with PID {pid}, waiting for session webhook");
        let me = self.clone();
        tokio::spawn(async move {
            let status = child.wait().await.map(|s| s.to_string()).unwrap_or_else(|e| e.to_string());
            dlog!("[DAEMON RUN] Child PID {pid} exited with {status}");
            me.on_child_exited(pid, &status);
        });
        self.await_webhook(pid, rx, false).await
    }

    /// `spawnSession`.
    pub async fn spawn_session(self: &Arc<Self>, o: SpawnSessionOptions) -> SpawnSessionResult {
        dlog!("[DAEMON RUN] Spawning session {o:?}");
        let directory = o.directory.clone();
        let mut directory_created = false;
        if tokio::fs::metadata(&directory).await.is_err() {
            if !o.approved_new_directory_creation {
                return SpawnSessionResult::RequestToApproveDirectoryCreation { directory };
            }
            if let Err(e) = tokio::fs::create_dir_all(&directory).await {
                return SpawnSessionResult::error(mkdir_error(&directory, &e));
            }
            directory_created = true;
        }

        let mut extra = Env::new();
        if let Some(token) = &o.token {
            if o.agent.as_deref() == Some("codex") {
                let dir = std::env::temp_dir().join(format!("tmp-{}-{}", std::process::id(), uuid::Uuid::new_v4().simple()));
                if let Err(e) = std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(dir.join("auth.json"), token)) {
                    return SpawnSessionResult::error(format!("Failed to spawn session: {e}"));
                }
                extra.insert("CODEX_HOME".into(), dir.display().to_string());
            } else {
                extra.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), token.clone());
            }
        }
        if let Some(vars) = &o.environment_variables {
            extra.extend(env::sanitize(vars));
        }
        let fork_vars = [
            ("HAPPY_FORKED_FROM_SESSION_ID", &o.parent_session_id),
            ("HAPPY_FORKED_FROM_MESSAGE_ID", &o.forked_from_message_id),
            ("HAPPY_FORK_CLAUDE_SESSION_ID", &o.resume_claude_session_id),
            ("HAPPY_FORK_CODEX_THREAD_ID", &o.resume_codex_thread_id),
        ];
        for (k, v) in fork_vars {
            if let Some(v) = v {
                extra.insert(k.into(), v.clone());
            }
        }
        if o.is_side_chat {
            extra.insert("HAPPY_SIDE_CHAT".into(), "1".into());
        }
        let extra = env::expand(&extra, &self.ambient);
        let unresolved = env::unresolved_entries(&extra);
        if !unresolved.is_empty() {
            let m = format!(
                "Session environment is invalid - environment variables not found in daemon: {}. Ensure these variables are set in the daemon's environment before starting sessions.",
                unresolved.join("; ")
            );
            dlog!("[DAEMON RUN] {m}");
            return SpawnSessionResult::error(m);
        }
        let child_env = env::build_child_env(&self.ambient, &extra);

        // tmux only when the profile names a session (empty = current/most recent).
        if let Some(tmux_session) = extra.get("TMUX_SESSION_NAME").cloned() {
            if crate::tmux::is_available().await {
                // TS maps unknown agents to claude on this path.
                let agent = o.agent.as_deref().filter(|a| ["gemini", "codex", "openclaw", "agy"].contains(a)).unwrap_or("claude");
                let mut args: Vec<String> = vec![agent.into(), "--happy-starting-mode".into(), "remote".into(), "--started-by".into(), "daemon".into()];
                append_mode_args(&mut args, &o, agent);
                let resume = if agent == "claude" { o.resume_claude_session_id.clone() } else if agent == "codex" { o.resume_codex_thread_id.clone() } else { None };
                if let Some(r) = resume {
                    args.extend(["--resume".into(), r]);
                }
                let command = env::wrap_tmux_command(&format!("exec {}", self.launcher.shell_command(&args)), &extra);
                let window = format!("happy-{}-{agent}", happy_protocol::session::now_ms());
                match crate::tmux::spawn_in_tmux(&command, &tmux_session, &window, &directory, &child_env).await {
                    Ok(t) => {
                        let message = if directory_created {
                            format!("The path '{directory}' did not exist. We created a new folder and spawned a new session in tmux session '{tmux_session}'. Use 'tmux attach -t {tmux_session}' to view the session.")
                        } else {
                            format!("Spawned new session in tmux session '{tmux_session}'. Use 'tmux attach -t {tmux_session}' to view the session.")
                        };
                        let rx = {
                            let mut st = self.state.lock().unwrap();
                            st.children.insert(t.pid, TrackedSession { tmux_session_id: Some(t.session_id), directory_created, message: Some(message), ..TrackedSession::new(STARTED_BY_DAEMON, t.pid) });
                            let (tx, rx) = oneshot::channel();
                            st.awaiters.insert(t.pid, tx);
                            rx
                        };
                        return self.await_webhook(t.pid, rx, true).await;
                    }
                    Err(e) => dlog!("[DAEMON RUN] Failed to spawn in tmux: {e}, falling back to regular spawning"),
                }
            }
        }

        let agent = match o.agent.as_deref() {
            None => "claude",
            Some(a) if crate::control_server::AGENTS.contains(&a) => a,
            Some(a) => return SpawnSessionResult::error(format!("Unsupported agent type: '{a}'. Please update your CLI to the latest version.")),
        };
        let mut args: Vec<String> = vec![agent.into(), "--happy-starting-mode".into(), "remote".into(), "--started-by".into(), "daemon".into()];
        append_mode_args(&mut args, &o, agent);
        if let (Some(r), "claude") = (&o.resume_claude_session_id, agent) {
            args.extend(["--resume".into(), r.clone()]);
        }
        if let (Some(r), "codex") = (&o.resume_codex_thread_id, agent) {
            args.extend(["--resume".into(), r.clone()]);
        }
        let message = directory_created.then(|| format!("The path '{directory}' did not exist. We created a new folder and spawned a new session there."));
        self.spawn_tracked(args, Path::new(&directory), &child_env, directory_created, message).await
    }

    fn find_tracked(&self, session_id: &str) -> Option<TrackedSession> {
        let st = self.state.lock().unwrap();
        st.children.values().find(|s| s.happy_session_id.as_deref() == Some(session_id)).cloned().or_else(|| st.finished.get(session_id).cloned())
    }

    fn update_tracked_metadata(&self, session_id: &str, md: &Value) {
        let mut st = self.state.lock().unwrap();
        for s in st.children.values_mut().filter(|s| s.happy_session_id.as_deref() == Some(session_id)) {
            s.metadata = Some(md.clone());
        }
        if let Some(s) = st.finished.get_mut(session_id) {
            s.metadata = Some(md.clone());
        }
    }

    /// `fetchServerSessionMetadata`.
    async fn fetch_server_metadata(&self, session_id: &str, e: &SessionEncryption) -> Option<Value> {
        let token = self.token.lock().unwrap().clone()?;
        let v: Value = reqwest::Client::new().get(format!("{}/v1/sessions", self.cfg.server_url)).bearer_auth(token).timeout(Duration::from_secs(10)).send().await.ok()?.json().await.ok()?;
        let s = v["sessions"].as_array()?.iter().find(|s| s["id"] == session_id)?;
        let variant = if e.variant == "dataKey" { Variant::DataKey } else { Variant::Legacy };
        EncryptionKey::new(e.key, variant).decrypt_b64(s["metadata"].as_str()?)
    }

    /// `resumeSession`: respawn the agent for a known session and reconnect it in place.
    pub async fn resume_session(self: &Arc<Self>, session_id: &str, model: Option<String>, permission_mode: Option<String>) -> SpawnSessionResult {
        let Some(tracked) = self.find_tracked(session_id) else {
            return SpawnSessionResult::error(format!("Session {session_id} is not tracked by this daemon. It may have been started before the daemon or on another machine."));
        };
        let Some(mut md) = tracked.metadata.clone().filter(|m| !m.is_null()) else {
            return SpawnSessionResult::error(format!("Session {session_id} has no metadata. Cannot resume."));
        };
        let Some(enc) = tracked.encryption.clone() else {
            return SpawnSessionResult::error(format!(
                "Session {session_id} has no stored encryption data. It was likely started before this feature was available. Restart the daemon and start a new session to enable resume."
            ));
        };
        let has = |m: &Value, k: &str| m.get(k).and_then(Value::as_str).is_some_and(|s| !s.is_empty());
        let flavor = md.get("flavor").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
        let needs_fetch = (!has(&md, "claudeSessionId") && flavor.as_deref().is_none_or(|f| f == "claude")) || (!has(&md, "codexThreadId") && flavor.as_deref() == Some("codex"));
        if needs_fetch {
            if let Some(server_md) = self.fetch_server_metadata(session_id, &enc).await {
                md = server_md;
                self.update_tracked_metadata(session_id, &md);
            }
        }
        let fail = |m: String| SpawnSessionResult::error(format!("Failed to resume session: {m}"));
        let (cwd, mut args) = match build_resume_launch(session_id, &md) {
            Ok(l) => l,
            Err(e) => return fail(e),
        };
        if let Some(m) = model.filter(|m| !m.is_empty()) {
            args.extend(["--model".into(), m]);
        }
        let is_codex = md.get("flavor").and_then(Value::as_str) == Some("codex");
        if let Some(p) = permission_mode.filter(|p| !p.is_empty() && (is_codex || p != "default")) {
            args.extend(["--permission-mode".into(), p]);
        }
        let Some(cwd) = cwd else { return fail("The \"path\" argument must be of type string or an instance of Buffer or URL. Received undefined".into()) };
        if tokio::fs::metadata(&cwd).await.is_err() {
            return fail(format!("ENOENT: no such file or directory, access '{cwd}'"));
        }
        let explicit: Env = [
            ("HAPPY_RECONNECT_SESSION_ID", session_id.to_owned()),
            ("HAPPY_RECONNECT_ENCRYPTION_KEY", happy_protocol::b64::encode(&enc.key)),
            ("HAPPY_RECONNECT_ENCRYPTION_VARIANT", enc.variant.clone()),
            ("HAPPY_RECONNECT_SEQ", enc.seq.to_string()),
            ("HAPPY_RECONNECT_METADATA_VERSION", enc.metadata_version.to_string()),
            ("HAPPY_RECONNECT_AGENT_STATE_VERSION", enc.agent_state_version.to_string()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        let env = env::build_child_env(&self.ambient, &explicit);
        self.spawn_tracked(args, Path::new(&cwd), &env, false, None).await
    }
}

/// Adapter so the control server can hold the daemon.
pub struct DaemonControl(pub Arc<Daemon>);

impl ControlHandler for DaemonControl {
    fn children(&self) -> Vec<TrackedSession> {
        self.0.children()
    }
    fn stop_session(&self, session_id: &str) -> bool {
        self.0.stop_session(session_id)
    }
    fn spawn_session(&self, options: SpawnSessionOptions) -> BoxFut<SpawnSessionResult> {
        let d = self.0.clone();
        Box::pin(async move { d.spawn_session(options).await })
    }
    fn request_shutdown(&self) {
        self.0.request_shutdown(ShutdownSource::HappyCli, None);
    }
    fn on_session_webhook(&self, session_id: String, metadata: Value, encryption: Option<SessionEncryption>) {
        self.0.on_session_webhook(session_id, metadata, encryption);
    }
}

/// `detectResumeSupport()`: `agent.key` holds non-empty `token` + `secret` strings.
pub fn detect_resume_support(cfg: &Config) -> ResumeSupport {
    let authed = std::fs::read_to_string(cfg.home_dir.join("agent.key"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .is_some_and(|v| ["token", "secret"].iter().all(|k| v[k].as_str().is_some_and(|s| !s.is_empty())));
    ResumeSupport { rpc_available: authed, requires_same_machine: true, requires_happy_agent_auth: true, happy_agent_authenticated: authed, detected_at: happy_protocol::session::now_ms(), extra: Default::default() }
}

/// `initialMachineMetadata` (`resumeSupport.rpcAvailable` forced true: the daemon serves resume).
pub fn initial_machine_metadata(cfg: &Config, lib_dir: &Path) -> MachineMetadata {
    let host_suffix = if std::env::var("HAPPY_VARIANT").as_deref() == Ok("dev") { "-dev" } else { "" };
    MachineMetadata {
        host: format!("{}{host_suffix}", hostname()),
        platform: platform().into(),
        happy_cli_version: cfg.cli_version.clone(),
        home_dir: happy_client::config::home_dir().display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        cli_availability: Some(detect_cli_availability()),
        resume_support: Some(ResumeSupport { rpc_available: true, ..detect_resume_support(cfg) }),
        extra: Default::default(),
    }
}

/// The keepalive capability re-detection (`sendKeepAlive`): first call and any change in
/// CLI availability or resume support pushes a metadata update.
pub fn keepalive_hook(cfg: Config) -> happy_client::machine::KeepaliveHook {
    let last: Mutex<Option<(happy_protocol::state::CliAvailability, ResumeSupport)>> = Mutex::new(None);
    Arc::new(move |current: &Option<MachineMetadata>| {
        let avail = detect_cli_availability();
        let resume = detect_resume_support(&cfg);
        let mut last = last.lock().unwrap();
        let changed = match &*last {
            None => true,
            Some((a, r)) => {
                (a.claude, a.codex, a.gemini, a.openclaw) != (avail.claude, avail.codex, avail.gemini, avail.openclaw)
                    || (r.rpc_available, r.happy_agent_authenticated) != (resume.rpc_available, resume.happy_agent_authenticated)
            }
        };
        if !changed {
            return None;
        }
        *last = Some((avail.clone(), resume.clone()));
        let mut md = current.clone().unwrap_or_default();
        md.cli_availability = Some(avail);
        md.resume_support = Some(ResumeSupport { rpc_available: true, ..resume });
        Some(md)
    })
}

fn exe_mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).ok()?.modified().ok()
}

/// `startDaemon()`: runs until shutdown; returns the process exit code.
pub async fn start_daemon(opts: DaemonOptions) -> i32 {
    let cfg = opts.cfg.clone();
    let log_path = crate::logger::init_daemon_log(&cfg.logs_dir());
    dlog!("[DAEMON RUN] Starting daemon process (home {}, server {})", cfg.home_dir.display(), cfg.server_url);

    if control_client::is_daemon_running_current_version(&cfg).await {
        dlog!("[DAEMON RUN] Daemon version matches, keeping existing daemon");
        println!("Daemon already running with matching version");
        return 0;
    }
    control_client::stop_daemon(&cfg).await;

    let Some(lock) = acquire_daemon_lock(&cfg, 5, Duration::from_millis(200)).await else {
        dlog!("[DAEMON RUN] Failed to acquire daemon lock; daemon startup did not complete");
        return 1;
    };

    let Some(creds) = read_credentials(&cfg) else {
        eprintln!("Not authenticated: run `happy auth login` (or `happy`) first");
        dlog!("[DAEMON RUN][FATAL] No credentials");
        return 1;
    };
    let machine_id = match read_settings(&cfg).machine_id {
        Some(m) => m,
        None => match happy_client::api::ensure_machine_id(&cfg, false).await {
            Ok(m) => m,
            Err(e) => {
                dlog!("[DAEMON RUN][FATAL] {e}");
                return 1;
            }
        },
    };

    let (shutdown_tx, mut shutdown_rx) = mpsc::unbounded_channel();
    let daemon = Daemon::new(&opts, shutdown_tx);

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        for kind in [SignalKind::interrupt(), SignalKind::terminate()] {
            if let Ok(mut s) = signal(kind) {
                let d = daemon.clone();
                tokio::spawn(async move {
                    if s.recv().await.is_some() {
                        d.request_shutdown(ShutdownSource::OsSignal, None);
                    }
                });
            }
        }
    }

    let mut control = match ControlServer::start(Arc::new(DaemonControl(daemon.clone()))).await {
        Ok(c) => c,
        Err(e) => {
            dlog!("[DAEMON RUN][FATAL] control server: {e}");
            return 1;
        }
    };
    let file_state = DaemonLocalState {
        pid: std::process::id(),
        http_port: control.port,
        start_time: crate::logger::js_locale_now(),
        started_with_cli_version: cfg.cli_version.clone(),
        last_heartbeat: None,
        daemon_log_path: Some(log_path.display().to_string()),
    };
    if let Err(e) = write_daemon_state(&cfg, &file_state) {
        dlog!("[DAEMON RUN][FATAL] writing daemon state: {e}");
        control.stop().await;
        return 1;
    }
    dlog!("[DAEMON RUN] Daemon state written");

    let initial_daemon_state = DaemonState { status: "offline".into(), pid: Some(std::process::id()), http_port: Some(control.port), started_at: Some(happy_protocol::session::now_ms()), ..Default::default() };
    let api = ApiClient::new(cfg.clone(), creds);
    let metadata = initial_machine_metadata(&cfg, &opts.lib_dir);
    let machine = match api.get_or_create_machine(&machine_id, &metadata, Some(&initial_daemon_state)).await {
        Ok((m, warn)) => {
            if let Some(w) = warn {
                dlog!("[DAEMON RUN] Machine registration degraded (offline/rejected): {w}");
            }
            m
        }
        Err(e) => {
            dlog!("[DAEMON RUN][FATAL] machine registration: {e}");
            control.stop().await;
            control_client::cleanup_daemon_state(&cfg);
            return 1;
        }
    };
    dlog!("[DAEMON RUN] Machine registered: {}", machine.id);
    let (machine_client, _machine_events) = MachineClient::new(&api, machine);
    machine_client.set_http_port(control.port);
    machine_client.set_keepalive_hook(keepalive_hook(cfg.clone()));
    crate::machine_rpc::register(machine_client.rpc(), daemon.clone(), &opts.lib_dir);
    machine_client.connect();

    // Heartbeat: prune, upgrade detection, state ownership, heartbeat write.
    let heartbeat = {
        let (daemon, cfg, file_state) = (daemon.clone(), cfg.clone(), file_state.clone());
        let initial_mtime = if opts.watch_upgrades { exe_mtime(&opts.self_exe) } else { None };
        let self_exe = opts.self_exe.clone();
        let every = opts.heartbeat_interval.max(Duration::from_millis(10));
        tokio::spawn(async move {
            let mut t = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            loop {
                t.tick().await;
                daemon.prune_dead();
                if let Some(m0) = initial_mtime {
                    if exe_mtime(&self_exe).is_some_and(|m| m != m0) {
                        dlog!("[DAEMON RUN] Daemon executable replaced on disk, handing off to new daemon");
                        daemon.request_shutdown(ShutdownSource::Upgrade, None);
                        return;
                    }
                }
                if read_daemon_state(&cfg).is_some_and(|s| s.pid != std::process::id()) {
                    daemon.request_shutdown(ShutdownSource::Exception, Some("A different daemon was started without killing us. We should kill ourselves.".into()));
                    return;
                }
                let st = DaemonLocalState { last_heartbeat: Some(crate::logger::js_locale_now()), ..file_state.clone() };
                if let Err(e) = write_daemon_state(&cfg, &st) {
                    dlog!("[DAEMON RUN] Failed to write heartbeat: {e}");
                }
            }
        })
    };

    let caffeinate = crate::caffeinate::start(&cfg);
    dlog!("[DAEMON RUN] Daemon started successfully, waiting for shutdown request");
    let (source, message) = shutdown_rx.recv().await.unwrap_or((ShutdownSource::Exception, Some("shutdown channel closed".into())));
    dlog!("[DAEMON RUN] Starting proper cleanup (source: {}, errorMessage: {message:?})...", source.as_str());
    // Fallback like TS: if cleanup wedges, force-exit.
    let cleanup_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let done = cleanup_done.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(5));
            if !done.load(std::sync::atomic::Ordering::SeqCst) {
                std::process::exit(1);
            }
        });
    }
    heartbeat.abort();

    if source != ShutdownSource::Upgrade {
        let now = happy_protocol::session::now_ms();
        let src = source.as_str().to_owned();
        let update = machine_client.update_daemon_state(move |s| {
            let mut s = s.unwrap_or_default();
            s.status = "shutting-down".into();
            s.shutdown_requested_at = Some(now);
            s.shutdown_source = Some(src.clone());
            s
        });
        if tokio::time::timeout(Duration::from_millis(1500), update).await.is_err() {
            dlog!("[DAEMON RUN] daemonState shutting-down update timed out");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    machine_client.shutdown();
    control.stop().await;
    control_client::cleanup_daemon_state(&cfg);
    crate::caffeinate::stop(caffeinate);
    drop(lock);

    if source == ShutdownSource::Upgrade {
        if let Err(e) = spawn_detached(&opts.self_exe, &["daemon".into(), "start".into()], None, &env::sanitize(&env::process_env())) {
            dlog!("[DAEMON RUN] Failed to spawn new daemon: {e}");
        }
    }
    cleanup_done.store(true, std::sync::atomic::Ordering::SeqCst);
    dlog!("[DAEMON RUN] Cleanup completed, exiting process");
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_args() {
        let o = |p: Option<&str>, m: Option<&str>, e: Option<&str>| SpawnSessionOptions { permission_mode: p.map(Into::into), model_mode: m.map(Into::into), effort_level: e.map(Into::into), ..Default::default() };
        let mut a = vec![];
        append_mode_args(&mut a, &o(Some("default"), Some("default"), None), "claude");
        assert!(a.is_empty());
        append_mode_args(&mut a, &o(Some("default"), Some("haiku"), Some("low")), "codex");
        assert_eq!(a, ["--permission-mode", "default", "--model", "haiku", "--effort", "low"]);
        let mut a = vec![];
        append_mode_args(&mut a, &o(Some("plan"), Some("sonnet"), None), "gemini");
        assert!(a.is_empty());
    }

    #[test]
    fn resume_launch() {
        assert_eq!(
            build_resume_launch("s", &json!({"path": "/w", "flavor": "claude", "claudeSessionId": "c1"})).unwrap(),
            (Some("/w".into()), ["claude", "--happy-starting-mode", "remote", "--started-by", "daemon", "--resume", "c1"].map(String::from).to_vec())
        );
        assert_eq!(build_resume_launch("s", &json!({"path": "/w", "codexThreadId": "t"})).unwrap().1, ["codex", "--resume", "t", "--started-by", "daemon"].map(String::from).to_vec());
        assert_eq!(build_resume_launch("s", &json!({"flavor": "claude"})).unwrap_err(), "Happy session s is missing its Claude session ID.");
        assert_eq!(build_resume_launch("s", &json!({"flavor": "gemini"})).unwrap_err(), "Happy session s uses unsupported flavor \"gemini\".");
        assert_eq!(build_resume_launch("s", &json!({})).unwrap_err(), "Happy session s uses unsupported flavor \"unknown\".");
    }

    #[test]
    fn launcher_and_pid_refs() {
        let l = Launcher::parse(r#"["node", "--no-warnings", "/p/dist/index.mjs"]"#).unwrap();
        assert_eq!((l.program.to_str().unwrap(), l.prefix_args.len()), ("node", 2));
        assert_eq!(Launcher::parse("happy  --x").unwrap().prefix_args, ["--x"]);
        assert!(Launcher::parse("  ").is_none());
        assert_eq!(l.shell_command(&["claude".into(), "it's".into()]), "'node' '--no-warnings' '/p/dist/index.mjs' 'claude' 'it'\\''s'");
        assert_eq!((parse_pid_ref("PID-123"), parse_pid_ref("PID-12x"), parse_pid_ref("PID-"), parse_pid_ref("123")), (Some(123), Some(12), None, None));
    }

    #[test]
    fn mkdir_errors() {
        let e = std::io::Error::from_raw_os_error(libc::EACCES);
        assert!(mkdir_error("/x", &e).starts_with("Unable to create directory at '/x'. Permission denied."));
        let e = std::io::Error::from_raw_os_error(libc::EEXIST);
        assert!(mkdir_error("/x", &e).contains("System error: "));
    }

    #[test]
    fn resume_support_detection() {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config::new(d.path(), "http://x", "1.2.6");
        assert!(!detect_resume_support(&cfg).happy_agent_authenticated);
        std::fs::write(d.path().join("agent.key"), r#"{"token":"t","secret":"c2VjcmV0"}"#).unwrap();
        let r = detect_resume_support(&cfg);
        assert!(r.happy_agent_authenticated && r.rpc_available && r.requires_same_machine);
        let md = initial_machine_metadata(&cfg, Path::new("/lib"));
        assert_eq!(serde_json::to_value(&md).unwrap()["resumeSupport"]["rpcAvailable"], true);
        assert_eq!(md.happy_lib_dir, "/lib");
        // Keepalive hook: first call pushes, unchanged second call does not.
        let hook = keepalive_hook(cfg);
        let first = hook(&Some(md.clone())).unwrap();
        assert_eq!(first.host, md.host);
        assert!(hook(&Some(first)).is_none());
    }
}
