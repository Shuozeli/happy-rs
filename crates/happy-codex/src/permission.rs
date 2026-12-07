//! `utils/BasePermissionHandler.ts` + `codex/utils/permissionHandler.ts`: Codex approvals become
//! `agentState.requests` entries the app answers through the `permission` RPC.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use happy_protocol::session::now_ms;
use happy_protocol::state::{AgentState, CompletedRequest, CompletedStatus, PermissionDecision, PermissionRequest};
use serde_json::Value;
use tokio::sync::oneshot;

use crate::updates::StateUpdates;

const ALWAYS_AUTO_APPROVE_NAMES: &[&str] = &["change_title", "mcp__happy__change_title"];
const ALWAYS_AUTO_APPROVE_ID_PREFIXES: &[&str] = &["change_title"];

/// `PermissionResult.decision`.
pub type Decision = PermissionDecision;

struct Pending {
    tx: oneshot::Sender<Result<Decision, String>>,
}

pub struct CodexPermissionHandler {
    updates: StateUpdates,
    pending: Mutex<HashMap<String, Pending>>,
}

fn should_auto_approve(tool: &str, call_id: &str) -> bool {
    ALWAYS_AUTO_APPROVE_NAMES.contains(&tool)
        || call_id.split(':').any(|seg| ALWAYS_AUTO_APPROVE_ID_PREFIXES.iter().any(|p| seg == *p || seg.starts_with(&format!("{p}-"))))
}

impl CodexPermissionHandler {
    /// Creates the handler and registers the `permission` RPC.
    pub fn new(rpc: &happy_client::rpc::RpcRegistry, updates: StateUpdates) -> Arc<Self> {
        let me = Arc::new(Self { updates, pending: Default::default() });
        let weak = Arc::downgrade(&me);
        rpc.register("permission", move |params| {
            let weak = weak.clone();
            async move {
                if let Some(me) = weak.upgrade() {
                    me.on_response(&params);
                }
                Ok(Value::Null)
            }
        });
        me
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    fn on_response(&self, r: &Value) {
        let id = r.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
        let Some(pending) = self.pending.lock().unwrap().remove(&id) else { return };
        let approved = r.get("approved").and_then(Value::as_bool).unwrap_or(false);
        let d = r.get("decision").and_then(Value::as_str);
        let decision = match (approved, d) {
            (true, Some("approved_for_session")) => Decision::ApprovedForSession,
            (true, _) => Decision::Approved,
            (false, Some("denied")) => Decision::Denied,
            (false, _) => Decision::Abort,
        };
        let _ = pending.tx.send(Ok(decision));
        self.updates.agent_state(move |mut st: AgentState| {
            let Some(req) = st.requests.as_mut().and_then(|r| r.remove(&id)) else { return st };
            st.completed_requests.get_or_insert_with(Default::default).insert(
                id.clone(),
                CompletedRequest {
                    tool: req.tool,
                    arguments: req.arguments,
                    created_at: req.created_at,
                    completed_at: now_ms(),
                    status: if approved { CompletedStatus::Approved } else { CompletedStatus::Denied },
                    reason: None,
                    mode: None,
                    decision: Some(decision),
                    allow_tools: None,
                    tool_use_id: req.tool_use_id,
                    extra: req.extra,
                },
            );
            st
        });
    }

    /// `handleToolCall(toolCallId, toolName, input)`. `Err` when the handler was reset.
    pub async fn handle_tool_call(&self, call_id: &str, tool: &str, input: Value) -> Result<Decision, String> {
        if should_auto_approve(tool, call_id) {
            let (id, tool) = (call_id.to_owned(), tool.to_owned());
            self.updates.agent_state(move |mut st: AgentState| {
                let now = now_ms();
                st.completed_requests.get_or_insert_with(Default::default).insert(
                    id.clone(),
                    CompletedRequest {
                        tool: tool.clone(),
                        arguments: input.clone(),
                        created_at: now,
                        completed_at: now,
                        status: CompletedStatus::Approved,
                        reason: None,
                        mode: None,
                        decision: Some(Decision::Approved),
                        allow_tools: None,
                        tool_use_id: None,
                        extra: Default::default(),
                    },
                );
                st
            });
            return Ok(Decision::Approved);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(call_id.to_owned(), Pending { tx });
        // addPendingRequestToState: a re-raised id must leave completedRequests (app precedence).
        let (id, tool) = (call_id.to_owned(), tool.to_owned());
        self.updates.agent_state(move |mut st: AgentState| {
            if let Some(c) = st.completed_requests.as_mut() {
                c.remove(&id);
            }
            st.requests.get_or_insert_with(Default::default).insert(id.clone(), PermissionRequest { tool: tool.clone(), arguments: input.clone(), created_at: now_ms(), tool_use_id: None, extra: Default::default() });
            st
        });
        rx.await.unwrap_or_else(|_| Err("Session reset".into()))
    }

    fn cancel_all_in_state(&self, reason: String) {
        self.updates.agent_state(move |mut st: AgentState| {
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
        });
    }

    /// `abortAll()`: resolve every pending request with `abort` (-> `cancel` to Codex).
    pub fn abort_all(&self) {
        let drained: Vec<Pending> = self.pending.lock().unwrap().drain().map(|(_, p)| p).collect();
        if drained.is_empty() {
            return;
        }
        for p in drained {
            let _ = p.tx.send(Ok(Decision::Abort));
        }
        self.cancel_all_in_state("Aborted by user".into());
    }

    /// `reset(reason)`: reject pending requests, move app-side requests to canceled.
    pub fn reset(&self, reason: &str) {
        let drained: Vec<Pending> = self.pending.lock().unwrap().drain().map(|(_, p)| p).collect();
        for p in drained {
            let _ = p.tx.send(Err("Session reset".into()));
        }
        self.cancel_all_in_state(reason.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_approve_rules() {
        assert!(should_auto_approve("change_title", "x"));
        assert!(should_auto_approve("mcp__happy__change_title", "x"));
        assert!(!should_auto_approve("evil_change_title_tool", "call-1"));
        assert!(!should_auto_approve("CodexBash", "xchange_title"));
        assert!(should_auto_approve("Tool", "change_title-1765385846663"));
        assert!(should_auto_approve("Tool", "thread-1:change_title-17"));
        assert!(!should_auto_approve("Tool", "thread-1:my_change_title-17"));
    }
}
