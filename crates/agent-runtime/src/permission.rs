//! `claude/utils/permissionHandler.ts`: decides tool permissions locally (allow-lists and mode
//! rules) or asks the app (agentState.requests + push + the `permission` RPC).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use claude_agent::{PermissionResult, ToolPermissionRequest};
use happy_client::push::NotificationKind;
use happy_client::{ApiClient, SessionClient};
use happy_protocol::session::now_ms;
use happy_protocol::state::{AgentState, CompletedRequest, CompletedStatus, PermissionMode, PermissionRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::permission_mode::{is_bypass_equivalent, to_claude};

pub const DENY_MESSAGE: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolDescriptor {
    pub edit: bool,
    pub exit_plan: bool,
    pub dangerous: bool,
}

/// `getToolDescriptor`.
pub fn descriptor(tool: &str) -> ToolDescriptor {
    match tool {
        "exit_plan_mode" | "ExitPlanMode" => ToolDescriptor { edit: false, exit_plan: true, dangerous: false },
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => ToolDescriptor { edit: true, exit_plan: false, dangerous: true },
        "Bash" => ToolDescriptor { edit: false, exit_plan: false, dangerous: true },
        _ => ToolDescriptor { edit: false, exit_plan: false, dangerous: false },
    }
}

/// Session-scoped allow rules + current mode.
#[derive(Debug, Clone, Default)]
pub struct Rules {
    pub allowed_tools: HashSet<String>,
    pub bash_literals: HashSet<String>,
    pub bash_prefixes: HashSet<String>,
    pub mode: Option<PermissionMode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Ask,
}

impl Rules {
    /// `handleToolCall` decision order.
    pub fn decide(&self, tool: &str, input: &Value) -> Decision {
        if tool == "AskUserQuestion" {
            return Decision::Ask;
        }
        if tool == "Bash" {
            if let Some(cmd) = input.get("command").and_then(Value::as_str).filter(|c| !c.is_empty()) {
                if self.bash_literals.contains(cmd) || self.bash_prefixes.iter().any(|p| cmd.starts_with(p.as_str())) {
                    return Decision::Allow;
                }
            }
        } else if self.allowed_tools.contains(tool) {
            return Decision::Allow;
        }
        let d = descriptor(tool);
        if d.exit_plan {
            return Decision::Ask;
        }
        if is_bypass_equivalent(self.mode) {
            return Decision::Allow;
        }
        let mode = self.mode.unwrap_or(PermissionMode::Default);
        if mode == PermissionMode::AcceptEdits && d.edit {
            return Decision::Allow;
        }
        if mode == PermissionMode::Plan && !d.dangerous {
            return Decision::Allow;
        }
        Decision::Ask
    }

    /// `allowTools` from an approval: `Bash(cmd)` literal, `Bash(prefix:*)`, or tool names.
    pub fn add_allow_tools(&mut self, tools: &[String]) {
        for t in tools {
            if t == "Bash" {
                continue; // TS: bare "Bash" is parsed as a Bash permission and ignored
            }
            if let Some(inner) = t.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')).filter(|s| !s.is_empty()) {
                match inner.strip_suffix(":*") {
                    Some(prefix) => self.bash_prefixes.insert(prefix.to_owned()),
                    None => self.bash_literals.insert(inner.to_owned()),
                };
            } else if !t.starts_with("Bash(") {
                self.allowed_tools.insert(t.clone());
            }
        }
    }
}

/// Payload of the `permission` RPC from the app.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionResponse {
    pub id: String,
    pub approved: bool,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub mode: Option<PermissionMode>,
    #[serde(default)]
    pub allow_tools: Option<Vec<String>>,
    #[serde(default)]
    pub updated_input: Option<serde_json::Map<String, Value>>,
    #[serde(default)]
    pub decision: Option<happy_protocol::state::PermissionDecision>,
}

struct Pending {
    tx: oneshot::Sender<Result<PermissionResult, String>>,
    tool: String,
    input: Value,
}

#[derive(Default)]
struct State {
    rules: Rules,
    pending: HashMap<String, Pending>,
    responses: HashMap<String, PermissionResponse>,
}

type ModeSetter = Arc<dyn Fn(claude_agent::PermissionMode) + Send + Sync>;
type OnRequest = Arc<dyn Fn(&str) + Send + Sync>;

pub struct PermissionHandler {
    client: SessionClient,
    api: ApiClient,
    state: Mutex<State>,
    on_request: Mutex<Option<OnRequest>>,
    set_mode: Mutex<Option<ModeSetter>>,
}

impl PermissionHandler {
    /// Creates the handler and registers the `permission` RPC on the session.
    pub fn new(client: SessionClient, api: ApiClient) -> Arc<Self> {
        let me = Arc::new(Self { client: client.clone(), api, state: Default::default(), on_request: Default::default(), set_mode: Default::default() });
        let weak = Arc::downgrade(&me);
        client.rpc().register("permission", move |params| {
            let weak = weak.clone();
            async move {
                if let (Some(me), Ok(resp)) = (weak.upgrade(), serde_json::from_value::<PermissionResponse>(params)) {
                    me.on_response(resp);
                }
                Ok(Value::Null)
            }
        });
        me
    }

    /// Called when a request is created (TS releases the held outgoing message for that id).
    pub fn set_on_request(&self, f: impl Fn(&str) + Send + Sync + 'static) {
        *self.on_request.lock().unwrap() = Some(Arc::new(f));
    }

    /// Forwards mode changes to the running claude (`set_permission_mode`).
    pub fn set_mode_updater(&self, f: impl Fn(claude_agent::PermissionMode) + Send + Sync + 'static) {
        *self.set_mode.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn mode(&self) -> Option<PermissionMode> {
        self.state.lock().unwrap().rules.mode
    }

    /// `handleModeChange`.
    pub fn handle_mode_change(&self, mode: PermissionMode) {
        let prev = {
            let mut s = self.state.lock().unwrap();
            s.rules.mode.replace(mode)
        };
        if to_claude(prev.unwrap_or(PermissionMode::Default)) != to_claude(mode) {
            if let Some(f) = self.set_mode.lock().unwrap().clone() {
                f(to_claude(mode));
            }
        }
    }

    /// The SDK `canUseTool` callback.
    pub async fn can_use_tool(self: &Arc<Self>, req: ToolPermissionRequest, cancel: CancellationToken) -> Result<PermissionResult, String> {
        let input = req.input.clone();
        if self.state.lock().unwrap().rules.decide(&req.tool_name, &input) == Decision::Allow {
            return Ok(PermissionResult::Allow { updated_input: Some(input), updated_permissions: None });
        }
        let tool_use_id = req.tool_use_id.clone().unwrap_or_default();
        let id = match &req.agent_id {
            Some(a) => format!("{a}:{tool_use_id}"),
            None => tool_use_id.clone(),
        };
        let (tx, rx) = oneshot::channel();
        self.state.lock().unwrap().pending.insert(id.clone(), Pending { tx, tool: req.tool_name.clone(), input: input.clone() });
        if let Some(f) = self.on_request.lock().unwrap().clone() {
            f(&id);
        }
        let mut data = serde_json::Map::new();
        data.insert("sessionId".into(), json!(self.client.id()));
        data.insert("requestId".into(), json!(id));
        data.insert("tool".into(), json!(req.tool_name));
        data.insert("type".into(), json!("permission_request"));
        data.insert("provider".into(), json!("claude"));
        self.api.send_session_notification(NotificationKind::Permission, Some(&self.client.metadata()), data);
        let (client, rid, tool, args) = (self.client.clone(), id.clone(), req.tool_name.clone(), input.clone());
        let tuid = (tool_use_id != id).then_some(tool_use_id);
        tokio::spawn(async move {
            client
                .update_agent_state(move |mut st: AgentState| {
                    st.requests.get_or_insert_with(Default::default).insert(rid.clone(), PermissionRequest { tool: tool.clone(), arguments: args.clone(), created_at: now_ms(), tool_use_id: tuid.clone(), extra: Default::default() });
                    st
                })
                .await
        });
        tokio::select! {
            r = rx => r.unwrap_or_else(|_| Err("Session reset".into())),
            _ = cancel.cancelled() => {
                self.state.lock().unwrap().pending.remove(&id);
                Err("Permission request aborted".into())
            }
        }
    }

    fn on_response(&self, resp: PermissionResponse) {
        let pending = {
            let mut s = self.state.lock().unwrap();
            let Some(p) = s.pending.remove(&resp.id) else { return };
            s.responses.insert(resp.id.clone(), resp.clone());
            if let Some(t) = &resp.allow_tools {
                s.rules.add_allow_tools(t);
            }
            if let Some(m) = resp.mode {
                s.rules.mode = Some(m);
            }
            p
        };
        let result = if descriptor(&pending.tool).exit_plan {
            if resp.approved {
                let new_mode = match resp.mode {
                    Some(m @ (PermissionMode::Default | PermissionMode::AcceptEdits | PermissionMode::BypassPermissions)) => m,
                    _ => PermissionMode::Default,
                };
                if let Some(f) = self.set_mode.lock().unwrap().clone() {
                    f(to_claude(new_mode));
                }
                self.state.lock().unwrap().rules.mode = Some(new_mode);
                PermissionResult::Allow { updated_input: Some(if pending.input.is_null() { json!({}) } else { pending.input.clone() }), updated_permissions: None }
            } else {
                PermissionResult::Deny { message: resp.reason.clone().unwrap_or_else(|| "Plan rejected".into()), interrupt: false }
            }
        } else if resp.approved {
            let mut input = if pending.input.is_object() { pending.input.clone() } else { json!({}) };
            if let Some(upd) = &resp.updated_input {
                for (k, v) in upd {
                    input[k] = v.clone();
                }
            }
            PermissionResult::Allow { updated_input: Some(input), updated_permissions: None }
        } else {
            PermissionResult::Deny { message: resp.reason.clone().unwrap_or_else(|| DENY_MESSAGE.into()), interrupt: false }
        };
        let _ = pending.tx.send(Ok(result));
        let client = self.client.clone();
        tokio::spawn(async move {
            client
                .update_agent_state(move |mut st: AgentState| {
                    let Some(req) = st.requests.as_mut().and_then(|r| r.remove(&resp.id)) else { return st };
                    st.completed_requests.get_or_insert_with(Default::default).insert(
                        resp.id.clone(),
                        CompletedRequest {
                            tool: req.tool,
                            arguments: req.arguments,
                            created_at: req.created_at,
                            completed_at: now_ms(),
                            status: if resp.approved { CompletedStatus::Approved } else { CompletedStatus::Denied },
                            reason: resp.reason.clone(),
                            mode: resp.mode,
                            decision: None,
                            allow_tools: resp.allow_tools.clone(),
                            tool_use_id: req.tool_use_id,
                            extra: Default::default(),
                        },
                    );
                    st
                })
                .await
        });
    }

    /// `reset(reason)`: clear rules, fail pending requests, move app-side requests to canceled.
    pub async fn reset(&self, reason: &str) {
        {
            let mut s = self.state.lock().unwrap();
            s.responses.clear();
            s.rules = Rules::default();
            for (_, p) in s.pending.drain() {
                let _ = p.tx.send(Err("Session reset".into()));
            }
        }
        let reason = reason.to_owned();
        self.client
            .update_agent_state(move |mut st: AgentState| {
                let pending = st.requests.take().unwrap_or_default();
                let done = st.completed_requests.get_or_insert_with(Default::default);
                for (id, r) in pending {
                    done.insert(
                        id,
                        CompletedRequest {
                            tool: r.tool,
                            arguments: r.arguments,
                            created_at: r.created_at,
                            completed_at: now_ms(),
                            status: CompletedStatus::Canceled,
                            reason: Some(reason.clone()),
                            mode: None,
                            decision: None,
                            allow_tools: None,
                            tool_use_id: r.tool_use_id,
                            extra: r.extra,
                        },
                    );
                }
                st.requests = Some(Default::default());
                st
            })
            .await;
    }

    /// `getResponseForToolUseId`: exact id, else the unique `<agent>:<id>` match.
    pub fn response_for(&self, tool_call_id: &str) -> Option<PermissionResponse> {
        let s = self.state.lock().unwrap();
        if let Some(r) = s.responses.get(tool_call_id) {
            return Some(r.clone());
        }
        let suffix = format!(":{tool_call_id}");
        let mut matches = s.responses.iter().filter(|(k, _)| k.ends_with(&suffix));
        let first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        Some(first.1.clone())
    }

    /// `isAborted`: the user denied this tool call.
    pub fn is_aborted(&self, tool_call_id: &str) -> bool {
        self.response_for(tool_call_id).is_some_and(|r| !r.approved)
    }

    pub fn pending_count(&self) -> usize {
        self.state.lock().unwrap().pending.len()
    }
}
