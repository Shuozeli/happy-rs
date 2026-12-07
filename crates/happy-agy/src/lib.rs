//! agy (Antigravity CLI) agent for happy-rs: a port of happy-cli's `src/agy/*` and the `agy`
//! branch of `index.ts`.
//!
//! - [`backend`]: `AgyBackend` — one `agy --print` process per turn; stdout -> `model-output`,
//!   exit -> `idle` / `error`; conversation pinning via agy's per-cwd cache.
//! - [`cli_args`]: `buildAgyArgs`; [`constants`]: binary resolution, models, defaults;
//!   [`conversation_store`]: `readAgyConversationId`.
//! - [`run`]: `runAgy` — the Happy session runner (reuses `happy_acp::runtime` bootstrap and
//!   `AcpSessionManager`, like the TS runner).
//! - [`cli`]: `index.ts` argument parsing.

pub mod backend;
pub mod cli;
pub mod cli_args;
pub mod constants;
pub mod conversation_store;
pub mod run;

pub use backend::{AgyBackend, AgyBackendOptions};
pub use cli::{parse_agy_args, AgyOptions};
pub use happy_acp::runtime::RunError;
pub use run::run_agy;
