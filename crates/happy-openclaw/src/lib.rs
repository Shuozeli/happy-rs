//! OpenClaw agent for happy-rs: a port of happy-cli's `src/openclaw/*` and the `openclaw` branch
//! of `index.ts`.
//!
//! - [`socket`]: `OpenClawSocket` — the gateway WebSocket protocol v3 client (challenge /
//!   signed `connect`, `req`/`res` RPCs, events, reconnect, pairing).
//! - [`auth`]: Ed25519 device identity + device token files (`<home>/openclaw/*.json`).
//! - [`backend`]: `OpenClawBackend` — chat events -> `AgentMessage`.
//! - [`run`]: `runOpenClaw` — the Happy session runner (reuses `happy_acp::runtime` bootstrap and
//!   `AcpSessionManager` like the TS runner reuses `AcpSessionManager`).
//! - [`cli`]: `index.ts` argument parsing.

pub mod auth;
pub mod backend;
pub mod cli;
pub mod run;
pub mod socket;
pub mod types;

pub use backend::{OpenClawBackend, OpenClawBackendOptions};
pub use cli::{parse_openclaw_args, OpenClawOptions};
pub use happy_acp::runtime::RunError;
pub use run::run_openclaw;
pub use socket::{OpenClawSocket, SocketOptions};
pub use types::{ConnectionStatus, GatewayConfig};
