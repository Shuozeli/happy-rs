//! Faithful Rust port of two happy-cli modules:
//!
//! * [`mapper`] — `claude/utils/sessionProtocolMapper.ts`: Claude transcript lines (`RawJSONLines`)
//!   → Happy session-protocol envelopes, with turn tracking and subagent (Task/Agent sidechain)
//!   bookkeeping.
//! * [`converter`] — `claude/utils/sdkToLogConverter.ts`: Claude SDK stream messages → transcript
//!   lines (parent-uuid chaining, sidechains, `context_window` stamping, permission `mode`
//!   annotation, synthetic interrupted tool results).
//!
//! Transcript lines are plain `serde_json::Value`s (the TS side uses loosely-typed objects).
//! Where the TS code would throw a `TypeError` (property access on `null`/`undefined`), the Rust
//! port returns an error after performing exactly the same state mutations the TS code performed
//! before throwing.

pub mod converter;
pub mod js;
pub mod mapper;

pub use converter::{
    convert_sdk_to_log, ConversionContext, ConvertError, PermissionResponseForLookup, PermissionResponseLookup,
    SdkToLogConverter,
};
pub use mapper::{
    close_claude_turn_with_status, deterministic_session_subagent_id, map_claude_log_message_to_session_envelopes,
    ClaudeMapperResult, ClaudeSessionProtocolState, MapError,
};
