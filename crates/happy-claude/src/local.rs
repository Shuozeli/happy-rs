//! `claude/claudeLocal.ts`: run claude attached to the terminal (inherited stdio).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use claude_agent::McpServerConfig;
use tokio_util::sync::CancellationToken;

use crate::util::{claude_check_session, ensure_local_proxy_bypass, project_path, system_prompt};

#[derive(Debug)]
pub enum LocalError {
    /// Non-zero exit.
    ExitCode(i32),
    Other(String),
}

pub struct LocalOptions<'a> {
    pub path: &'a Path,
    pub session_id: Option<String>,
    pub mcp_servers: &'a BTreeMap<String, McpServerConfig>,
    pub claude_env_vars: &'a BTreeMap<String, String>,
    pub claude_args: Vec<String>,
    pub allowed_tools: &'a [String],
    pub hook_settings_path: Option<&'a Path>,
    pub claude_path: Option<PathBuf>,
    pub abort: CancellationToken,
    /// `settings.sandboxConfig` (applied when `enabled`).
    pub sandbox: Option<&'a serde_json::Value>,
    pub on_session_found: &'a (dyn Fn(String) + Send + Sync),
}

/// `claudeFindLastSession`: newest valid uuid-named transcript in the project dir.
pub fn find_last_session(working_dir: &Path) -> Option<String> {
    let dir = project_path(working_dir);
    let mut best: Option<(std::time::SystemTime, String)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".jsonl") else { continue };
        let is_uuid = id.len() == 36 && id.split('-').map(str::len).collect::<Vec<_>>() == [8, 4, 4, 4, 12] && id.chars().all(|c| c == '-' || c.is_ascii_hexdigit());
        if !is_uuid || !claude_check_session(id, working_dir) {
            continue;
        }
        let m = e.metadata().ok()?.modified().ok()?;
        if best.as_ref().is_none_or(|(t, _)| m > *t) {
            best = Some((m, id.to_owned()));
        }
    }
    best.map(|(_, id)| id)
}

fn take_flag(args: &mut Vec<String>, flags: &[&str], with_value: bool) -> (bool, Option<String>) {
    for f in flags {
        if let Some(i) = args.iter().position(|a| a == f) {
            if with_value && args.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
                let v = args[i + 1].clone();
                args.drain(i..=i + 1);
                return (true, Some(v));
            }
            if !with_value {
                args.remove(i);
                return (true, None);
            }
            return (false, None);
        }
    }
    (false, None)
}

/// Runs claude in the foreground until it exits or `abort` fires (SIGTERM, then the result is
/// a clean return like TS). Returns the effective Claude session id when known.
pub async fn claude_local(mut o: LocalOptions<'_>) -> Result<Option<String>, LocalError> {
    let _ = std::fs::create_dir_all(project_path(o.path));
    let user_session_control = o.claude_args.iter().any(|a| a == "--continue" || a == "--resume");
    let mut start_from = o.session_id.clone();
    let (sid_found, explicit_sid) = take_flag(&mut o.claude_args, &["--session-id"], true);
    if sid_found && explicit_sid.is_some() {
        start_from = None;
    }
    if start_from.is_none() && explicit_sid.is_none() {
        let (found, v) = take_flag(&mut o.claude_args, &["--resume", "-r"], true);
        if found {
            start_from = v.or_else(|| find_last_session(o.path));
        }
    }
    if start_from.is_none() && explicit_sid.is_none() {
        let (found, _) = take_flag(&mut o.claude_args, &["--continue", "-c"], false);
        if found {
            start_from = find_last_session(o.path);
        }
    }
    let mut effective = start_from.clone();
    let mut new_sid = None;
    if o.hook_settings_path.is_none() {
        new_sid = if start_from.is_some() { None } else { Some(explicit_sid.clone().unwrap_or_else(|| uuid::Uuid::new_v4().to_string())) };
        effective = start_from.clone().or(new_sid.clone());
        (o.on_session_found)(effective.clone().unwrap());
    }
    let _ = user_session_control;

    let mut args: Vec<String> = Vec::new();
    if o.hook_settings_path.is_none() {
        let has_resume = o.claude_args.iter().any(|a| a == "--resume" || a == "-r");
        if let Some(s) = &start_from {
            args.extend(["--resume".into(), s.clone()]);
        } else if let (false, Some(n)) = (has_resume, &new_sid) {
            args.extend(["--session-id".into(), n.clone()]);
        }
    } else if let Some(s) = &start_from {
        args.extend(["--resume".into(), s.clone()]);
    }
    args.extend(["--append-system-prompt".into(), system_prompt()]);
    let external: serde_json::Map<String, serde_json::Value> = o
        .mcp_servers
        .iter()
        .filter_map(|(k, v)| match v {
            McpServerConfig::Http { url, .. } => Some((k.clone(), serde_json::json!({"type": "http", "url": url}))),
            McpServerConfig::Raw(r) => Some((k.clone(), r.clone())),
            _ => None,
        })
        .collect();
    if !external.is_empty() {
        args.extend(["--mcp-config".into(), serde_json::json!({"mcpServers": external}).to_string()]);
    }
    if !o.allowed_tools.is_empty() {
        args.extend(["--allowedTools".into(), o.allowed_tools.join(",")]);
    }
    args.extend(o.claude_args.iter().cloned());
    if let Some(p) = o.hook_settings_path {
        args.extend(["--settings".into(), p.display().to_string()]);
    }
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    env.extend(o.claude_env_vars.clone());
    env.insert("DISABLE_AUTOUPDATER".into(), "1".into());
    if !o.mcp_servers.is_empty() {
        ensure_local_proxy_bypass(&mut env);
    }
    let program = o.claude_path.clone().or_else(|| std::env::var_os("HAPPY_CLAUDE_PATH").map(PathBuf::from).filter(|p| p.exists())).unwrap_or_else(|| PathBuf::from("claude"));
    // Sandbox (TS claudeLocal): wrap the whole command with the sandbox runtime; on failure,
    // warn and continue unsandboxed.
    let mut _sandbox = None;
    let mut cmd = tokio::process::Command::new(&program);
    cmd.args(&args);
    if let Some(cfg) = o.sandbox.and_then(|v| serde_json::from_value::<agent_runtime::sandbox::SandboxConfig>(v.clone()).ok()).filter(|c| c.enabled) {
        let lib = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        match agent_runtime::sandbox::Sandbox::initialize(&cfg, o.path, lib.as_deref(), None) {
            Ok(sb) => {
                let mut full_args = args.clone();
                if !full_args.iter().any(|a| a == "--dangerously-skip-permissions") {
                    full_args.push("--dangerously-skip-permissions".into());
                }
                let full = std::iter::once(program.display().to_string()).chain(full_args).map(|a| agent_runtime::sandbox::shell_quote(&a)).collect::<Vec<_>>().join(" ");
                match sb.wrap_command(&full) {
                    Ok(w) => {
                        cmd = tokio::process::Command::new("/bin/sh");
                        cmd.arg("-c").arg(w);
                        _sandbox = Some(sb);
                    }
                    Err(e) => eprintln!("[ClaudeLocal] Failed to initialize sandbox; continuing without sandbox. {e}"),
                }
            }
            Err(e) => eprintln!("[ClaudeLocal] Failed to initialize sandbox; continuing without sandbox. {e}"),
        }
    }
    let mut child = cmd
        .env_clear()
        .envs(&env)
        .current_dir(o.path)
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .map_err(|e| LocalError::Other(format!("spawn {}: {e}", program.display())))?;
    let pid = child.id();
    let status = tokio::select! {
        s = child.wait() => s,
        _ = o.abort.cancelled() => {
            // Signal trampoline: terminate the claude process (not just a wrapper).
            if let Some(pid) = pid {
                let _ = std::process::Command::new("kill").arg("-TERM").arg(pid.to_string()).status();
            }
            let _ = child.wait().await;
            return Ok(effective);
        }
    }
    .map_err(|e| LocalError::Other(e.to_string()))?;
    match status.code() {
        Some(0) => Ok(effective),
        Some(c) => Err(LocalError::ExitCode(c)),
        None => Err(LocalError::Other("Process terminated with signal".into())),
    }
}
