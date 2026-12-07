//! `executionPolicy.ts`: Happy permission mode -> Codex approval policy + sandbox.

use happy_protocol::state::PermissionMode;

use crate::types::{ApprovalPolicy, SandboxMode};

/// `resolveCodexExecutionPolicy(permissionMode, sandboxManagedByHappy)`.
pub fn resolve_codex_execution_policy(mode: PermissionMode, sandbox_managed_by_happy: bool) -> (ApprovalPolicy, SandboxMode) {
    if sandbox_managed_by_happy {
        return (ApprovalPolicy::Never, SandboxMode::DangerFullAccess);
    }
    use PermissionMode::*;
    let approval = match mode {
        Default | Plan => ApprovalPolicy::Untrusted,
        ReadOnly | SafeYolo | Yolo | BypassPermissions => ApprovalPolicy::Never,
        AcceptEdits => ApprovalPolicy::OnRequest,
    };
    let sandbox = match mode {
        ReadOnly => SandboxMode::ReadOnly,
        Yolo | BypassPermissions => SandboxMode::DangerFullAccess,
        Default | SafeYolo | AcceptEdits | Plan => SandboxMode::WorkspaceWrite,
    };
    (approval, sandbox)
}

/// `shouldAutoApproveCodexApproval`: safe-yolo deliberately still asks.
pub fn should_auto_approve_codex_approval(mode: PermissionMode, sandbox_managed_by_happy: bool) -> bool {
    sandbox_managed_by_happy || matches!(mode, PermissionMode::Yolo | PermissionMode::BypassPermissions)
}
