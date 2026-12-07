//! SDK hooks: callbacks the CLI invokes via `hook_callback` control requests.

use std::sync::Arc;

use serde_json::Value;

use crate::{BoxFuture, CancellationToken};

macro_rules! hook_events {
    ($($v:ident),* $(,)?) => {
        /// TS `HOOK_EVENTS`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub enum HookEvent { $($v),* }
        impl HookEvent {
            pub const ALL: &'static [HookEvent] = &[$(HookEvent::$v),*];
            pub fn as_str(self) -> &'static str {
                match self { $(HookEvent::$v => stringify!($v)),* }
            }
            pub fn parse(s: &str) -> Option<Self> {
                match s { $(stringify!($v) => Some(HookEvent::$v),)* _ => None }
            }
        }
    };
}

hook_events!(
    PreToolUse, PostToolUse, PostToolUseFailure, PostToolBatch, Notification, UserPromptSubmit, UserPromptExpansion,
    SessionStart, SessionEnd, Stop, StopFailure, SubagentStart, SubagentStop, PreCompact, PostCompact, PermissionRequest,
    PermissionDenied, Setup, TeammateIdle, TaskCreated, TaskCompleted, Elicitation, ElicitationResult, ConfigChange,
    WorktreeCreate, WorktreeRemove, InstructionsLoaded, CwdChanged, FileChanged, MessageDisplay,
);

/// `(input, toolUseID, {signal}) -> HookJSONOutput` (`{continue?, suppressOutput?, stopReason?,
/// decision?, systemMessage?, reason?, hookSpecificOutput?}` or `{async: true}`).
pub type HookCallback = Arc<dyn Fn(Value, Option<String>, CancellationToken) -> BoxFuture<Value> + Send + Sync>;

/// `HookCallbackMatcher`.
#[derive(Clone)]
pub struct HookMatcher {
    pub matcher: Option<String>,
    pub hooks: Vec<HookCallback>,
    /// Seconds.
    pub timeout: Option<u64>,
}

impl HookMatcher {
    pub fn new(matcher: Option<&str>, hook: HookCallback) -> Self {
        Self { matcher: matcher.map(str::to_owned), hooks: vec![hook], timeout: None }
    }
}

impl std::fmt::Debug for HookMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookMatcher").field("matcher", &self.matcher).field("hooks", &self.hooks.len()).field("timeout", &self.timeout).finish()
    }
}
