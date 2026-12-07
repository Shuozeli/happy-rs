//! `codexThreadFork.ts` + the Codex machine RPCs of `api/apiMachine.ts`
//! (`codex-fork-thread`, `codex-list-rewind-points`, `codex-duplicate-thread`) as library
//! functions the daemon can register.

use serde_json::{json, Value};
use session_mappers::js::trim;

use crate::client::{ClientOptions, CodexAppServerClient, ThreadOptions};
use crate::mapper::turn_timestamp_ms;

fn text_from_user_item(item: &Value) -> Option<String> {
    if item.get("type").and_then(Value::as_str) != Some("userMessage") {
        return None;
    }
    let parts = item.get("content")?.as_array()?;
    let joined = parts.iter().filter(|p| p["type"] == "text").filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n");
    let t = trim(&joined);
    (!t.is_empty()).then(|| t.to_owned())
}

/// `listCodexRewindPoints(thread)`: `[{itemId, text, timestamp}]` for every user text item.
pub fn list_codex_rewind_points(thread: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for turn in thread.get("turns").and_then(Value::as_array).into_iter().flatten() {
        for item in turn.get("items").and_then(Value::as_array).into_iter().flatten() {
            if let Some(text) = text_from_user_item(item) {
                out.push(json!({ "itemId": item.get("id").cloned().unwrap_or(Value::Null), "text": text, "timestamp": turn_timestamp_ms(turn) }));
            }
        }
    }
    out
}

fn find_cut_turn(thread: &Value, item_id: &str) -> Option<(usize, String)> {
    for (i, turn) in thread.get("turns").and_then(Value::as_array).into_iter().flatten().enumerate() {
        let Some(item) = turn.get("items").and_then(Value::as_array).into_iter().flatten().find(|c| c.get("id").and_then(Value::as_str) == Some(item_id)) else { continue };
        if let Some(t) = text_from_user_item(item) {
            return Some((i, t));
        }
    }
    None
}

/// `CodexForkRewindPointNotFoundError` or an app-server failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkError {
    RewindPointNotFound { item_id: String, thread_id: String },
    Client(String),
}

impl std::fmt::Display for ForkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ForkError::RewindPointNotFound { item_id, thread_id } => write!(f, "Codex rewind point {item_id} not found in thread {thread_id}"),
            ForkError::Client(e) => f.write_str(e),
        }
    }
}

/// `forkCodexThread(client, {threadId, cwd, cutAfterItemId})`: fork, optionally roll back to the
/// chosen user message and re-inject its text. Returns the new thread id.
pub async fn fork_codex_thread(client: &CodexAppServerClient, thread_id: &str, cwd: Option<&str>, cut_after_item_id: Option<&str>) -> Result<String, ForkError> {
    let forked = client.fork_thread(ThreadOptions { thread_id: Some(thread_id.into()), cwd: cwd.map(str::to_owned), ..Default::default() }).await.map_err(ForkError::Client)?;
    if let Some(cut) = cut_after_item_id {
        let (index, text) = find_cut_turn(&forked.thread, cut).ok_or_else(|| ForkError::RewindPointNotFound { item_id: cut.into(), thread_id: thread_id.into() })?;
        let turns = forked.thread.get("turns").and_then(Value::as_array).map_or(0, Vec::len);
        let drop = turns - index;
        if drop > 0 {
            client.rollback_thread(&forked.thread_id, drop).await.map_err(ForkError::Client)?;
        }
        client
            .inject_items(&forked.thread_id, vec![json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] })])
            .await
            .map_err(ForkError::Client)?;
    }
    Ok(forked.thread_id)
}

/// `withCodexAppServerClient`: a throwaway connected client.
pub async fn with_codex_app_server_client<T, F, Fut>(opts: ClientOptions, f: F) -> Result<T, String>
where
    F: FnOnce(CodexAppServerClient) -> Fut,
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let client = CodexAppServerClient::new(opts);
    if let Err(e) = client.connect().await {
        client.disconnect().await;
        return Err(e);
    }
    let r = f(client.clone()).await;
    client.disconnect().await;
    r
}

fn require(params: &Value, key: &str) -> Result<String, String> {
    params.get(key).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned).ok_or_else(|| format!("{key} is required"))
}

/// Machine RPC `codex-fork-thread {directory, codexThreadId}`.
pub async fn rpc_codex_fork_thread(opts: ClientOptions, params: Value) -> Result<Value, String> {
    let dir = require(&params, "directory")?;
    let tid = require(&params, "codexThreadId")?;
    with_codex_app_server_client(opts, |c| async move {
        let id = fork_codex_thread(&c, &tid, Some(&dir), None).await.map_err(|e| e.to_string())?;
        Ok(json!({ "type": "success", "newCodexThreadId": id }))
    })
    .await
}

/// Machine RPC `codex-list-rewind-points {codexThreadId}`.
pub async fn rpc_codex_list_rewind_points(opts: ClientOptions, params: Value) -> Result<Value, String> {
    let tid = require(&params, "codexThreadId")?;
    with_codex_app_server_client(opts, |c| async move {
        let r = c.read_thread(&tid, true).await?;
        Ok(json!({ "type": "success", "points": list_codex_rewind_points(&r["thread"]) }))
    })
    .await
}

/// Machine RPC `codex-duplicate-thread {directory, codexThreadId, cutAfterItemId}`.
pub async fn rpc_codex_duplicate_thread(opts: ClientOptions, params: Value) -> Result<Value, String> {
    let dir = require(&params, "directory")?;
    let tid = require(&params, "codexThreadId")?;
    let cut = require(&params, "cutAfterItemId")?;
    with_codex_app_server_client(opts, |c| async move {
        match fork_codex_thread(&c, &tid, Some(&dir), Some(&cut)).await {
            Ok(id) => Ok(json!({ "type": "success", "newCodexThreadId": id })),
            Err(ForkError::RewindPointNotFound { .. }) => Err("The chosen rewind point is no longer present in the source Codex thread — try forking without truncation".into()),
            Err(e) => Err(e.to_string()),
        }
    })
    .await
}
