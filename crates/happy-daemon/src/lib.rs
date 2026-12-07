//! Rust port of the happy-cli daemon (`src/daemon/*`): file- and wire-compatible with the TS
//! daemon (same `daemon.state.json`, lock file, `sessions.json`, localhost control API,
//! machine metadata / daemonState and machine RPC surface), spawning `happy-rs` sessions by
//! default (or any CLI via [`run::Launcher`]).

pub mod caffeinate;
pub mod cli;
pub mod control_client;
pub mod control_server;
pub mod doctor;
pub mod env;
pub mod fork;
pub mod install;
pub mod logger;
pub mod machine_rpc;
pub mod run;
pub mod sessions_store;
pub mod tmux;
pub mod types;

pub use run::{start_daemon, Daemon, DaemonOptions, Launcher, ShutdownSource};
