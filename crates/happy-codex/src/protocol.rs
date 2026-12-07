//! The synchronous heart of `codexAppServerClient.ts`: classifying JSON-RPC lines, translating
//! v2 (`item/*`, `turn/*`, `thread/*`) and legacy (`codex/event`) notifications into the legacy
//! `EventMsg` stream the runner consumes, turn-completion bookkeeping, and approval request /
//! response shaping. [`crate::client`] wraps it with the process and transport.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::types::{as_record, copy_present, js_string, non_empty, ReviewDecision};

/// One parsed stdout line.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    /// Response to one of our requests (`id` + `result` or `error`).
    Response { id: Value, result: Option<Value>, error: Option<Value> },
    /// Server -> client request (approvals, elicitations).
    ServerRequest { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    Other,
}

/// `handleLine` classification. `None` for blank / non-JSON lines.
pub fn classify_line(line: &str) -> Option<Line> {
    if line.trim().is_empty() {
        return None;
    }
    let msg: Value = serde_json::from_str(line).ok()?;
    let id = msg.get("id").filter(|v| !v.is_null()).cloned();
    let method = msg.get("method").and_then(Value::as_str).filter(|m| !m.is_empty()).map(str::to_owned);
    if let Some(id) = &id {
        if msg.get("result").is_some() || msg.get("error").is_some() {
            return Some(Line::Response { id: id.clone(), result: msg.get("result").cloned(), error: msg.get("error").cloned() });
        }
        if let Some(m) = &method {
            return Some(Line::ServerRequest { id: id.clone(), method: m.clone(), params: msg.get("params").cloned().unwrap_or(Value::Null) });
        }
    }
    match method {
        Some(m) => Some(Line::Notification { method: m, params: msg.get("params").cloned().unwrap_or(Value::Null) }),
        None => Some(Line::Other),
    }
}

/// `formatScopedItemKey`: Codex item ids are per-thread counters; scope them by thread.
pub fn format_scoped_item_key(thread_id: Option<&str>, item_id: &str) -> String {
    match thread_id {
        Some(t) => format!("{t}:{item_id}"),
        None => item_id.to_owned(),
    }
}

/// `parseCodexCliVersion`: `codex-cli X.Y.Z`.
pub fn parse_codex_cli_version(s: &str) -> Option<(u64, u64, u64)> {
    let i = s.find("codex-cli")?;
    let rest = s[i + "codex-cli".len()..].trim_start();
    if rest.len() == s[i + "codex-cli".len()..].len() {
        return None; // `\s+` required
    }
    let mut it = rest.splitn(3, '.');
    let num = |p: &str| -> Option<u64> {
        let d: String = p.chars().take_while(char::is_ascii_digit).collect();
        if d.is_empty() { None } else { d.parse().ok() }
    };
    let all_digits = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit());
    let major = it.next().filter(|p| all_digits(p))?.parse().ok()?;
    let minor = it.next().filter(|p| all_digits(p))?.parse().ok()?;
    let patch = num(it.next()?)?;
    Some((major, minor, patch))
}

/// `normalizeRawFileChangeList`: v2 `fileChange.changes` (array) -> legacy `{path: {...}}` map.
pub fn normalize_raw_file_change_list(changes: Option<&Value>) -> Option<Map<String, Value>> {
    let arr = changes?.as_array()?;
    let mut out = Map::new();
    for change in arr {
        let Some(c) = change.as_object() else { continue };
        let Some(path) = c.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) else { continue };
        let mut entry = Map::new();
        let kind = as_record(c.get("kind"));
        let ty = c.get("type").and_then(Value::as_str).or_else(|| kind.and_then(|k| k.get("type")).and_then(Value::as_str));
        let move_path = match c.get("move_path") {
            None | Some(Value::Null) => kind.and_then(|k| k.get("move_path")).filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            Some(v) => v.clone(),
        };
        if let Some(k) = kind {
            entry.insert("kind".into(), Value::Object(k.clone()));
        } else if let Some(t) = ty {
            entry.insert("kind".into(), json!({ "type": t, "move_path": move_path }));
        }
        let diff = c.get("diff").and_then(Value::as_str).or_else(|| c.get("unified_diff").and_then(Value::as_str));
        if let Some(d) = diff {
            entry.insert("diff".into(), json!(d));
        }
        for k in ["add", "modify", "delete"] {
            if let Some(v) = c.get(k).filter(|v| v.is_object()) {
                entry.insert(k.into(), v.clone());
            }
        }
        let content = c.get("content").and_then(Value::as_str);
        if let (Some("add"), Some(content)) = (ty, content) {
            entry.insert("add".into(), json!({ "content": content }));
        }
        if let (Some("delete"), Some(content)) = (ty, content) {
            entry.insert("delete".into(), json!({ "content": content }));
        }
        let old = c.get("oldContent").and_then(Value::as_str).or_else(|| c.get("old_content").and_then(Value::as_str));
        let new = c.get("newContent").and_then(Value::as_str).or_else(|| c.get("new_content").and_then(Value::as_str));
        if (old.is_some() || new.is_some()) && ty != Some("add") && ty != Some("delete") {
            entry.insert("modify".into(), json!({ "old_content": old.unwrap_or(""), "new_content": new.unwrap_or("") }));
        }
        out.insert(path.to_owned(), Value::Object(entry));
    }
    (!out.is_empty()).then_some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationProtocol {
    Unknown,
    Legacy,
    Raw,
}

/// The awaiting `sendTurnAndWait` call.
#[derive(Debug)]
pub struct PendingTurn {
    pub tx: Option<oneshot::Sender<bool>>,
    pub turn_id: Option<String>,
}

/// Mutable protocol state of one client.
#[derive(Debug)]
pub struct ClientCore {
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    pub pending_turn: Option<PendingTurn>,
    pub notification_protocol: NotificationProtocol,
    pub completed_turn_ids: HashSet<String>,
    pub raw_file_changes_by_item_id: HashMap<String, Map<String, Value>>,
    pub raw_subagent_activity_signatures: HashMap<String, HashSet<String>>,
    pub pending_approval_call_ids: HashSet<String>,
    /// Turn resolutions to deliver once the events of the same notification were handled.
    pub resolutions: Vec<(oneshot::Sender<bool>, bool)>,
}

impl Default for ClientCore {
    fn default() -> Self {
        Self {
            thread_id: None,
            turn_id: None,
            pending_turn: None,
            notification_protocol: NotificationProtocol::Unknown,
            completed_turn_ids: HashSet::new(),
            raw_file_changes_by_item_id: HashMap::new(),
            raw_subagent_activity_signatures: HashMap::new(),
            pending_approval_call_ids: HashSet::new(),
            resolutions: Vec::new(),
        }
    }
}

fn extract_turn_id(params: &Value) -> Option<String> {
    let v = [params.pointer("/turn/id"), params.get("turnId"), params.get("turn_id")].into_iter().flatten().find(|v| !v.is_null());
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn extract_turn_status(params: &Value) -> Option<String> {
    let v = [params.pointer("/turn/status"), params.get("status")].into_iter().flatten().find(|v| !v.is_null());
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// `a ?? b` on optional JSON.
fn coalesce<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        None | Some(Value::Null) => b,
        v => v,
    }
}

fn is_raw_notification(method: &str) -> bool {
    matches!(method, "thread/started" | "thread/goal/updated" | "thread/goal/cleared" | "turn/started" | "turn/completed" | "thread/status/changed" | "thread/tokenUsage/updated") || method.starts_with("item/")
}

impl ClientCore {
    /// `clearThreadState()` (/clear): resolve the pending turn as aborted, forget the thread.
    pub fn clear_thread_state(&mut self) {
        self.resolve_pending_turn(true);
        self.thread_id = None;
        self.turn_id = None;
        self.completed_turn_ids.clear();
        self.raw_file_changes_by_item_id.clear();
        self.raw_subagent_activity_signatures.clear();
    }

    /// `resolvePendingTurn(aborted)`. The waiter is woken by [`Self::deliver_resolutions`]
    /// (after the event handler ran, like the TS microtask ordering).
    pub fn resolve_pending_turn(&mut self, aborted: bool) {
        if let Some(mut p) = self.pending_turn.take() {
            if let Some(tx) = p.tx.take() {
                self.resolutions.push((tx, aborted));
            }
        }
    }

    /// Take the queued turn resolutions; send them with [`deliver`].
    pub fn take_resolutions(&mut self) -> Vec<(oneshot::Sender<bool>, bool)> {
        std::mem::take(&mut self.resolutions)
    }
}

/// Wake the awaiting `sendTurnAndWait` callers.
pub fn deliver(resolutions: Vec<(oneshot::Sender<bool>, bool)>) {
    for (tx, aborted) in resolutions {
        let _ = tx.send(aborted);
    }
}

impl ClientCore {

    fn mark_pending_turn_started(&mut self, turn_id: Option<&str>) {
        if let (Some(p), Some(t)) = (self.pending_turn.as_mut(), turn_id) {
            p.turn_id = Some(t.to_owned());
        }
    }

    /// `tryResolvePendingTurn`: ignore a completion for a different turn than the awaited one.
    fn try_resolve_pending_turn(&mut self, aborted: bool, turn_id: Option<&str>) {
        let Some(p) = &self.pending_turn else { return };
        if let (Some(a), Some(b)) = (p.turn_id.as_deref(), turn_id) {
            if a != b {
                return;
            }
        }
        self.resolve_pending_turn(aborted);
    }

    fn emit_raw_turn_completion(&mut self, turn_id: Option<String>, status: Option<String>, error: Option<&Value>, out: &mut Vec<Value>) {
        let aborted = matches!(status.as_deref(), Some("cancelled" | "canceled" | "aborted" | "interrupted"));
        // A repeated completion of an already-completed turn must not resolve the NEXT turn: in
        // node the duplicate is processed before the awaiting caller can start another turn; our
        // reader runs concurrently with it.
        if !turn_id.as_ref().is_some_and(|t| self.completed_turn_ids.contains(t)) {
            self.try_resolve_pending_turn(aborted, turn_id.as_deref());
        }
        self.turn_id = None;
        if let Some(t) = &turn_id {
            if !self.completed_turn_ids.insert(t.clone()) {
                return;
            }
        }
        let mut ev = Map::new();
        ev.insert("type".into(), json!(if aborted { "turn_aborted" } else { "task_complete" }));
        if let Some(t) = turn_id {
            ev.insert("turn_id".into(), json!(t));
        }
        if let Some(s) = status {
            ev.insert("status".into(), json!(s));
        }
        if let Some(e) = error.filter(|e| !e.is_null()) {
            ev.insert("error".into(), e.clone());
        }
        out.push(Value::Object(ev));
    }

    /// `handleNotification(method, params)`: the legacy events to hand to the event handler.
    pub fn handle_notification(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        if method == "codex/event" || method.starts_with("codex/event/") {
            self.notification_protocol = NotificationProtocol::Legacy;
            let Some(msg) = params.get("msg").filter(|m| session_mappers::js::truthy(Some(m))) else { return out };
            let ty = msg.get("type").and_then(Value::as_str);
            if ty == Some("task_started") {
                if session_mappers::js::truthy(msg.get("turn_id")) {
                    self.turn_id = Some(js_string(msg.get("turn_id")));
                }
                let t = coalesce(msg.get("turn_id"), msg.get("turnId")).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
                self.mark_pending_turn_started(t.as_deref());
            }
            out.push(msg.clone());
            if matches!(ty, Some("task_complete" | "turn_aborted")) {
                let turn_id = coalesce(msg.get("turn_id"), msg.get("turnId")).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_owned);
                if let Some(t) = &turn_id {
                    self.completed_turn_ids.insert(t.clone());
                }
                // The legacy path fires the handler first, then resolves; the caller does both in
                // that order since resolution only signals a channel.
                self.try_resolve_pending_turn(ty == Some("turn_aborted"), turn_id.as_deref());
                self.turn_id = None;
            }
            return out;
        }

        if self.handle_raw_notification(method, params, &mut out) {
            return out;
        }

        // Legacy-protocol sessions still get v2 lifecycle notifications.
        if matches!(method, "thread/started" | "turn/started" | "turn/completed" | "thread/status/changed") {
            if method == "turn/started" {
                let t = extract_turn_id(params);
                if let Some(t) = &t {
                    self.turn_id = Some(t.clone());
                }
                self.mark_pending_turn_started(t.as_deref());
            }
            if method == "turn/completed" {
                let err = coalesce(params.pointer("/turn/error"), params.get("error")).cloned();
                self.emit_raw_turn_completion(extract_turn_id(params), extract_turn_status(params), err.as_ref(), &mut out);
            }
        }
        out
    }

    fn should_handle_raw(&mut self, method: &str) -> bool {
        if !is_raw_notification(method) || self.notification_protocol == NotificationProtocol::Legacy {
            return false;
        }
        if self.notification_protocol == NotificationProtocol::Unknown {
            self.notification_protocol = NotificationProtocol::Raw;
        }
        true
    }

    fn handle_raw_notification(&mut self, method: &str, params: &Value, out: &mut Vec<Value>) -> bool {
        if !self.should_handle_raw(method) {
            return false;
        }
        match method {
            "turn/started" => {
                let t = extract_turn_id(params);
                if let Some(t) = &t {
                    self.turn_id = Some(t.clone());
                }
                self.mark_pending_turn_started(t.as_deref());
                let mut ev = Map::new();
                ev.insert("type".into(), json!("task_started"));
                if let Some(t) = t {
                    ev.insert("turn_id".into(), json!(t));
                }
                out.push(Value::Object(ev));
                return true;
            }
            "turn/completed" => {
                let err = coalesce(params.pointer("/turn/error"), params.get("error")).cloned();
                self.emit_raw_turn_completion(extract_turn_id(params), extract_turn_status(params), err.as_ref(), out);
                return true;
            }
            "thread/status/changed" => {
                if params.pointer("/status/type").and_then(Value::as_str) == Some("idle") && self.pending_turn.is_some() {
                    let t = self.turn_id.clone();
                    self.emit_raw_turn_completion(t, Some("completed".into()), None, out);
                }
                return true;
            }
            "thread/goal/updated" => {
                let thread_id = params.get("threadId").and_then(Value::as_str).or_else(|| params.pointer("/goal/threadId").and_then(Value::as_str));
                let turn_id = params.get("turnId").and_then(Value::as_str);
                let mut ev = Map::new();
                ev.insert("type".into(), json!("thread_goal_updated"));
                if let Some(t) = thread_id.filter(|t| !t.is_empty()) {
                    ev.insert("thread_id".into(), json!(t));
                    ev.insert("threadId".into(), json!(t));
                }
                if let Some(t) = turn_id.filter(|t| !t.is_empty()) {
                    ev.insert("turn_id".into(), json!(t));
                    ev.insert("turnId".into(), json!(t));
                }
                if let Some(g) = params.get("goal") {
                    ev.insert("goal".into(), g.clone());
                }
                out.push(Value::Object(ev));
                return true;
            }
            "thread/goal/cleared" => {
                let mut ev = Map::new();
                ev.insert("type".into(), json!("thread_goal_cleared"));
                if let Some(t) = params.get("threadId").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    ev.insert("thread_id".into(), json!(t));
                    ev.insert("threadId".into(), json!(t));
                }
                out.push(Value::Object(ev));
                return true;
            }
            "thread/tokenUsage/updated" => {
                if let Some(u) = params.get("tokenUsage").filter(|u| u.is_object() || u.is_array()) {
                    let mut ev = Map::new();
                    ev.insert("type".into(), json!("token_count"));
                    match u {
                        Value::Object(o) => {
                            for (k, v) in crate::types::js_entries(o) {
                                ev.insert(k.clone(), v.clone());
                            }
                        }
                        Value::Array(a) => {
                            for (i, v) in a.iter().enumerate() {
                                ev.insert(i.to_string(), v.clone());
                            }
                        }
                        _ => {}
                    }
                    out.push(Value::Object(ev));
                }
                return true;
            }
            _ => {}
        }

        let Some(item) = params.get("item").filter(|i| i.is_object() || i.is_array()) else { return method.starts_with("item/") };
        let empty = Map::new();
        let it = item.as_object().unwrap_or(&empty);
        let ty = it.get("type").and_then(Value::as_str);
        let item_id = it.get("id").and_then(Value::as_str).unwrap_or("");
        let params_thread = non_empty(params.get("threadId")).map(str::to_owned);

        if ty == Some("commandExecution") && (method == "item/started" || method == "item/completed") {
            let thread = params_thread.clone().or_else(|| self.thread_id.clone());
            let call_id = if item_id.is_empty() { String::new() } else { format_scoped_item_key(thread.as_deref(), item_id) };
            let mut ev = Map::new();
            if method == "item/started" {
                ev.insert("type".into(), json!("exec_command_begin"));
                ev.insert("call_id".into(), json!(call_id));
                ev.insert("callId".into(), json!(call_id));
                copy_present(&mut ev, "command", it, "command");
                copy_present(&mut ev, "cwd", it, "cwd");
                copy_present(&mut ev, "description", it, "command");
            } else {
                ev.insert("type".into(), json!("exec_command_end"));
                ev.insert("call_id".into(), json!(call_id));
                ev.insert("callId".into(), json!(call_id));
                ev.insert("output".into(), coalesce(it.get("aggregatedOutput"), None).cloned().unwrap_or(json!("")));
                ev.insert("exit_code".into(), coalesce(it.get("exitCode"), None).cloned().unwrap_or(Value::Null));
                ev.insert("duration_ms".into(), coalesce(it.get("durationMs"), None).cloned().unwrap_or(Value::Null));
                copy_present(&mut ev, "status", it, "status");
                copy_present(&mut ev, "cwd", it, "cwd");
                copy_present(&mut ev, "command", it, "command");
            }
            out.push(Value::Object(ev));
            return true;
        }

        if ty == Some("fileChange") {
            let thread = params_thread.clone().or_else(|| self.thread_id.clone());
            let key = if item_id.is_empty() { String::new() } else { format_scoped_item_key(thread.as_deref(), item_id) };
            let changes = normalize_raw_file_change_list(it.get("changes"));
            if let (false, Some(c)) = (item_id.is_empty(), &changes) {
                self.raw_file_changes_by_item_id.insert(key.clone(), c.clone());
            }
            if method == "item/started" {
                out.push(json!({ "type": "patch_apply_begin", "call_id": key, "callId": key, "changes": changes.unwrap_or_default() }));
                return true;
            }
            if method == "item/completed" {
                let mut ev = Map::new();
                ev.insert("type".into(), json!("patch_apply_end"));
                ev.insert("call_id".into(), json!(key));
                ev.insert("callId".into(), json!(key));
                copy_present(&mut ev, "status", it, "status");
                out.push(Value::Object(ev));
                if !item_id.is_empty() && matches!(it.get("status").and_then(Value::as_str), Some("completed" | "failed" | "declined")) {
                    self.raw_file_changes_by_item_id.remove(&key);
                }
                return true;
            }
        }

        if ty == Some("collabAgentToolCall") && (method == "item/started" || method == "item/completed") {
            let mut ev = Map::new();
            ev.insert("type".into(), json!(if method == "item/started" { "collab_agent_begin" } else { "collab_agent_end" }));
            ev.insert("call_id".into(), json!(item_id));
            ev.insert("callId".into(), json!(item_id));
            for (dst, src) in [
                ("tool", "tool"),
                ("status", "status"),
                ("sender_thread_id", "senderThreadId"),
                ("senderThreadId", "senderThreadId"),
                ("receiver_thread_ids", "receiverThreadIds"),
                ("receiverThreadIds", "receiverThreadIds"),
                ("prompt", "prompt"),
                ("model", "model"),
                ("reasoning_effort", "reasoningEffort"),
                ("reasoningEffort", "reasoningEffort"),
                ("agents_states", "agentsStates"),
                ("agentsStates", "agentsStates"),
            ] {
                copy_present(&mut ev, dst, it, src);
            }
            out.push(Value::Object(ev));
            return true;
        }

        if ty == Some("subAgentActivity") {
            if method == "item/started" || method == "item/completed" {
                let key = if item_id.is_empty() { String::new() } else { format_scoped_item_key(params_thread.as_deref(), item_id) };
                let s = |k: &str| match it.get(k) {
                    None | Some(Value::Null) => String::new(),
                    v => js_string(v),
                };
                let signature = [s("kind"), s("agentThreadId"), s("agentPath")].join("\0");
                if !key.is_empty() {
                    let set = self.raw_subagent_activity_signatures.entry(key).or_default();
                    if !set.insert(signature) {
                        return true;
                    }
                }
                let mut ev = Map::new();
                ev.insert("type".into(), json!("subagent_activity"));
                for (dst, src) in [("item_id", "id"), ("kind", "kind"), ("agent_thread_id", "agentThreadId"), ("agentThreadId", "agentThreadId"), ("agent_path", "agentPath"), ("agentPath", "agentPath")] {
                    copy_present(&mut ev, dst, it, src);
                }
                out.push(Value::Object(ev));
            }
            return true;
        }

        if method == "item/completed" && ty == Some("agentMessage") {
            let text = it.get("text").and_then(Value::as_str).unwrap_or("");
            if !text.is_empty() {
                let mut ev = Map::new();
                ev.insert("type".into(), json!("agent_message"));
                ev.insert("message".into(), json!(text));
                copy_present(&mut ev, "item_id", it, "id");
                copy_present(&mut ev, "phase", it, "phase");
                out.push(Value::Object(ev));
            }
            if it.get("phase").and_then(Value::as_str) == Some("final_answer") && self.pending_turn.is_some() {
                self.emit_raw_turn_completion(extract_turn_id(params), Some("completed".into()), None, out);
            }
            return true;
        }

        method.starts_with("item/")
    }

    /// `resolveApprovalCallId`: a second concurrent approval for the same item gets a suffix.
    fn resolve_approval_call_id(&self, base: String, disambiguator: &str) -> String {
        if self.pending_approval_call_ids.contains(&base) {
            format!("{base}:{disambiguator}")
        } else {
            base
        }
    }

    /// The approval part of `handleServerRequest`: builds the handler parameters and marks the
    /// call id pending. `None` for unknown requests (answered with `{}`).
    pub fn prepare_server_request(&mut self, id: &Value, method: &str, params: &Value) -> Option<PreparedApproval> {
        let id_str = js_string(Some(id));
        if method == "mcpServer/elicitation/request" {
            let thread = non_empty(params.get("threadId")).map(str::to_owned).or_else(|| self.thread_id.clone());
            let server = non_empty(params.get("serverName")).unwrap_or("mcp").to_owned();
            let tool = parse_tool_name_from_elicitation_message(params.get("message")).unwrap_or_else(|| server.clone());
            let item_id = format!("{server}:{id_str}");
            let mut r = ApprovalRequest::new(ApprovalKind::Mcp, format_scoped_item_key(thread.as_deref(), &item_id));
            r.item_id = Some(item_id);
            r.thread_id = thread;
            r.turn_id = non_empty(params.get("turnId")).map(str::to_owned);
            r.approval_id = Some(Some(id_str));
            r.tool_name = Some(tool);
            r.input = Some(params.pointer("/_meta/tool_params").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({})));
            r.server_name = Some(server);
            r.message = params.get("message").cloned();
            return Some(PreparedApproval { request: r, wire: WireFormat::Elicitation { form: params.get("mode").and_then(Value::as_str) == Some("form") }, tracked: false });
        }
        let exec = matches!(method, "item/commandExecution/requestApproval" | "execCommandApproval");
        let patch = matches!(method, "item/fileChange/requestApproval" | "applyPatchApproval");
        if !exec && !patch {
            return None;
        }
        let legacy = method == "execCommandApproval" || method == "applyPatchApproval";
        let thread = non_empty(params.get("threadId")).or_else(|| non_empty(params.get("conversationId"))).map(str::to_owned).or_else(|| self.thread_id.clone());
        let item_id = non_empty(params.get("itemId")).or_else(|| non_empty(params.get("callId"))).map(str::to_owned).unwrap_or_else(|| id_str.clone());
        let mut r;
        if exec {
            let approval_id = non_empty(params.get("approvalId")).map(str::to_owned);
            let call_id = if legacy { item_id.clone() } else { self.resolve_approval_call_id(format_scoped_item_key(thread.as_deref(), &item_id), approval_id.as_deref().unwrap_or(&id_str)) };
            r = ApprovalRequest::new(ApprovalKind::Exec, call_id);
            r.approval_id = Some(approval_id);
            r.command = Some(match params.get("command") {
                Some(Value::Array(a)) => Value::Array(a.clone()),
                None | Some(Value::Null) => json!([]),
                Some(v) => json!([v]),
            });
            r.cwd = params.get("cwd").cloned();
        } else {
            let key = format_scoped_item_key(thread.as_deref(), &item_id);
            let call_id = if legacy { item_id.clone() } else { self.resolve_approval_call_id(key.clone(), &id_str) };
            r = ApprovalRequest::new(ApprovalKind::Patch, call_id);
            let fc = match params.get("fileChanges") {
                None | Some(Value::Null) => self.raw_file_changes_by_item_id.get(&key).or_else(|| self.raw_file_changes_by_item_id.get(&item_id)).cloned().map(Value::Object),
                Some(v) => Some(v.clone()),
            };
            r.file_changes = fc;
        }
        r.item_id = Some(item_id);
        r.thread_id = thread;
        r.turn_id = non_empty(params.get("turnId")).map(str::to_owned);
        r.reason = params.get("reason").cloned();
        self.pending_approval_call_ids.insert(r.call_id.clone());
        Some(PreparedApproval { request: r, wire: WireFormat::Decision { legacy }, tracked: true })
    }

    /// After the handler answered: un-track the call id and build the JSON-RPC result.
    pub fn finish_approval(&mut self, prepared: &PreparedApproval, decision: &ReviewDecision) -> Value {
        if prepared.tracked {
            self.pending_approval_call_ids.remove(&prepared.request.call_id);
        }
        match prepared.wire {
            WireFormat::Elicitation { form } => map_decision_to_mcp_elicitation_response(decision, form),
            WireFormat::Decision { legacy } => json!({ "decision": map_decision_to_wire(decision, legacy) }),
        }
    }
}

fn parse_tool_name_from_elicitation_message(m: Option<&Value>) -> Option<String> {
    // /tool "([^"]+)"/i
    let s = m?.as_str()?;
    let lower = s.to_ascii_lowercase();
    let mut from = 0;
    while let Some(i) = lower[from..].find("tool \"") {
        let start = from + i + 6;
        if let Some(end) = s[start..].find('"') {
            if end > 0 {
                return Some(s[start..start + end].to_owned());
            }
        }
        from = from + i + 1;
    }
    None
}

/// `mapDecisionToWire`: v2 accept/acceptForSession/decline/cancel; legacy passes through.
pub fn map_decision_to_wire(decision: &ReviewDecision, legacy: bool) -> Value {
    if let ReviewDecision::ApprovedExecpolicyAmendment(cmd) = decision {
        return json!({ "approved_execpolicy_amendment": { "proposed_execpolicy_amendment": cmd } });
    }
    if legacy {
        return json!(decision.as_str());
    }
    json!(match decision {
        ReviewDecision::Approved => "accept",
        ReviewDecision::ApprovedForSession => "acceptForSession",
        ReviewDecision::Abort => "cancel",
        _ => "decline",
    })
}

/// `mapDecisionToMcpElicitationResponse`.
pub fn map_decision_to_mcp_elicitation_response(decision: &ReviewDecision, form: bool) -> Value {
    match decision {
        ReviewDecision::Approved | ReviewDecision::ApprovedForSession => json!({ "action": "accept", "content": if form { json!({}) } else { Value::Null }, "_meta": null }),
        ReviewDecision::Abort => json!({ "action": "cancel", "content": null, "_meta": null }),
        _ => json!({ "action": "decline", "content": null, "_meta": null }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKind {
    Exec,
    Patch,
    Mcp,
}

impl ApprovalKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exec => "exec",
            Self::Patch => "patch",
            Self::Mcp => "mcp",
        }
    }
}

/// The parameters of the TS `ApprovalHandler`.
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub kind: ApprovalKind,
    pub call_id: String,
    pub item_id: Option<String>,
    pub thread_id: Option<String>,
    pub turn_id: Option<String>,
    /// `Some(None)` = explicit `null`.
    pub approval_id: Option<Option<String>>,
    pub command: Option<Value>,
    pub cwd: Option<Value>,
    pub file_changes: Option<Value>,
    pub reason: Option<Value>,
    pub tool_name: Option<String>,
    pub input: Option<Value>,
    pub server_name: Option<String>,
    pub message: Option<Value>,
}

impl ApprovalRequest {
    fn new(kind: ApprovalKind, call_id: String) -> Self {
        Self { kind, call_id, item_id: None, thread_id: None, turn_id: None, approval_id: None, command: None, cwd: None, file_changes: None, reason: None, tool_name: None, input: None, server_name: None, message: None }
    }

    /// The TS object shape (undefined keys dropped).
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        m.insert("type".into(), json!(self.kind.as_str()));
        m.insert("callId".into(), json!(self.call_id));
        m.insert("itemId".into(), json!(self.item_id));
        m.insert("threadId".into(), json!(self.thread_id));
        m.insert("turnId".into(), json!(self.turn_id));
        if let Some(a) = &self.approval_id {
            m.insert("approvalId".into(), json!(a));
        }
        for (k, v) in [("command", &self.command), ("cwd", &self.cwd), ("fileChanges", &self.file_changes), ("reason", &self.reason)] {
            if let Some(v) = v {
                m.insert(k.into(), v.clone());
            }
        }
        if let Some(t) = &self.tool_name {
            m.insert("toolName".into(), json!(t));
        }
        if let Some(i) = &self.input {
            m.insert("input".into(), i.clone());
        }
        if let Some(s) = &self.server_name {
            m.insert("serverName".into(), json!(s));
        }
        if let Some(msg) = &self.message {
            m.insert("message".into(), msg.clone());
        }
        Value::Object(m)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireFormat {
    Decision { legacy: bool },
    Elicitation { form: bool },
}

#[derive(Debug, Clone)]
pub struct PreparedApproval {
    pub request: ApprovalRequest,
    pub wire: WireFormat,
    tracked: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_codex_cli_version("codex-cli 0.174.0"), Some((0, 174, 0)));
        assert_eq!(parse_codex_cli_version("codex-cli 0.107.0-alpha"), Some((0, 107, 0)));
        assert_eq!(parse_codex_cli_version("codex-cli0.1.0"), None);
        assert_eq!(parse_codex_cli_version("nope"), None);
    }

    #[test]
    fn elicitation_tool_name() {
        assert_eq!(parse_tool_name_from_elicitation_message(Some(&json!("Allow the happy MCP server to run tool \"change_title\"?"))).as_deref(), Some("change_title"));
        assert_eq!(parse_tool_name_from_elicitation_message(Some(&json!("TOOL \"x\""))).as_deref(), Some("x"));
        assert_eq!(parse_tool_name_from_elicitation_message(Some(&json!("tool \"\" tool \"y\""))).as_deref(), Some("y"));
    }
}
