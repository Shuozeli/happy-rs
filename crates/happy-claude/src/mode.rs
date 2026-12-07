//! `EnhancedMode` (claude/loop.ts) and its queue hash (runClaude.ts).

use claude_agent::Effort;
use happy_protocol::state::PermissionMode;
use happy_protocol::{mode_hash, ModeHashInput};

#[derive(Debug, Clone, PartialEq)]
pub struct EnhancedMode {
    pub permission_mode: PermissionMode,
    pub model: Option<String>,
    pub fallback_model: Option<String>,
    pub custom_system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub allowed_tools: Option<Vec<String>>,
    pub disallowed_tools: Option<Vec<String>>,
    pub effort: Option<Effort>,
}

impl EnhancedMode {
    /// Changing any of these forces a new claude process (`--resume`). Permission mode is
    /// excluded (changed live via `set_permission_mode`), except plan on/off.
    pub fn hash(&self) -> String {
        mode_hash(&ModeHashInput {
            is_plan: self.permission_mode == PermissionMode::Plan,
            model: self.model.as_deref(),
            fallback_model: self.fallback_model.as_deref(),
            custom_system_prompt: self.custom_system_prompt.as_deref(),
            append_system_prompt: self.append_system_prompt.as_deref(),
            allowed_tools: self.allowed_tools.as_deref(),
            disallowed_tools: self.disallowed_tools.as_deref(),
            effort: self.effort.map(Effort::as_str),
        })
    }
}

pub fn parse_effort(s: &str) -> Option<Effort> {
    Some(match s {
        "low" => Effort::Low,
        "medium" => Effort::Medium,
        "high" => Effort::High,
        "xhigh" => Effort::Xhigh,
        "max" => Effort::Max,
        _ => return None,
    })
}
