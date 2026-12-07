//! `openclaw/openclawTypes.ts`: the gateway protocol (v3) types used by the client. Frames are
//! handled as JSON values (`{type: 'req'|'res'|'event', ...}`) so unknown fields pass through
//! untouched; only the configuration and connection status are typed here.

use std::fmt;

/// Gateway protocol version (`PROTOCOL_VERSION`).
pub const PROTOCOL_VERSION: u32 = 3;

/// `OpenClawGatewayConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GatewayConfig {
    pub url: String,
    pub token: Option<String>,
    pub password: Option<String>,
}

/// `OpenClawConnectionStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected,
    Connecting,
    Connected,
    PairingRequired,
    Error,
}

impl ConnectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::PairingRequired => "pairing_required",
            Self::Error => "error",
        }
    }
}

impl fmt::Display for ConnectionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `OpenClawClientId` default used by happy-cli.
pub const DEFAULT_CLIENT_ID: &str = "node-host";
/// `OpenClawClientMode` default used by happy-cli.
pub const DEFAULT_CLIENT_MODE: &str = "backend";
pub const DEFAULT_DISPLAY_NAME: &str = "Happy CLI";
