//! `claude/session.ts`: per-run Claude session state + 2s keepalive.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::queue::MessageQueue;
use claude_agent::McpServerConfig;
use happy_client::{ApiClient, SessionClient};

use crate::mode::EnhancedMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    Local,
    Remote,
}

impl RunMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RunMode::Local => "local",
            RunMode::Remote => "remote",
        }
    }
}

type FoundCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub struct ClaudeSession {
    pub path: PathBuf,
    pub api: ApiClient,
    pub client: SessionClient,
    pub queue: MessageQueue<EnhancedMode>,
    pub claude_env_vars: BTreeMap<String, String>,
    pub claude_args: Mutex<Vec<String>>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub allowed_tools: Vec<String>,
    pub hook_settings_path: Option<PathBuf>,
    pub claude_path: Option<PathBuf>,
    session_id: Mutex<Option<String>>,
    mode: Mutex<RunMode>,
    thinking: AtomicBool,
    keepalive: tokio::task::JoinHandle<()>,
    on_abort: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    found_callbacks: Mutex<Vec<(u64, FoundCallback)>>,
    pub sandbox: Option<serde_json::Value>,
}

pub struct ClaudeSessionOptions {
    pub path: PathBuf,
    pub api: ApiClient,
    pub client: SessionClient,
    pub queue: MessageQueue<EnhancedMode>,
    pub session_id: Option<String>,
    pub claude_env_vars: BTreeMap<String, String>,
    pub claude_args: Vec<String>,
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    pub allowed_tools: Vec<String>,
    pub hook_settings_path: Option<PathBuf>,
    pub claude_path: Option<PathBuf>,
    pub mode: RunMode,
    pub sandbox: Option<serde_json::Value>,
}

impl ClaudeSession {
    pub fn new(o: ClaudeSessionOptions) -> Arc<Self> {
        let me = Arc::new_cyclic(|weak: &std::sync::Weak<ClaudeSession>| {
            let w = weak.clone();
            let keepalive = tokio::spawn(async move {
                let mut t = tokio::time::interval(Duration::from_secs(2));
                loop {
                    t.tick().await;
                    let Some(s) = w.upgrade() else { return };
                    s.client.keep_alive(s.thinking(), s.mode().as_str());
                }
            });
            ClaudeSession {
                path: o.path,
                api: o.api,
                client: o.client,
                queue: o.queue,
                claude_env_vars: o.claude_env_vars,
                claude_args: Mutex::new(o.claude_args),
                mcp_servers: o.mcp_servers,
                allowed_tools: o.allowed_tools,
                hook_settings_path: o.hook_settings_path,
                claude_path: o.claude_path,
                session_id: Mutex::new(o.session_id),
                mode: Mutex::new(o.mode),
                thinking: AtomicBool::new(false),
                keepalive,
                on_abort: Mutex::new(None),
                found_callbacks: Mutex::new(Vec::new()),
                sandbox: o.sandbox,
            }
        });
        me.client.keep_alive(false, me.mode().as_str());
        me
    }

    pub fn session_id(&self) -> Option<String> {
        self.session_id.lock().unwrap().clone()
    }

    pub fn clear_session_id(&self) {
        *self.session_id.lock().unwrap() = None;
    }

    pub fn thinking(&self) -> bool {
        self.thinking.load(Ordering::SeqCst)
    }

    pub fn mode(&self) -> RunMode {
        *self.mode.lock().unwrap()
    }

    pub fn set_thinking(&self, t: bool) {
        self.thinking.store(t, Ordering::SeqCst);
        self.client.keep_alive(t, self.mode().as_str());
    }

    pub fn set_mode(&self, m: RunMode) {
        *self.mode.lock().unwrap() = m;
        self.client.keep_alive(self.thinking(), m.as_str());
    }

    pub fn set_on_abort(&self, f: impl Fn() + Send + Sync + 'static) {
        *self.on_abort.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn on_abort(&self) {
        if let Some(f) = self.on_abort.lock().unwrap().clone() {
            f();
        }
    }

    pub fn add_session_found_callback(&self, f: impl Fn(&str) + Send + Sync + 'static) -> u64 {
        let mut v = self.found_callbacks.lock().unwrap();
        let id = v.last().map(|(i, _)| i + 1).unwrap_or(1);
        v.push((id, Arc::new(f)));
        id
    }

    pub fn remove_session_found_callback(&self, id: u64) {
        self.found_callbacks.lock().unwrap().retain(|(i, _)| *i != id);
    }

    /// `onSessionFound`: remember and publish `metadata.claudeSessionId`.
    pub fn on_session_found(&self, id: String) {
        *self.session_id.lock().unwrap() = Some(id.clone());
        let cbs: Vec<_> = self.found_callbacks.lock().unwrap().iter().map(|(_, f)| f.clone()).collect();
        for f in cbs {
            f(&id);
        }
        let c = self.client.clone();
        tokio::spawn(async move {
            c.update_metadata(move |mut m| {
                m.claude_session_id = Some(id.clone());
                m
            })
            .await
        });
    }

    pub fn consume_one_time_flags(&self) {
        let mut a = self.claude_args.lock().unwrap();
        *a = crate::util::consume_one_time_flags(&a);
    }

    pub fn cleanup(&self) {
        self.keepalive.abort();
    }
}

impl Drop for ClaudeSession {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}
