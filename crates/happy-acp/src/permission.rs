//! `utils/BasePermissionHandler.ts`, `GenericAcpPermissionHandler` (runAcp.ts) and
//! `gemini/utils/permissionHandler.ts`: tool approvals through the Happy app
//! (`agentState.requests` + the `permission` RPC).

use std::sync::{Arc, Mutex};

use happy_client::SessionClient;
use happy_protocol::session::now_ms;
use happy_protocol::state::{
    AgentState, CompletedRequest, CompletedStatus, PermissionDecision as WireDecision,
    PermissionMode, PermissionRequest,
};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::backend::{AcpPermissionHandler, PermissionDecision};
use crate::jsonrpc::BoxFuture;

/// `PermissionResponse` (the `permission` RPC payload).
#[derive(Debug, Clone, Deserialize)]
pub struct PermissionResponse {
    pub id: String,
    pub approved: bool,
    #[serde(default)]
    pub decision: Option<String>,
}

/// One `updateAgentState` handler.
pub type StateUpdate = Box<dyn Fn(AgentState) -> AgentState + Send + Sync>;

struct Pending {
    tx: oneshot::Sender<Result<PermissionDecision, String>>,
    tool_name: String,
}

/// Gemini permission-mode behaviour on top of the base handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// `GenericAcpPermissionHandler`: always ask.
    Generic,
    /// `GeminiPermissionHandler`: auto-approve by tool name / permission mode.
    Gemini,
}

/// `BasePermissionHandler`.
pub struct PermissionHandler {
    log_prefix: String,
    flavor: Flavor,
    /// Insertion-ordered like the TS `Map` (abort/reset resolve in request order).
    pending: Mutex<indexmap::IndexMap<String, Pending>>,
    mode: Mutex<PermissionMode>,
    resetting: Mutex<bool>,
    updates: mpsc::UnboundedSender<StateUpdate>,
}

fn decision_wire(d: PermissionDecision) -> WireDecision {
    match d {
        PermissionDecision::Approved => WireDecision::Approved,
        PermissionDecision::ApprovedForSession => WireDecision::ApprovedForSession,
        PermissionDecision::Denied => WireDecision::Denied,
        PermissionDecision::Abort => WireDecision::Abort,
    }
}

fn completed(
    req: PermissionRequest,
    status: CompletedStatus,
    reason: Option<String>,
    decision: Option<WireDecision>,
) -> CompletedRequest {
    CompletedRequest {
        tool: req.tool,
        arguments: req.arguments,
        created_at: req.created_at,
        completed_at: now_ms(),
        status,
        reason,
        mode: None,
        decision,
        allow_tools: None,
        tool_use_id: req.tool_use_id,
        extra: req.extra,
    }
}

/// Tool names that are always auto-approved (exact match).
pub const ALWAYS_AUTO_APPROVE_NAMES: &[&str] = &[
    "change_title",
    "happy__change_title",
    "mcp__happy__change_title",
    "GeminiReasoning",
    "CodexReasoning",
    "think",
    "save_memory",
];
/// Tool-call id prefixes (`<name>` or `<name>-...`) that are always auto-approved.
pub const ALWAYS_AUTO_APPROVE_ID_PREFIXES: &[&str] = &["change_title", "save_memory"];

/// `GeminiPermissionHandler.shouldAutoApprove`.
pub fn gemini_should_auto_approve(
    mode: PermissionMode,
    tool_name: &str,
    tool_call_id: &str,
) -> bool {
    if ALWAYS_AUTO_APPROVE_NAMES.contains(&tool_name) {
        return true;
    }
    if ALWAYS_AUTO_APPROVE_ID_PREFIXES
        .iter()
        .any(|p| tool_call_id == *p || tool_call_id.starts_with(&format!("{p}-")))
    {
        return true;
    }
    match mode {
        PermissionMode::Yolo => true,
        PermissionMode::SafeYolo | PermissionMode::ReadOnly => {
            let lower = tool_name.to_lowercase();
            ![
                "write", "edit", "create", "delete", "patch", "fs-edit", "bash", "shell", "execute",
            ]
            .iter()
            .any(|w| lower.contains(w))
        }
        _ => false,
    }
}

impl PermissionHandler {
    /// Creates the handler and registers the `permission` RPC on the session.
    pub fn new(client: SessionClient, log_prefix: impl Into<String>, flavor: Flavor) -> Arc<Self> {
        let (me, mut rx) = Self::detached(log_prefix, flavor);
        {
            // Agent-state updates are applied in call order (TS calls are synchronous).
            let c = client.clone();
            tokio::spawn(async move {
                while let Some(f) = rx.recv().await {
                    c.update_agent_state(f).await;
                }
            });
        }
        let weak = Arc::downgrade(&me);
        client.rpc().register("permission", move |params| {
            let weak = weak.clone();
            async move {
                if let (Some(me), Ok(r)) = (
                    weak.upgrade(),
                    serde_json::from_value::<PermissionResponse>(params),
                ) {
                    me.respond(r);
                }
                Ok(Value::Null)
            }
        });
        me
    }

    /// A handler not bound to a session: agent-state updates arrive on the receiver and
    /// responses are fed with [`Self::respond`] (tests, embedding).
    pub fn detached(
        log_prefix: impl Into<String>,
        flavor: Flavor,
    ) -> (Arc<Self>, mpsc::UnboundedReceiver<StateUpdate>) {
        let (tx, rx) = mpsc::unbounded_channel::<StateUpdate>();
        (
            Arc::new(Self {
                log_prefix: log_prefix.into(),
                flavor,
                pending: Default::default(),
                mode: Mutex::new(PermissionMode::Default),
                resetting: Mutex::new(false),
                updates: tx,
            }),
            rx,
        )
    }

    fn update(&self, f: impl Fn(AgentState) -> AgentState + Send + Sync + 'static) {
        let _ = self.updates.send(Box::new(f));
    }

    /// Wait until queued agent-state updates were applied (for shutdown / tests).
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel::<()>();
        let tx = Mutex::new(Some(tx));
        self.update(move |s| {
            if let Some(t) = tx.lock().unwrap().take() {
                let _ = t.send(());
            }
            s
        });
        let _ = rx.await;
    }

    pub fn pending_count(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// `setPermissionMode` (Gemini).
    pub fn set_permission_mode(&self, mode: PermissionMode) {
        *self.mode.lock().unwrap() = mode;
        crate::debug!(
            "{} Permission mode set to: {}",
            self.log_prefix,
            mode.as_str()
        );
    }

    pub fn permission_mode(&self) -> PermissionMode {
        *self.mode.lock().unwrap()
    }

    /// The `permission` RPC handler.
    pub fn respond(&self, resp: PermissionResponse) {
        let Some(p) = self.pending.lock().unwrap().shift_remove(&resp.id) else {
            crate::debug!(
                "{} Permission request not found or already resolved",
                self.log_prefix
            );
            return;
        };
        let decision = if resp.approved {
            if resp.decision.as_deref() == Some("approved_for_session") {
                PermissionDecision::ApprovedForSession
            } else {
                PermissionDecision::Approved
            }
        } else if resp.decision.as_deref() == Some("denied") {
            PermissionDecision::Denied
        } else {
            PermissionDecision::Abort
        };
        let _ = p.tx.send(Ok(decision));
        let (id, approved) = (resp.id.clone(), resp.approved);
        self.update(move |mut st| {
            let Some(req) = st.requests.as_mut().and_then(|r| r.remove(&id)) else {
                return st;
            };
            let status = if approved {
                CompletedStatus::Approved
            } else {
                CompletedStatus::Denied
            };
            st.completed_requests
                .get_or_insert_with(Default::default)
                .insert(
                    id.clone(),
                    completed(req, status, None, Some(decision_wire(decision))),
                );
            st
        });
        crate::debug!(
            "{} Permission {} for {}",
            self.log_prefix,
            if resp.approved { "approved" } else { "denied" },
            p.tool_name
        );
    }

    /// `addPendingRequestToState`.
    fn add_pending_request_to_state(&self, id: &str, tool: &str, input: &Value) {
        let (id, tool, input, created_at) =
            (id.to_owned(), tool.to_owned(), input.clone(), now_ms());
        self.update(move |mut st| {
            if let Some(c) = st.completed_requests.as_mut() {
                c.remove(&id);
            }
            st.requests.get_or_insert_with(Default::default).insert(
                id.clone(),
                PermissionRequest {
                    tool: tool.clone(),
                    arguments: input.clone(),
                    created_at,
                    tool_use_id: None,
                    extra: Map::new(),
                },
            );
            if st.completed_requests.is_none() {
                st.completed_requests = Some(Default::default());
            }
            st
        });
    }

    /// `handleToolCall`.
    pub async fn handle_tool_call(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        input: &Value,
    ) -> Result<PermissionDecision, String> {
        self.handle_tool_call_registered(
            tool_call_id.to_owned(),
            tool_name.to_owned(),
            input.clone(),
        )
        .await
    }

    /// `abortAll()`: resolve pending requests with `abort`, mark them canceled.
    pub fn abort_all(&self) {
        let pending: Vec<_> = self.pending.lock().unwrap().drain(..).collect();
        if pending.is_empty() {
            return;
        }
        let n = pending.len();
        for (_, p) in pending {
            let _ = p.tx.send(Ok(PermissionDecision::Abort));
        }
        self.cancel_all_in_state("Aborted by user".into());
        crate::debug!("{} Aborted {n} pending permission(s)", self.log_prefix);
    }

    fn cancel_all_in_state(&self, reason: String) {
        self.update(move |mut st| {
            let pending = st.requests.take().unwrap_or_default();
            let done = st.completed_requests.get_or_insert_with(Default::default);
            for (id, r) in pending {
                done.insert(
                    id,
                    completed(r, CompletedStatus::Canceled, Some(reason.clone()), None),
                );
            }
            st.requests = Some(Default::default());
            st
        });
    }

    /// `reset(reason = 'Session reset')`: reject pending requests, move app-side ones to canceled.
    pub fn reset(&self, reason: &str) {
        {
            let mut r = self.resetting.lock().unwrap();
            if *r {
                return;
            }
            *r = true;
        }
        let pending: Vec<_> = self.pending.lock().unwrap().drain(..).collect();
        for (_, p) in pending {
            let _ = p.tx.send(Err("Session reset".into()));
        }
        self.cancel_all_in_state(reason.to_owned());
        crate::debug!("{} Permission handler reset", self.log_prefix);
        *self.resetting.lock().unwrap() = false;
    }
}

impl AcpPermissionHandler for PermissionHandler {
    fn handle_tool_call(
        &self,
        tool_call_id: String,
        tool_name: String,
        input: Value,
    ) -> BoxFuture<Result<PermissionDecision, String>> {
        // Register synchronously (like the TS promise executor), then await the answer.
        let fut = self.handle_tool_call_registered(tool_call_id, tool_name, input);
        Box::pin(fut)
    }
}

impl PermissionHandler {
    /// Registers the request synchronously and returns the future of its decision.
    pub fn handle_tool_call_registered(
        &self,
        id: String,
        tool: String,
        input: Value,
    ) -> impl std::future::Future<Output = Result<PermissionDecision, String>> + Send + 'static
    {
        enum Step {
            Done(Result<PermissionDecision, String>),
            Wait(oneshot::Receiver<Result<PermissionDecision, String>>),
        }
        let step = 'outer: {
            if self.flavor == Flavor::Gemini {
                let mode = self.permission_mode();
                if gemini_should_auto_approve(mode, &tool, &id) {
                    crate::debug!(
                        "{} Auto-approving tool {tool} ({id}) in {} mode",
                        self.log_prefix,
                        mode.as_str()
                    );
                    let decision = if mode == PermissionMode::Yolo {
                        PermissionDecision::ApprovedForSession
                    } else {
                        PermissionDecision::Approved
                    };
                    let (rid, tname, args, t) = (id.clone(), tool.clone(), input.clone(), now_ms());
                    self.update(move |mut st| {
                        let req = PermissionRequest {
                            tool: tname.clone(),
                            arguments: args.clone(),
                            created_at: t,
                            tool_use_id: None,
                            extra: Map::new(),
                        };
                        let mut c = completed(
                            req,
                            CompletedStatus::Approved,
                            None,
                            Some(decision_wire(decision)),
                        );
                        c.completed_at = t;
                        st.completed_requests
                            .get_or_insert_with(Default::default)
                            .insert(rid.clone(), c);
                        st
                    });
                    break 'outer Step::Done(Ok(decision));
                }
            }
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(
                id.clone(),
                Pending {
                    tx,
                    tool_name: tool.clone(),
                },
            );
            self.add_pending_request_to_state(&id, &tool, &input);
            crate::debug!(
                "{} Permission request sent for tool: {tool} ({id})",
                self.log_prefix
            );
            Step::Wait(rx)
        };
        async move {
            match step {
                Step::Done(r) => r,
                Step::Wait(rx) => rx.await.unwrap_or_else(|_| Err("Session reset".into())),
            }
        }
    }
}
