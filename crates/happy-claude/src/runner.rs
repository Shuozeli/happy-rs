//! `claude/runClaude.ts` (remote mode): bootstrap a Happy session and serve it with Claude.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agent_runtime::commands::{parse, SpecialCommand};
use agent_runtime::permission_mode::{apply_sandbox_policy, resolve_initial, resolve_remote};
use agent_runtime::queue::{Attachment, MessageQueue};
use claude_agent::{Effort, McpServerConfig};
use happy_client::config::{detect_cli_availability, hostname, platform};
use happy_client::session::{session_from_resume, SessionClientEvent};
use happy_client::{ApiClient, Config, SessionClient};
use happy_protocol::state::{MachineMetadata, Metadata, PermissionMode};
use happy_protocol::Nullable;
use serde_json::json;
use tokio::sync::mpsc;

use crate::happy_mcp::{HappyMcpServer, TOOL_NAMES};
use crate::hook_server::{cleanup_settings_file, generate_settings_file, HookServer};
use crate::launcher::{claude_remote_launcher, LauncherExit};
use crate::mode::{parse_effort, EnhancedMode};
use crate::sender::ClaudeSender;
use crate::session::{ClaudeSession, ClaudeSessionOptions, RunMode};

pub const DEFAULT_PERMISSION_MODE: PermissionMode = PermissionMode::Yolo;
pub const DEFAULT_MODEL: &str = "opus";
pub const DEFAULT_EFFORT: Effort = Effort::Medium;

#[derive(Debug, Clone, Default)]
pub struct StartOptions {
    pub model: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    pub effort: Option<Effort>,
    pub started_by_daemon: bool,
    pub claude_env_vars: BTreeMap<String, String>,
    pub claude_args: Vec<String>,
    pub no_sandbox: bool,
    pub working_directory: Option<PathBuf>,
    /// Command prefix for Claude's SessionStart hook (`"<exe>" hook-forward`).
    pub hook_forwarder: String,
    pub claude_path: Option<PathBuf>,
    pub lib_dir: Option<PathBuf>,
    /// `--happy-starting-mode local` (terminal sessions; TS default when not started by daemon).
    pub start_local: bool,
}

#[derive(Debug)]
pub enum RunError {
    NotAuthenticated,
    Api(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::NotAuthenticated => f.write_str("Not authenticated: run `happy auth login` first"),
            RunError::Api(e) => f.write_str(e),
        }
    }
}

/// Mode state that user-message `meta` mutates (runClaude `current*`).
struct ModeState {
    permission: PermissionMode,
    initial_permission: PermissionMode,
    model: Option<String>,
    fallback_model: Option<String>,
    custom_system_prompt: Option<String>,
    append_system_prompt: Option<String>,
    allowed_tools: Option<Vec<String>>,
    disallowed_tools: Option<Vec<String>>,
    effort: Option<Effort>,
}

impl ModeState {
    fn current(&self) -> EnhancedMode {
        EnhancedMode {
            permission_mode: self.permission,
            model: self.model.clone(),
            fallback_model: self.fallback_model.clone(),
            custom_system_prompt: self.custom_system_prompt.clone(),
            append_system_prompt: self.append_system_prompt.clone(),
            allowed_tools: self.allowed_tools.clone(),
            disallowed_tools: self.disallowed_tools.clone(),
            effort: self.effort,
        }
    }

    /// `resetCurrentModeDefaults` (on abort): model and effort survive.
    fn reset(&mut self) {
        self.permission = self.initial_permission;
        self.fallback_model = None;
        self.custom_system_prompt = None;
        self.append_system_prompt = None;
        self.allowed_tools = None;
        self.disallowed_tools = None;
    }
}

fn nul_str(n: &Nullable<String>, cur: &mut Option<String>) {
    match n {
        Nullable::Absent => {}
        Nullable::Null => *cur = None,
        Nullable::Value(v) => *cur = if v.is_empty() { None } else { Some(v.clone()) },
    }
}

fn nul_vec(n: &Nullable<Vec<String>>, cur: &mut Option<Vec<String>>) {
    match n {
        Nullable::Absent => {}
        Nullable::Null => *cur = None,
        Nullable::Value(v) => *cur = Some(v.clone()),
    }
}

/// Runs the session until killed / archived / signalled. Returns the process exit code.
pub async fn run_claude(cfg: Config, opts: StartOptions) -> Result<i32, RunError> {
    let creds = happy_client::persistence::read_credentials(&cfg).ok_or(RunError::NotAuthenticated)?;
    let api = ApiClient::new(cfg.clone(), creds);
    let settings = happy_client::persistence::read_settings(&cfg);
    let machine_id = match settings.machine_id.clone() {
        Some(m) => m,
        None => happy_client::api::ensure_machine_id(&cfg, false).await.map_err(|e| RunError::Api(e.to_string()))?,
    };
    let cwd = opts.working_directory.clone().unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let sandbox = if opts.no_sandbox { None } else { settings.sandbox_config.clone() };
    let sandbox_enabled = sandbox.as_ref().is_some_and(|s| s["enabled"] == true);
    let initial_permission = apply_sandbox_policy(resolve_initial(Some(opts.permission_mode.unwrap_or(DEFAULT_PERMISSION_MODE)), &opts.claude_args), sandbox_enabled).unwrap_or(PermissionMode::Default);
    let dangerously_skip = matches!(initial_permission, PermissionMode::BypassPermissions | PermissionMode::Yolo) || sandbox_enabled || opts.claude_args.iter().any(|a| a == "--dangerously-skip-permissions");
    let home = happy_client::config::home_dir();
    let lib_dir = opts.lib_dir.clone().unwrap_or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_default());

    let host_suffix = if std::env::var("HAPPY_VARIANT").as_deref() == Ok("dev") { "-dev" } else { "" };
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
    let _ = api.get_or_create_machine(&machine_id, &machine_md, None).await;

    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let mut metadata = Metadata {
        path: cwd.display().to_string(),
        host: hostname(),
        version: Some(cfg.cli_version.clone()),
        os: Some(platform().into()),
        machine_id: Some(machine_id.clone()),
        home_dir: home.display().to_string(),
        happy_home_dir: cfg.home_dir.display().to_string(),
        happy_lib_dir: lib_dir.display().to_string(),
        happy_tools_dir: lib_dir.join("tools").join("unpacked").display().to_string(),
        started_from_daemon: Some(opts.started_by_daemon),
        host_pid: Some(std::process::id()),
        started_by: Some(if opts.started_by_daemon { "daemon" } else { "terminal" }.into()),
        lifecycle_state: Some("running".into()),
        lifecycle_state_since: Some(happy_protocol::session::now_ms()),
        flavor: Some("claude".into()),
        sandbox: if sandbox_enabled { Nullable::Value(sandbox.clone().unwrap()) } else { Nullable::Null },
        dangerously_skip_permissions: Nullable::Value(dangerously_skip),
        parent_session_id: env("HAPPY_FORKED_FROM_SESSION_ID"),
        forked_from_message_id: env("HAPPY_FORKED_FROM_MESSAGE_ID"),
        is_side_chat: (env("HAPPY_SIDE_CHAT").as_deref() == Some("1")).then_some(true),
        ..Default::default()
    };

    // Session: reconnect-in-place or create (offline -> retry until the server is back).
    let reconnect_id = env("HAPPY_RECONNECT_SESSION_ID");
    let session = match (&reconnect_id, env("HAPPY_RECONNECT_ENCRYPTION_KEY"), env("HAPPY_RECONNECT_ENCRYPTION_VARIANT")) {
        (Some(id), Some(k), Some(v)) => {
            let mv = env("HAPPY_RECONNECT_METADATA_VERSION").and_then(|v| v.parse().ok()).unwrap_or(0);
            let av = env("HAPPY_RECONNECT_AGENT_STATE_VERSION").and_then(|v| v.parse().ok()).unwrap_or(0);
            let mut s = session_from_resume(id, &k, &v, metadata.clone(), mv, av).ok_or_else(|| RunError::Api("bad HAPPY_RECONNECT_ENCRYPTION_KEY".into()))?;
            s.seq = env("HAPPY_RECONNECT_SEQ").and_then(|v| v.parse().ok()).unwrap_or(0);
            s
        }
        _ => match api.get_or_create_session(&uuid::Uuid::new_v4().to_string(), &metadata, None).await {
            Ok(Some(s)) => s,
            // Offline at start: a terminal session runs claude locally and syncs once the
            // server is back (TS startOfflineReconnection); remote sessions keep retrying.
            Ok(None) if opts.start_local => return Ok(run_offline(api, metadata, cwd, &opts, sandbox.clone()).await),
            Ok(None) => loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                match api.get_or_create_session(&uuid::Uuid::new_v4().to_string(), &metadata, None).await {
                    Ok(Some(s)) => break s,
                    Ok(None) => continue,
                    Err(e) => return Err(RunError::Api(e.to_string())),
                }
            },
            Err(e) => return Err(RunError::Api(e.to_string())),
        },
    };
    metadata = session.metadata.clone();

    let enc = json!({
        "encryptionKey": happy_protocol::b64::encode(&session.key.key),
        "encryptionVariant": session.key.variant.as_str(),
        "seq": session.seq, "metadataVersion": session.metadata_version, "agentStateVersion": session.agent_state_version,
    });
    let _ = happy_client::daemon_control::notify_session_started(&cfg, &session.id, &serde_json::to_value(&metadata).unwrap(), Some(&enc)).await;

    let reconnect_seq = session.seq;
    let (client, mut events) = SessionClient::connect(api.clone(), session);
    if reconnect_id.is_some() {
        client.set_last_seq(reconnect_seq);
        client.suppress_next_archive_signal();
        client.skip_existing_messages();
        let c = client.clone();
        tokio::spawn(async move {
            c.update_metadata(|mut m| {
                m.lifecycle_state = Some("running".into());
                m.archived_by = None;
                m
            })
            .await
        });
    }
    agent_runtime::rpc_common::register(client.rpc(), Some(cwd.clone()), Some(lib_dir.join("tools").join("unpacked")));

    let sender = Arc::new(ClaudeSender::new(client.clone()));
    // Fork backfill: stream the source transcript through the mapper.
    let fork_id = env("HAPPY_FORK_CLAUDE_SESSION_ID");
    if reconnect_id.is_none() {
        if let Some(fid) = &fork_id {
            if env("HAPPY_SIDE_CHAT").as_deref() != Some("1") {
                let mut t = happy_transcript_shim::open(&crate::util::project_path(&cwd).join(format!("{fid}.jsonl")));
                while let Some(v) = t.next() {
                    sender.send(&v);
                }
            }
            let (c, fid) = (client.clone(), fid.clone());
            tokio::spawn(async move {
                c.update_metadata(move |mut m| {
                    m.claude_session_id = Some(fid.clone());
                    m
                })
                .await
            });
        }
    }

    let happy_mcp = {
        let s = sender.clone();
        HappyMcpServer::start(move |title| {
            s.send(&json!({"type": "summary", "summary": title, "leafUuid": uuid::Uuid::new_v4().to_string()}));
            Ok(())
        })
        .await
        .map_err(|e| RunError::Api(e.to_string()))?
    };
    let current: Arc<Mutex<Option<Arc<ClaudeSession>>>> = Default::default();
    let (scanner, mut scanner_rx) = crate::scanner::SessionScanner::start(fork_id.clone().or(metadata.claude_session_id.clone()), &cwd, std::time::Duration::from_secs(60));
    let hook_server = {
        let cur = current.clone();
        let scanner = scanner.clone();
        HookServer::start(move |sid, _| {
            scanner.on_new_session(&sid, true);
            if let Some(s) = cur.lock().unwrap().clone() {
                if s.session_id().as_deref() != Some(sid.as_str()) {
                    s.on_session_found(sid);
                }
            }
        })
        .await
        .map_err(|e| RunError::Api(e.to_string()))?
    };
    let hook_settings = generate_settings_file(&cfg.home_dir, hook_server.port, &opts.hook_forwarder).ok();
    let start_local = opts.start_local;
    {
        let c = client.clone();
        tokio::spawn(async move {
            c.update_agent_state(move |mut st| {
                st.controlled_by_user = Nullable::Value(start_local);
                st
            })
            .await
        });
    }

    let mode = Arc::new(Mutex::new(ModeState {
        permission: initial_permission,
        initial_permission,
        model: opts.model.clone().or_else(|| Some(DEFAULT_MODEL.into())),
        fallback_model: None,
        custom_system_prompt: None,
        append_system_prompt: None,
        allowed_tools: None,
        disallowed_tools: None,
        effort: opts.effort.or(Some(DEFAULT_EFFORT)),
    }));
    let queue: MessageQueue<EnhancedMode> = MessageQueue::new(|m: &EnhancedMode| m.hash());

    // Cleanup / exit plumbing.
    let (exit_tx, mut exit_rx) = mpsc::unbounded_channel::<bool>(); // bool = archive
    {
        let tx = exit_tx.clone();
        client.rpc().register("killSession", move |_| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(true);
                Ok(json!({"success": true, "message": "Killing happy-cli process"}))
            }
        });
    }
    {
        let tx = exit_tx.clone();
        tokio::spawn(async move {
            #[cfg(unix)]
            {
                use tokio::signal::unix::{signal, SignalKind};
                let (mut term, mut int) = (signal(SignalKind::terminate()).unwrap(), signal(SignalKind::interrupt()).unwrap());
                tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            let _ = tx.send(false);
        });
    }

    // Prompts the app sent recently: the transcript echo of these must not be re-forwarded.
    let app_prompts: Arc<Mutex<std::collections::VecDeque<(String, std::time::Instant)>>> = Default::default();
    // Goal status + pending goal action.
    type GoalWaiter = (crate::goal::GoalCommand, tokio::sync::oneshot::Sender<()>);
    let latest_goal: Arc<Mutex<Option<happy_protocol::state::AgentGoalStatus>>> = Default::default();
    let pending_goal: Arc<Mutex<Option<GoalWaiter>>> = Default::default();
    {
        let (client, sender, app_prompts, latest_goal, pending_goal) = (client.clone(), sender.clone(), app_prompts.clone(), latest_goal.clone(), pending_goal.clone());
        tokio::spawn(async move {
            let mut seen_revisions = std::collections::HashSet::new();
            while let Some(ev) = scanner_rx.recv().await {
                match ev {
                    crate::scanner::ScannerEvent::Message(raw) => {
                        // remoteScanner: forward prompts typed into a parallel claude terminal.
                        let Some(text) = raw["message"]["content"].as_str() else { continue };
                        if raw["type"] != "user" || raw["isSidechain"] == true || text.trim().is_empty() {
                            continue;
                        }
                        let consumed = {
                            let mut q = app_prompts.lock().unwrap();
                            q.retain(|(_, at)| at.elapsed() < std::time::Duration::from_secs(300));
                            match q.iter().position(|(t, _)| t == text) {
                                Some(i) => {
                                    q.remove(i);
                                    true
                                }
                                None => false,
                            }
                        };
                        if !consumed {
                            sender.send(&raw);
                        }
                    }
                    crate::scanner::ScannerEvent::Goal(g) => {
                        if !seen_revisions.insert(g.uuid.clone()) {
                            continue;
                        }
                        let md = client.metadata();
                        let supported = md.slash_commands.as_ref().is_some_and(|c| c.iter().any(|c| c == "goal" || c == "/goal"));
                        let caps = crate::goal::capabilities(supported, true);
                        let Some(status) = crate::goal::to_agent_status(&g, md.claude_session_id.as_deref(), caps) else { continue };
                        *latest_goal.lock().unwrap() = Some(status.clone());
                        // settlePendingClaudeGoalAction
                        let mut p = pending_goal.lock().unwrap();
                        let settled = match p.as_ref() {
                            Some((crate::goal::GoalCommand::Clear, _)) => status.status == "inactive",
                            Some((crate::goal::GoalCommand::Set(obj), _)) => status.status == "active" && status.text.as_deref().map(str::trim) == Some(obj.trim()),
                            None => false,
                        };
                        if settled {
                            if let Some((_, tx)) = p.take() {
                                let _ = tx.send(());
                            }
                        }
                        drop(p);
                        let c = client.clone();
                        tokio::spawn(async move {
                            c.update_agent_state(move |mut st| {
                                st.agent_goal_status = Some(status.clone());
                                st
                            })
                            .await
                        });
                    }
                }
            }
        });
    }
    // Inbound events: user messages, file attachments, archive.
    {
        let (client, queue, mode, sender, tx, app_prompts) = (client.clone(), queue.clone(), mode.clone(), sender.clone(), exit_tx.clone(), app_prompts.clone());
        let downloads: Arc<Mutex<Vec<tokio::task::JoinHandle<Option<Attachment>>>>> = Default::default();
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                match ev {
                    SessionClientEvent::Archived => {
                        let _ = tx.send(true);
                    }
                    SessionClientEvent::File(f) => {
                        if let happy_protocol::session::SessionEvent::File { reference, name, mime_type, .. } = f.ev {
                            let c = client.clone();
                            downloads.lock().unwrap().push(tokio::spawn(async move {
                                let data = c.download_attachment(&reference).await.ok().flatten()?;
                                Some(Attachment { data, mime_type: mime_type.unwrap_or_else(|| "image/jpeg".into()), name })
                            }));
                        }
                    }
                    SessionClientEvent::UserMessage(m) => {
                        let pending: Vec<_> = downloads.lock().unwrap().drain(..).collect();
                        let mut attachments = Vec::new();
                        for d in pending {
                            if let Ok(Some(a)) = d.await {
                                attachments.push(a);
                            }
                        }
                        let text = m.content.text.clone();
                        app_prompts.lock().unwrap().push_back((text.clone(), std::time::Instant::now()));
                        let current_mode = {
                            let mut st = mode.lock().unwrap();
                            if let Some(meta) = &m.meta {
                                if let Some(pm) = meta.permission_mode.as_deref().and_then(PermissionMode::parse) {
                                    st.permission = resolve_remote(Some(st.permission), Some(pm), sandbox_enabled).unwrap_or(st.permission);
                                }
                                nul_str(&meta.model, &mut st.model);
                                nul_str(&meta.custom_system_prompt, &mut st.custom_system_prompt);
                                nul_str(&meta.fallback_model, &mut st.fallback_model);
                                nul_str(&meta.append_system_prompt, &mut st.append_system_prompt);
                                nul_vec(&meta.allowed_tools, &mut st.allowed_tools);
                                nul_vec(&meta.disallowed_tools, &mut st.disallowed_tools);
                                match &meta.effort {
                                    Nullable::Null => st.effort = None,
                                    Nullable::Value(e) => {
                                        if let Some(e) = parse_effort(e) {
                                            st.effort = Some(e)
                                        }
                                    }
                                    Nullable::Absent => {}
                                }
                            }
                            st.current()
                        };
                        match parse(&text) {
                            Some(SpecialCommand::Compact(orig)) => {
                                let _ = queue.push_isolate_and_clear(orig, current_mode, attachments);
                            }
                            Some(SpecialCommand::Clear) => {
                                let _ = queue.push_isolate_and_clear(text, current_mode, attachments);
                            }
                            Some(cmd @ (SpecialCommand::Mcp | SpecialCommand::Skills)) => {
                                let md = client.metadata();
                                let response = if cmd == SpecialCommand::Mcp {
                                    match md.mcp_servers.filter(|s| !s.is_empty()) {
                                        Some(s) => format!("**MCP Servers**\n\n{}", s.iter().map(|s| format!("- **{}** — {}", s.name, s.status)).collect::<Vec<_>>().join("\n")),
                                        None => "No MCP servers configured. Session may still be initializing — try again after sending a message.".into(),
                                    }
                                } else {
                                    match md.skills.or(md.slash_commands).filter(|s| !s.is_empty()) {
                                        Some(s) => format!("**Available Skills**\n\n{}", s.iter().map(|s| format!("- /{s}")).collect::<Vec<_>>().join("\n")),
                                        None => "No skills available. Session may still be initializing — try again after sending a message.".into(),
                                    }
                                };
                                sender.send(&json!({
                                    "type": "assistant", "uuid": uuid::Uuid::new_v4().to_string(), "parentUuid": null, "isSidechain": false,
                                    "sessionId": "unknown", "timestamp": session_mappers::js::iso_timestamp_now(),
                                    "message": {"role": "assistant", "model": "system", "content": [{"type": "text", "text": response}]},
                                }));
                            }
                            None => {
                                let _ = queue.push_with_attachments(text, current_mode, attachments);
                            }
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    let mut mcp = BTreeMap::new();
    mcp.insert("happy".to_string(), McpServerConfig::Http { url: happy_mcp.url.clone(), headers: Default::default() });
    let claude_session = ClaudeSession::new(ClaudeSessionOptions {
        path: cwd.clone(),
        api: api.clone(),
        client: client.clone(),
        queue: queue.clone(),
        session_id: fork_id.clone(),
        claude_env_vars: opts.claude_env_vars.clone(),
        claude_args: opts.claude_args.clone(),
        mcp_servers: mcp,
        allowed_tools: TOOL_NAMES.iter().map(|t| format!("mcp__happy__{t}")).collect(),
        hook_settings_path: hook_settings.clone(),
        claude_path: opts.claude_path.clone(),
        mode: if opts.start_local { RunMode::Local } else { RunMode::Remote },
        sandbox: sandbox.clone(),
    });
    {
        let m = mode.clone();
        claude_session.set_on_abort(move || m.lock().unwrap().reset());
    }
    *current.lock().unwrap() = Some(claude_session.clone());
    {
        let (latest_goal, pending_goal, queue, mode, cs) = (latest_goal.clone(), pending_goal.clone(), queue.clone(), mode.clone(), claude_session.clone());
        client.rpc().register("goal-action", move |params| {
            let (latest_goal, pending_goal, queue, mode, cs) = (latest_goal.clone(), pending_goal.clone(), queue.clone(), mode.clone(), cs.clone());
            async move {
                let cmd = crate::goal::parse_action(&params).ok_or("Unsupported Claude goal action")?;
                if pending_goal.lock().unwrap().is_some() {
                    return Err("Claude goal action already in progress".into());
                }
                let latest = latest_goal.lock().unwrap().clone().filter(|g| g.status == "active").ok_or("No active Claude goal")?;
                let caps = latest.capabilities.clone().unwrap_or(serde_json::Value::Null);
                match &cmd {
                    crate::goal::GoalCommand::Clear if caps["clear"] != true => return Err("Claude clear goal action is not supported".into()),
                    crate::goal::GoalCommand::Set(_) if caps["edit"] != true => return Err("Claude edit goal action is not supported".into()),
                    _ => {}
                }
                if cs.thinking() {
                    return Err("Claude goal action is not ready while Claude is thinking".into());
                }
                if !queue.is_empty() {
                    return Err("Claude message queue is busy".into());
                }
                let slash = match &cmd {
                    crate::goal::GoalCommand::Clear => "/goal clear".to_owned(),
                    crate::goal::GoalCommand::Set(o) => format!("/goal {o}"),
                };
                let (tx, rx) = tokio::sync::oneshot::channel();
                *pending_goal.lock().unwrap() = Some((cmd, tx));
                let m = mode.lock().unwrap().current();
                if let Err(e) = queue.push_isolated(slash, m, vec![]) {
                    pending_goal.lock().unwrap().take();
                    return Err(format!("{e:?}"));
                }
                match tokio::time::timeout(std::time::Duration::from_secs(30), rx).await {
                    Ok(Ok(())) => Ok(json!({"ok": true})),
                    _ => {
                        pending_goal.lock().unwrap().take();
                        Err("Timed out waiting for Claude goal confirmation".into())
                    }
                }
            }
        });
    }

    let hook_server = Arc::new(hook_server);
    let launcher = {
        let (s, sender, hooks, client) = (claude_session.clone(), sender.clone(), hook_server.clone(), client.clone());
        let mut local = opts.start_local;
        tokio::spawn(async move {
            // claude/loop.ts: alternate local <-> remote; each switch is announced to the app.
            let switched = |mode: RunMode| {
                s.set_mode(mode);
                client.send_session_event(happy_protocol::messages::LegacyEvent::Switch { mode: mode.as_str().into() });
                let c = client.clone();
                tokio::spawn(async move {
                    c.update_agent_state(move |mut st| {
                        st.controlled_by_user = Nullable::Value(mode == RunMode::Local);
                        st
                    })
                    .await
                });
            };
            loop {
                if local {
                    match crate::local_launcher::claude_local_launcher(s.clone(), sender.clone(), Some(&hooks)).await {
                        crate::local_launcher::LocalResult::Switch => {
                            local = false;
                            switched(RunMode::Remote);
                        }
                        crate::local_launcher::LocalResult::Exit(_) => return,
                    }
                } else {
                    match claude_remote_launcher(s.clone()).await {
                        LauncherExit::Exit => return,
                        // Without a terminal there is nowhere to switch to: stay remote.
                        LauncherExit::Switch if !std::io::IsTerminal::is_terminal(&std::io::stdin()) => {}
                        LauncherExit::Switch => {
                            local = true;
                            switched(RunMode::Local);
                        }
                    }
                }
            }
        })
    };
    let archive = tokio::select! {
        a = exit_rx.recv() => a.unwrap_or(false),
        _ = launcher => false,
    };

    // cleanup()
    if archive {
        client
            .update_metadata(|mut m| {
                m.lifecycle_state = Some("archived".into());
                m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
                m.archived_by = Some("cli".into());
                m.archive_reason = Some("User terminated".into());
                m
            })
            .await;
    }
    claude_session.cleanup();
    client.send_session_death();
    let _ = api.archive_session(client.id()).await;
    client.flush().await;
    client.close().await;
    scanner.stop();
    happy_mcp.stop();
    hook_server.stop();
    if let Some(p) = hook_settings {
        cleanup_settings_file(&p);
    }
    Ok(0)
}

/// Streams a transcript's existing lines (bounded memory) for fork backfill.
mod happy_transcript_shim {
    use std::io::BufRead;

    pub struct Lines(Option<std::io::Lines<std::io::BufReader<std::fs::File>>>);

    pub fn open(p: &std::path::Path) -> Lines {
        Lines(std::fs::File::open(p).ok().map(|f| std::io::BufReader::new(f).lines()))
    }

    impl Lines {
        pub fn next(&mut self) -> Option<serde_json::Value> {
            loop {
                let line = self.0.as_mut()?.next()?.ok()?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                    if matches!(v["type"].as_str(), Some("user" | "assistant" | "summary" | "system")) {
                        return Some(v);
                    }
                }
            }
        }
    }
}


/// `exponentialBackoffDelay(count, 5000, 60000, 10)`.
fn reconnect_delay(count: u32) -> std::time::Duration {
    happy_client::sync::backoff_delay(count, std::time::Duration::from_secs(5), std::time::Duration::from_secs(60), 10)
}

/// Offline start (runClaude `!response` branch): claude runs locally right away; a background
/// task health-checks the server and, once it answers, creates the session and streams the
/// offline transcript to it through the scanner.
async fn run_offline(api: ApiClient, metadata: Metadata, cwd: PathBuf, opts: &StartOptions, sandbox: Option<serde_json::Value>) -> i32 {
    eprintln!("⚠️  Happy server unreachable: running Claude locally; the session will sync when the connection is back.");
    let offline_sid: Arc<Mutex<Option<String>>> = Default::default();
    let synced: Arc<Mutex<Option<(SessionClient, crate::scanner::SessionScanner)>>> = Default::default();
    let reconnect = {
        let (api, md, cwd, offline_sid, synced) = (api.clone(), metadata.clone(), cwd.clone(), offline_sid.clone(), synced.clone());
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            let mut failures = 0;
            loop {
                let health = api.http.get(format!("{}/v1/sessions", api.cfg.server_url)).header("X-Happy-Client", api.cfg.client_header("cli-daemon")).timeout(std::time::Duration::from_secs(5)).send().await;
                // TS health check: any status < 500 means "server is up" (401 included: the
                // check is unauthenticated). Only an auth failure of the real call stops retrying.
                match health {
                    Ok(r) if r.status().as_u16() < 500 => match api.get_or_create_session(&uuid::Uuid::new_v4().to_string(), &md, None).await {
                        Err(happy_client::ApiError::Status { status: 401, .. }) => {
                            eprintln!("❌ Authentication failed. Please re-authenticate with `happy-rs auth`.");
                            return;
                        }
                        Ok(Some(s)) => {
                            let (client, _events) = SessionClient::connect(api.clone(), s);
                            let sender = Arc::new(ClaudeSender::new(client.clone()));
                            let (scanner, mut rx) = crate::scanner::SessionScanner::start(None, &cwd, std::time::Duration::from_secs(60));
                            if let Some(id) = offline_sid.lock().unwrap().clone() {
                                scanner.on_new_session(&id, false);
                            }
                            let (c, snd) = (client.clone(), sender.clone());
                            tokio::spawn(async move {
                                let _keep = _events;
                                while let Some(ev) = rx.recv().await {
                                    if let crate::scanner::ScannerEvent::Message(m) = ev {
                                        crate::local_launcher::send_local_transcript_line(&c, &snd, &m).await;
                                    }
                                }
                            });
                            *synced.lock().unwrap() = Some((client, scanner));
                            eprintln!("✅ Reconnected! Session syncing in background.");
                            return;
                        }
                        _ => {}
                    },
                    _ => {}
                }
                failures += 1;
                tokio::time::sleep(reconnect_delay(failures)).await;
            }
        })
    };
    let found = {
        let (offline_sid, synced) = (offline_sid.clone(), synced.clone());
        move |sid: String| {
            *offline_sid.lock().unwrap() = Some(sid.clone());
            if let Some((_, sc)) = synced.lock().unwrap().as_ref() {
                sc.on_new_session(&sid, false);
            }
        }
    };
    let no_mcp = BTreeMap::new();
    let res = crate::local::claude_local(crate::local::LocalOptions {
        path: &cwd,
        session_id: None,
        mcp_servers: &no_mcp,
        claude_env_vars: &opts.claude_env_vars,
        claude_args: opts.claude_args.clone(),
        allowed_tools: &[],
        hook_settings_path: None,
        claude_path: opts.claude_path.clone(),
        abort: tokio_util::sync::CancellationToken::new(),
        sandbox: sandbox.as_ref(),
        on_session_found: &found,
    })
    .await;
    reconnect.abort();
    let synced = synced.lock().unwrap().take();
    if let Some((client, scanner)) = synced {
        scanner.stop();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        client.flush().await;
        client.close().await;
    }
    match res {
        Ok(_) => 0,
        Err(crate::local::LocalError::ExitCode(c)) => c,
        Err(_) => 1,
    }
}
