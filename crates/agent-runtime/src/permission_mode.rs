//! `claude/utils/permissionMode.ts`.

use claude_agent::PermissionMode as Sdk;
use happy_protocol::state::PermissionMode;

/// `mapToClaudeMode`: yolo -> bypassPermissions, safe-yolo / read-only -> default.
pub fn to_claude(mode: PermissionMode) -> Sdk {
    match mode {
        PermissionMode::Default | PermissionMode::SafeYolo | PermissionMode::ReadOnly => Sdk::Default,
        PermissionMode::AcceptEdits => Sdk::AcceptEdits,
        PermissionMode::BypassPermissions | PermissionMode::Yolo => Sdk::BypassPermissions,
        PermissionMode::Plan => Sdk::Plan,
    }
}

/// Last valid `--permission-mode X` / `--permission-mode=X` in passthrough claude args.
pub fn extract_from_claude_args(args: &[String]) -> Option<PermissionMode> {
    let mut found = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--permission-mode" {
            if let Some(m) = args.get(i + 1).and_then(|v| PermissionMode::parse(v)) {
                found = Some(m);
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("--permission-mode=") {
            if let Some(m) = PermissionMode::parse(v) {
                found = Some(m);
            }
        }
        i += 1;
    }
    found
}

pub fn resolve_initial(option: Option<PermissionMode>, claude_args: &[String]) -> Option<PermissionMode> {
    if claude_args.iter().any(|a| a == "--dangerously-skip-permissions") {
        return Some(PermissionMode::BypassPermissions);
    }
    extract_from_claude_args(claude_args).or(option)
}

pub fn apply_sandbox_policy(mode: Option<PermissionMode>, sandbox_enabled: bool) -> Option<PermissionMode> {
    if sandbox_enabled {
        Some(PermissionMode::BypassPermissions)
    } else {
        mode
    }
}

pub fn is_bypass_equivalent(mode: Option<PermissionMode>) -> bool {
    matches!(mode, Some(PermissionMode::BypassPermissions) | Some(PermissionMode::Yolo))
}

/// `resolveRemoteClaudePermissionMode`: a `default` from the app never downgrades bypass/yolo.
pub fn resolve_remote(current: Option<PermissionMode>, incoming: Option<PermissionMode>, sandbox_enabled: bool) -> Option<PermissionMode> {
    let Some(incoming) = incoming else { return current };
    let next = apply_sandbox_policy(Some(incoming), sandbox_enabled);
    if is_bypass_equivalent(current) && next == Some(PermissionMode::Default) {
        return current;
    }
    next
}
