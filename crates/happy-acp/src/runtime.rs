//! Session bootstrap shared by `runAcp` / `runGemini`: machine registration,
//! `createSessionMetadata`, session creation (retrying while the server is unreachable), daemon
//! notification, the Happy MCP server, ordered metadata updates and console logging helpers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use happy_claude::happy_mcp::HappyMcpServer;
use happy_claude::sender::ClaudeSender;
use happy_client::config::{detect_cli_availability, hostname, platform};
use happy_client::session::SessionClientEvent;
use happy_client::{ApiClient, Config, SessionClient};
use happy_protocol::state::{AgentState, MachineMetadata, Metadata};
use happy_protocol::Nullable;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};

use crate::backend::McpServerSpec;
use crate::message::McpServerConfig;

/// Runner failure (the TS runners throw; `index.ts` prints `Error: <message>` and exits 1).
#[derive(Debug)]
pub enum RunError {
    NotAuthenticated,
    Api(String),
    Agent(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::NotAuthenticated => {
                f.write_str("Not authenticated: run `happy auth login` first")
            }
            RunError::Api(e) | RunError::Agent(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for RunError {}

/// Options common to both runners.
#[derive(Debug, Clone, Default)]
pub struct CommonOptions {
    /// `--started-by <value>` (raw; `undefined` -> `terminal`).
    pub started_by: Option<String>,
    /// `process.cwd()` (default: the current directory).
    pub working_directory: Option<PathBuf>,
    /// `projectPath()` (default: the executable's directory).
    pub lib_dir: Option<PathBuf>,
    /// Program + leading args of a stdio MCP bridge (`happy-mcp.mjs` equivalent) that accepts
    /// `--url <http-mcp-url>`, e.g. `["/usr/bin/happy-rs", "mcp-bridge"]`. `None`: offer the Happy
    /// MCP server over HTTP when the agent supports it (`mcpCapabilities.http`).
    pub mcp_bridge: Option<Vec<String>>,
}

impl CommonOptions {
    pub fn started_by_daemon(&self) -> bool {
        self.started_by.as_deref() == Some("daemon")
    }
}

pub struct Bootstrap {
    pub api: ApiClient,
    pub client: SessionClient,
    pub events: mpsc::UnboundedReceiver<SessionClientEvent>,
    pub metadata: Metadata,
    pub machine_id: String,
    pub cwd: PathBuf,
    pub lib_dir: PathBuf,
}

fn git_branch(cwd: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let b = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!b.is_empty() && b != "HEAD").then_some(b)
}

/// `createSessionMetadata({flavor, machineId, startedBy, sandbox})`.
pub fn create_session_metadata(
    cfg: &Config,
    flavor: &str,
    machine_id: &str,
    started_by: Option<&str>,
    sandbox: Option<&serde_json::Value>,
    cwd: &Path,
    lib_dir: &Path,
) -> (AgentState, Metadata) {
    let state = AgentState {
        controlled_by_user: Nullable::Value(false),
        ..Default::default()
    };
    let home = happy_client::config::home_dir();
    let sandbox_on = sandbox.is_some_and(|s| s["enabled"] == true);
    let metadata = Metadata {
        path: cwd.display().to_string(),
        host: hostname(),
        version: Some(cfg.cli_version.clone()),
        os: Some(platform().into()),
        machine_id: Some(machine_id.to_owned()),
        home_dir: home.display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        happy_tools_dir: lib_dir.join("tools").join("unpacked").display().to_string(),
        started_from_daemon: Some(started_by == Some("daemon")),
        host_pid: Some(std::process::id()),
        started_by: Some(
            started_by
                .filter(|s| !s.is_empty())
                .unwrap_or("terminal")
                .to_owned(),
        ),
        lifecycle_state: Some("running".into()),
        lifecycle_state_since: Some(happy_protocol::session::now_ms()),
        flavor: Some(flavor.to_owned()),
        sandbox: if sandbox_on {
            Nullable::Value(sandbox.cloned().unwrap())
        } else {
            Nullable::Null
        },
        dangerously_skip_permissions: Nullable::Null,
        git_branch: git_branch(cwd),
        ..Default::default()
    };
    (state, metadata)
}

/// Machine registration + session creation + daemon notification + common RPC handlers.
pub async fn bootstrap(
    cfg: &Config,
    flavor: &str,
    common: &CommonOptions,
) -> Result<Bootstrap, RunError> {
    Ok(bootstrap_with(cfg, flavor, common, |_| async {})
        .await?
        .boot)
}

pub struct BootstrapWith<T> {
    pub boot: Bootstrap,
    pub extra: T,
}

/// [`bootstrap`] running `between(api)` after machine registration and before session creation
/// (where `runGemini` fetches the Gemini vendor token).
pub async fn bootstrap_with<T, F, Fut>(
    cfg: &Config,
    flavor: &str,
    common: &CommonOptions,
    between: F,
) -> Result<BootstrapWith<T>, RunError>
where
    F: FnOnce(ApiClient) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    let creds =
        happy_client::persistence::read_credentials(cfg).ok_or(RunError::NotAuthenticated)?;
    let api = ApiClient::new(cfg.clone(), creds);
    let settings = happy_client::persistence::read_settings(cfg);
    let machine_id = match settings.machine_id.clone() {
        Some(m) => m,
        None => happy_client::api::ensure_machine_id(cfg, false)
            .await
            .map_err(|e| RunError::Api(e.to_string()))?,
    };
    let cwd = common
        .working_directory
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let lib_dir = common.lib_dir.clone().unwrap_or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
            .unwrap_or_default()
    });
    let home = happy_client::config::home_dir();
    let host_suffix = if std::env::var("HAPPY_VARIANT").as_deref() == Ok("dev") {
        "-dev"
    } else {
        ""
    };
    let machine_md = MachineMetadata {
        host: format!("{}{host_suffix}", hostname()),
        platform: platform().into(),
        happy_cli_version: cfg.cli_version.clone(),
        home_dir: home.display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        cli_availability: Some(detect_cli_availability()),
        resume_support: None,
        extra: Default::default(),
    };
    let _ = api
        .get_or_create_machine(&machine_id, &machine_md, None)
        .await;
    let extra = between(api.clone()).await;
    let sandbox = settings.sandbox_config.clone();
    let (state, metadata) = create_session_metadata(
        cfg,
        flavor,
        &machine_id,
        common.started_by.as_deref(),
        sandbox.as_ref(),
        &cwd,
        &lib_dir,
    );
    // setupOfflineReconnection: keep retrying while the server is unreachable.
    let session = loop {
        match api
            .get_or_create_session(&uuid::Uuid::new_v4().to_string(), &metadata, Some(&state))
            .await
        {
            Ok(Some(s)) => break s,
            Ok(None) => tokio::time::sleep(std::time::Duration::from_secs(5)).await,
            Err(e) => return Err(RunError::Api(e.to_string())),
        }
    };
    let metadata = session.metadata.clone();
    let enc = json!({
        "encryptionKey": happy_protocol::b64::encode(&session.key.key),
        "encryptionVariant": session.key.variant.as_str(),
        "seq": session.seq, "metadataVersion": session.metadata_version, "agentStateVersion": session.agent_state_version,
    });
    if let Err(e) = happy_client::daemon_control::notify_session_started(
        cfg,
        &session.id,
        &serde_json::to_value(&metadata).unwrap(),
        Some(&enc),
    )
    .await
    {
        crate::debug!("[START] Failed to report to daemon (may not be running): {e}");
    }
    let (client, events) = SessionClient::connect(api.clone(), session);
    agent_runtime::rpc_common::register(
        client.rpc(),
        Some(cwd.clone()),
        Some(lib_dir.join("tools").join("unpacked")),
    );
    Ok(BootstrapWith {
        boot: Bootstrap {
            api,
            client,
            events,
            metadata,
            machine_id,
            cwd,
            lib_dir,
        },
        extra,
    })
}

type MetaFn = Box<dyn Fn(Metadata) -> Metadata + Send + Sync>;

/// Applies `updateMetadata` handlers in call order (TS calls are synchronous).
#[derive(Clone)]
pub struct MetadataUpdater {
    tx: mpsc::UnboundedSender<(MetaFn, Option<oneshot::Sender<()>>)>,
}

impl MetadataUpdater {
    pub fn new(client: SessionClient) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<(MetaFn, Option<oneshot::Sender<()>>)>();
        tokio::spawn(async move {
            while let Some((f, done)) = rx.recv().await {
                // A CAS retry re-runs the handler on the newer server copy.
                client.update_metadata(&f).await;
                if let Some(d) = done {
                    let _ = d.send(());
                }
            }
        });
        Self { tx }
    }

    pub fn update(&self, f: impl Fn(Metadata) -> Metadata + Send + Sync + 'static) {
        let _ = self.tx.send((Box::new(f), None));
    }

    pub async fn update_and_wait(&self, f: impl Fn(Metadata) -> Metadata + Send + Sync + 'static) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send((Box::new(f), Some(tx))).is_ok() {
            let _ = rx.await;
        }
    }
}

/// `startHappyServer(session)`: the `change_title` MCP server; titles become summary metadata.
pub async fn start_happy_server(client: &SessionClient) -> Result<HappyMcpServer, RunError> {
    let sender = Arc::new(ClaudeSender::new(client.clone()));
    HappyMcpServer::start(move |title| {
        sender.send(&json!({"type": "summary", "summary": title, "leafUuid": uuid::Uuid::new_v4().to_string()}));
        Ok(())
    })
    .await
    .map_err(|e| RunError::Api(e.to_string()))
}

/// The `happy` MCP server entry for `session/new`.
pub fn happy_mcp_spec(url: &str, bridge: Option<&Vec<String>>) -> McpServerSpec {
    match bridge.filter(|b| !b.is_empty()) {
        Some(b) => McpServerSpec::Stdio {
            name: "happy".into(),
            config: McpServerConfig {
                command: b[0].clone(),
                args: b[1..]
                    .iter()
                    .cloned()
                    .chain(["--url".to_owned(), url.to_owned()])
                    .collect(),
                env: vec![],
            },
        },
        None => McpServerSpec::PreferHttp {
            name: "happy".into(),
            url: url.to_owned(),
            fallback: None,
        },
    }
}

/// SIGINT / SIGTERM.
pub async fn termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return std::future::pending().await;
        };
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

// ---------------------------------------------------------------- console log helpers (runAcp.ts)

pub const ACP_EVENT_PREVIEW_CHARS: usize = 240;
pub const ACP_RAW_PREVIEW_CHARS: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Muted,
    Error,
    Incoming,
    Outgoing,
    Tool,
}

fn color(kind: LogKind) -> &'static str {
    match kind {
        LogKind::Muted => "\u{1b}[90m",
        LogKind::Error => "\u{1b}[31m",
        LogKind::Incoming => "\u{1b}[32m",
        LogKind::Outgoing => "\u{1b}[34m",
        LogKind::Tool => "\u{1b}[38;5;208m",
    }
}

fn should_color() -> bool {
    match std::env::var("FORCE_COLOR") {
        Ok(v) if v == "0" => false,
        Ok(_) => true,
        Err(_) => {
            std::io::IsTerminal::is_terminal(&std::io::stdout())
                || std::io::IsTerminal::is_terminal(&std::io::stderr())
        }
    }
}

/// `logAcp(kind, message)` (stdout, `[HH:MM] ...`).
pub fn log_acp(kind: LogKind, message: &str) {
    let line = format!("[{}] {message}", chrono::Local::now().format("%H:%M"));
    if should_color() {
        println!("{}{line}\u{1b}[0m", color(kind));
    } else {
        println!("{line}");
    }
}

/// `toSingleLine`.
pub fn to_single_line(text: &str) -> String {
    let mut out = String::new();
    let mut ws = false;
    for c in session_mappers::js::trim(text).chars() {
        if session_mappers::js::is_js_whitespace(c) {
            if !ws {
                out.push(' ');
            }
            ws = true;
        } else {
            out.push(c);
            ws = false;
        }
    }
    out
}

/// `truncateForConsole`.
pub fn truncate_for_console(text: &str, limit: usize) -> String {
    if session_mappers::js::utf16_len(text) <= limit {
        return text.to_owned();
    }
    format!("{}...", session_mappers::js::utf16_prefix(text, limit))
}

/// `formatUnknownForConsole`.
pub fn format_unknown(value: &serde_json::Value, limit: usize) -> String {
    let s = match value {
        serde_json::Value::String(s) => s.clone(),
        v => serde_json::to_string(v).unwrap_or_default(),
    };
    truncate_for_console(&to_single_line(&s), limit)
}

/// `formatTextForConsole`.
pub fn format_text(text: &str) -> String {
    serde_json::to_string(&truncate_for_console(
        &to_single_line(text),
        ACP_EVENT_PREVIEW_CHARS,
    ))
    .unwrap()
}

/// `formatOptionalDetail`.
pub fn format_optional_detail(text: Option<&str>, limit: usize) -> String {
    match text.filter(|t| !t.is_empty()) {
        Some(t) => format!(" - {}", truncate_for_console(&to_single_line(t), limit)),
        None => String::new(),
    }
}
