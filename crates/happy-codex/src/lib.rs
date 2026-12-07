//! Codex integration of happy-rs: a port of `happy-cli/src/codex`.
//!
//! - [`client`] / [`protocol`]: `codex app-server` JSON-RPC client (`codexAppServerClient.ts`).
//! - [`mapper`], [`reasoning`], [`pipeline`]: Codex events -> Happy session envelopes
//!   (`sessionProtocolMapper.ts`, reasoning/diff processors, the runCodex event handler).
//! - [`runner`]: [`run_codex`] (`runCodex.ts`); [`cli::parse_codex_args`] (`codexCommand.ts`).
//! - [`permission`], [`goal`], [`prompt`], [`policy`], [`images`], [`backfill`], [`skills`],
//!   [`fork`], [`mcp_bridge`]: the remaining `codex/` modules.
//! - [`display`]: what the runner writes into the terminal display (`CodexDisplay` message buffer).

pub mod types;

pub mod backfill;
pub mod cli;
pub mod client;
pub mod display;
pub mod fork;
pub mod goal;
pub mod images;
pub mod mapper;
pub mod mcp_bridge;
pub mod permission;
pub mod pipeline;
pub mod policy;
pub mod prompt;
pub mod protocol;
pub mod reasoning;
pub mod runner;
pub mod skills;
pub mod updates;

pub use cli::{parse_codex_args, CodexStartOptions};
pub use runner::{run_codex, RunError};
