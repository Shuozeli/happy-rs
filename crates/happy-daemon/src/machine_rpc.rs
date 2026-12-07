//! `ApiMachineClient.setRPCHandlers` + `registerCommonHandlers(rpc, null)`: the machine-scoped
//! RPC surface the app calls as `<machineId>:<method>`.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use happy_client::rpc::RpcRegistry;
use serde_json::{json, Value};

use crate::fork::{self, ForkError};
use crate::run::{Daemon, ShutdownSource};
use crate::types::{SpawnSessionOptions, SpawnSessionResult};

/// Method names registered on the machine scope (besides the common file/shell RPCs).
pub const DAEMON_METHODS: &[&str] = &[
    "spawn-happy-session",
    "resume-happy-session",
    "stop-session",
    "claude-fork-session",
    "claude-list-rewind-points",
    "claude-duplicate-session",
    "codex-fork-thread",
    "codex-list-rewind-points",
    "codex-duplicate-thread",
    "stop-daemon",
];

fn require_str(p: &Value, k: &str) -> Result<String, String> {
    p.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| format!("{k} is required"))
}

fn require_uuid(p: &Value, k: &str) -> Result<String, String> {
    p.get(k).and_then(Value::as_str).filter(|s| fork::is_uuid(s)).map(str::to_owned).ok_or_else(|| format!("{k} must be a valid UUID"))
}

fn fork_error(e: ForkError) -> String {
    match e {
        ForkError::SourceMissing(_) => "Claude session file not found on this machine".into(),
        ForkError::TruncateUuidNotFound { .. } => "The chosen rewind point is no longer present in the source session — try forking without truncation".into(),
        ForkError::Io(e) => e.to_string(),
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, ForkError> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())?.map_err(fork_error)
}

pub fn register(rpc: &RpcRegistry, daemon: Arc<Daemon>, lib_dir: &Path) {
    // null working dir: the daemon serves the whole machine.
    agent_runtime::rpc_common::register(rpc, None, Some(lib_dir.join("tools").join("unpacked")));

    let d = daemon.clone();
    rpc.register("spawn-happy-session", move |p: Value| {
        let d = d.clone();
        async move {
            crate::dlog!("[API MACHINE] Spawning session with params: {p}");
            if !p.get("directory").is_some_and(crate::types::truthy) {
                return Err("Directory is required".to_string());
            }
            match d.spawn_session(SpawnSessionOptions::from_json(&p)).await {
                SpawnSessionResult::Error { error_message } => Err(error_message),
                ok => Ok(ok.to_json()),
            }
        }
    });

    let d = daemon.clone();
    rpc.register("resume-happy-session", move |p: Value| {
        let d = d.clone();
        async move {
            let Some(id) = p.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Err("Session ID is required".to_string()) };
            let s = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_owned);
            match d.resume_session(id, s("model"), s("permissionMode")).await {
                SpawnSessionResult::Error { error_message } => Err(error_message),
                ok => Ok(ok.to_json()),
            }
        }
    });

    let d = daemon.clone();
    rpc.register("stop-session", move |p: Value| {
        let d = d.clone();
        async move {
            let Some(id) = p.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) else { return Err("Session ID is required".to_string()) };
            if !d.stop_session(id) {
                return Err("Session not found or failed to stop".to_string());
            }
            Ok(json!({ "message": "Session stopped" }))
        }
    });

    rpc.register("claude-fork-session", |p: Value| async move {
        let dir = require_str(&p, "directory")?;
        let id = require_uuid(&p, "claudeSessionId")?;
        let new_id = blocking(move || fork::fork_session(&fork::project_path(&dir), &id)).await?;
        Ok(json!({ "type": "success", "newClaudeSessionId": new_id }))
    });

    rpc.register("claude-list-rewind-points", |p: Value| async move {
        let dir = require_str(&p, "directory")?;
        let id = require_uuid(&p, "claudeSessionId")?;
        let points = blocking(move || fork::list_rewind_points(&fork::project_path(&dir), &id)).await?;
        Ok(json!({ "type": "success", "points": points }))
    });

    rpc.register("claude-duplicate-session", |p: Value| async move {
        let dir = require_str(&p, "directory")?;
        let id = require_uuid(&p, "claudeSessionId")?;
        let cut = require_uuid(&p, "cutAfterUuid")?;
        let new_id = blocking(move || fork::fork_and_truncate_session(&fork::project_path(&dir), &id, &cut)).await?;
        Ok(json!({ "type": "success", "newClaudeSessionId": new_id }))
    });

    // Codex thread fork / rewind / duplicate via the ported app-server client (happy-codex).
    rpc.register("codex-fork-thread", |p: Value| async move { happy_codex::fork::rpc_codex_fork_thread(Default::default(), p).await });
    rpc.register("codex-list-rewind-points", |p: Value| async move { happy_codex::fork::rpc_codex_list_rewind_points(Default::default(), p).await });
    rpc.register("codex-duplicate-thread", |p: Value| async move { happy_codex::fork::rpc_codex_duplicate_thread(Default::default(), p).await });

    let d = daemon;
    rpc.register("stop-daemon", move |_p: Value| {
        let d = d.clone();
        async move {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                d.request_shutdown(ShutdownSource::HappyApp, None);
            });
            Ok(json!({ "message": "Daemon stop request acknowledged, starting shutdown sequence..." }))
        }
    });
}
