//! ACP agents for happy-rs: a port of happy-cli's `agent/acp`, `agent/core`, `agent/adapters`,
//! `agent/transport`, `agent/factories/gemini.ts` and `gemini/*`.
//!
//! - [`backend`]: `AcpBackend` — spawns the agent, speaks ACP ([`jsonrpc`] + [`schema`]),
//!   permissions, cancel, mode/model/config options; [`handlers`] maps `session/update`.
//! - [`session_manager`]: `AcpSessionManager` (session-protocol envelopes, used by `runAcp`).
//! - [`adapters`]: `MessageAdapter` / mobile format.
//! - [`run_acp`]: `happy acp <agent>`; [`gemini::run`]: `happy gemini`.
//! - [`cli`]: argument parsing mirroring `index.ts`.
//!
//! Protocol layer: the official crate pinned at the version matching `@agentclientprotocol/sdk`
//! 0.14.1 is `agent-client-protocol` 0.9.4 (schema 0.10.8, ACP protocol version 1, same methods
//! and session updates); its method names / protocol version are used here and
//! `tests/official_crate_compat.rs` checks every message we send against its typed schema. The
//! JSON-RPC connection itself ([`jsonrpc`]) is a small in-crate implementation: the crate's
//! connection is `!Send` (`LocalBoxFuture`/`Rc`) and its typed decode -> re-encode loses exactly
//! what happy-cli forwards to the app (`kind: "other"`, `status: "pending"`, empty
//! `content`/`locations`, explicit `null`s; unknown tool kinds silently become `other`), so
//! incoming messages are validated with the SDK's own JSON schema with zod semantics instead —
//! see [`schema`].

pub mod adapters;
pub mod agent_config;
pub mod backend;
pub mod cli;
pub mod config_metadata;
pub mod gemini;
pub mod handlers;
pub mod jsonrpc;
pub mod logger;
pub mod mcp_bridge;
pub mod message;
pub mod permission;
pub mod run_acp;
pub mod runtime;
pub mod schema;
pub mod session_manager;
pub mod transport;

pub use backend::{AcpBackend, AcpBackendOptions};
pub use gemini::run::{run_gemini, GeminiRunOptions};
pub use message::{AgentMessage, AgentStatus};
pub use run_acp::{run_acp, AcpRunOptions};
pub use runtime::{CommonOptions, RunError};
