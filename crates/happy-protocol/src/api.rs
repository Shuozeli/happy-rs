//! REST request/response bodies and Socket.IO event payloads used by the CLI
//! (`api/api.ts`, `apiSession.ts`, `apiMachine.ts`, `auth.ts`, `pushNotifications.ts`).
//! Encrypted fields are base64 strings; see [`crate::crypto::EncryptionKey`].

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::messages::SessionMessage;

// ---------- REST ----------

/// `POST /v1/auth`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthRequest {
    pub challenge: String,
    pub public_key: String,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResponse {
    pub success: bool,
    #[serde(default)]
    pub token: Option<String>,
}

/// `POST /v1/sessions`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    pub tag: String,
    pub metadata: String,
    pub agent_state: Option<String>,
    pub data_encryption_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawSession {
    pub id: String,
    #[serde(default)]
    pub tag: Option<String>,
    pub seq: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub metadata: String,
    pub metadata_version: u64,
    #[serde(default)]
    pub agent_state: Option<String>,
    pub agent_state_version: u64,
    #[serde(default)]
    pub data_encryption_key: Option<String>,
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default)]
    pub active_at: Option<i64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateSessionResponse {
    pub session: RawSession,
}

/// `POST /v1/machines`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMachineRequest {
    pub id: String,
    pub metadata: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_encryption_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawMachine {
    pub id: String,
    #[serde(default)]
    pub metadata: Option<String>,
    #[serde(default)]
    pub metadata_version: u64,
    #[serde(default)]
    pub daemon_state: Option<String>,
    #[serde(default)]
    pub daemon_state_version: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateMachineResponse {
    pub machine: RawMachine,
}

/// One item of `POST /v3/sessions/:id/messages`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutgoingMessage {
    pub content: String,
    pub local_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostMessagesRequest {
    pub messages: Vec<OutgoingMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PostedMessage {
    pub id: String,
    pub seq: u64,
    #[serde(default)]
    pub local_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostMessagesResponse {
    pub messages: Vec<PostedMessage>,
}

/// `GET /v3/sessions/:id/messages?after_seq=N&limit=100`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GetMessagesResponse {
    pub messages: Vec<SessionMessage>,
    pub has_more: bool,
}

/// `POST /v1/sessions/:id/push-event`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushEventRequest {
    /// 'done' | 'permission' | 'question'
    pub kind: String,
    pub title: String,
    pub body: String,
    pub data: Map<String, Value>,
}

/// `GET /v1/push-tokens`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushTokensResponse {
    pub tokens: Vec<Value>,
}

/// `POST /v1/sessions/:id/attachments/request-upload`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentUploadRequest {
    pub filename: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentUploadResult {
    #[serde(rename = "ref")]
    pub reference: String,
    pub upload_url: String,
    /// 'PUT' (default) | 'POST' (multipart with `form_fields`)
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub form_fields: Option<Map<String, Value>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `POST /v1/sessions/:id/attachments/request-download`
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentDownloadRequest {
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentDownloadResponse {
    pub download_url: String,
}

/// `POST /v1/connect/:vendor/register` (token is a JSON string).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VendorTokenRequest {
    pub token: String,
}

// ---------- Socket.IO ----------

/// Handshake `auth` payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SocketAuth {
    pub token: String,
    /// 'session-scoped' | 'machine-scoped' | 'user-scoped'
    pub client_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub happy_client: Option<String>,
}

/// `session-alive` (volatile, every 2s).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionAlive {
    pub sid: String,
    pub time: i64,
    pub thinking: bool,
    /// 'local' | 'remote'
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEnd {
    pub sid: String,
    pub time: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateMetadataRequest {
    pub sid: String,
    pub expected_version: u64,
    pub metadata: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStateRequest {
    pub sid: String,
    pub expected_version: u64,
    pub agent_state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineUpdateMetadataRequest {
    pub machine_id: String,
    pub metadata: String,
    pub expected_version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineUpdateStateRequest {
    pub machine_id: String,
    pub daemon_state: String,
    pub expected_version: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineAlive {
    pub machine_id: String,
    pub time: i64,
}

/// Ack of `update-metadata` / `update-state` / `machine-update-*`. The value field name varies
/// (`metadata`, `agentState`, `daemonState`), so it is read with [`CasAck::value`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CasAck {
    /// 'success' | 'version-mismatch' | 'error'
    pub result: String,
    #[serde(default)]
    pub version: Option<u64>,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CasOutcome {
    /// Stored at `version`; `value` is the encrypted value the server now holds.
    Success { version: u64, value: Option<String> },
    /// Our expected version was stale; adopt the server copy and retry.
    VersionMismatch { version: u64, value: Option<String> },
    Error,
}

impl CasAck {
    pub fn outcome(&self, field: &str) -> CasOutcome {
        let value = self.fields.get(field).and_then(Value::as_str).map(str::to_owned);
        match (self.result.as_str(), self.version) {
            ("success", Some(version)) => CasOutcome::Success { version, value },
            ("version-mismatch", Some(version)) => CasOutcome::VersionMismatch { version, value },
            _ => CasOutcome::Error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcMethod {
    pub method: String,
}

/// Incoming `rpc-request` (answered via ack with a bare base64 string).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcRequest {
    pub method: String,
    pub params: String,
}

/// `rpc-call` (client -> another client's handler) ack.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcCallResponse {
    pub ok: bool,
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RpcErrorEvent {
    #[serde(rename = "type")]
    pub kind: String,
    pub error: String,
}

/// `usage-report`
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    pub key: String,
    pub session_id: String,
    pub tokens: Map<String, Value>,
    pub cost: Map<String, Value>,
}

/// `ephemeral` activity broadcast.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ephemeral {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

/// Method name as registered on the socket: `"<scopeId>:<name>"`.
pub fn rpc_method(scope_id: &str, name: &str) -> String {
    format!("{scope_id}:{name}")
}
