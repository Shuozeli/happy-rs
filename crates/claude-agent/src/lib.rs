//! Rust Claude Agent SDK: a port of `@anthropic-ai/claude-agent-sdk` (0.3.x) driving the
//! `claude` binary over its stream-json + control-request protocol.
//!
//! - [`Options`]: every TS option, mapped to the same CLI flags, environment and `initialize`
//!   request (verified against the TS SDK by `tests/ts_conformance.rs`).
//! - [`query`]: spawn + initialize; [`Query`] yields typed [`SdkMessage`]s and exposes every
//!   control method (interrupt, set_permission_mode, set_model, mcp_*, rewind_files, ...).
//! - Callbacks: `can_use_tool`, hooks ([`hooks`]), in-process MCP tool servers ([`mcp`]),
//!   elicitation, user dialogs, OAuth / host token refresh.

pub mod hooks;
pub mod mcp;
pub mod messages;
pub mod options;
mod query;

pub use hooks::{HookCallback, HookEvent, HookMatcher};
pub use mcp::{McpServerConfig, SdkMcpServer, SdkTool, ToolResult};
pub use messages::SdkMessage;
pub use options::*;
pub use query::{query, Error, Prompt, Query, QueryHandle};
pub use tokio_util::sync::CancellationToken;

/// `CLAUDE_AGENT_SDK_VERSION` advertised to the CLI.
pub const SDK_VERSION: &str = "0.3.167";

pub type BoxFuture<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;
