//! Agent-agnostic runtime pieces of happy-cli.
//!
//! - [`queue`]: `MessageQueue2` (mode-hash batching, isolate, close, wait with cancel).
//! - [`commands`]: `/compact`, `/clear`, `/mcp`, `/skills` parsing.
//! - [`permission_mode`]: Happy 7-mode <-> Claude SDK mode resolution.
//! - [`permission`]: Claude permission engine (allow-lists, mode rules, app round-trip).

pub mod commands;
pub mod permission;
pub mod permission_mode;
pub mod queue;
pub mod rpc_common;
pub mod sandbox;
