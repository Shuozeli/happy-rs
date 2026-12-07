//! Happy wire protocol, byte-compatible with happy-cli / happy-wire / the hosted relay.
//!
//! - [`crypto`]: legacy secretbox + dataKey AES-256-GCM, data-key wrap, ed25519 auth challenge,
//!   HMAC-SHA512 key tree, blob keys.
//! - [`djson`]: JS-exact deterministic JSON + `hashObject`; [`mode_hash`] for the message queue.
//! - [`cuid2`]: envelope ids.
//! - [`session`], [`messages`], [`state`], [`api`]: typed schemas.

pub mod api;
pub mod b64;
pub mod crypto;
pub mod cuid2;
pub mod djson;
pub mod messages;
pub mod nullable;
pub mod session;
pub mod state;

pub use crypto::{EncryptionKey, Variant};
pub use nullable::Nullable;

use serde::Serialize;

/// Inputs of the Claude message-queue mode hash (runClaude.ts:517-526). `None` = undefined.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeHashInput<'a> {
    pub is_plan: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_system_prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disallowed_tools: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<&'a str>,
}

/// sha256 hex of the deterministic JSON, same as TS `hashObject({...})`.
pub fn mode_hash(input: &ModeHashInput<'_>) -> String {
    djson::hash_object(input, djson::HashEncoding::Hex)
}
