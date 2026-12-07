//! Happy client: everything happy-cli does against the Happy relay, except agent integration.
//!
//! - [`config`] / [`persistence`]: `~/.happy` layout and file formats (shared with the TS CLI).
//! - [`api`]: REST (sessions, machines, archive, vendor tokens) + terminal QR/web auth.
//! - [`session`] / [`machine`]: socket sync clients (CAS updates, RPC, outbox, catch-up).
//! - [`push`], [`pricing`], [`net`], [`sync`], [`rpc`].

pub mod api;
pub mod config;
pub mod daemon_control;
pub mod machine;
pub mod net;
pub mod persistence;
pub mod pricing;
pub mod push;
pub mod rpc;
pub mod session;
pub mod sync;

pub use api::{ApiClient, ApiError, Machine, Session};
pub use config::Config;
pub use machine::{MachineClient, MachineClientEvent};
pub use persistence::{CredentialKeys, Credentials};
pub use session::{SessionClient, SessionClientEvent};
