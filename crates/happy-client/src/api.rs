//! `api/api.ts` + `api/auth.ts` + `ui/auth.ts` (non-UI parts): REST client, session/machine
//! creation, archive, vendor tokens, terminal (QR / web) authentication.

use std::time::Duration;

use happy_protocol::api::*;
use happy_protocol::crypto::{self, EncryptionKey, Variant};
use happy_protocol::state::{AgentState, DaemonState, MachineMetadata, Metadata};
use happy_protocol::b64;
use serde_json::{json, Value};

use crate::config::Config;
use crate::persistence::{self, CredentialKeys, Credentials};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("network error: {0}")]
    Network(String),
    #[error("server returned {status}: {body}")]
    Status { status: u16, body: String },
    #[error("invalid response: {0}")]
    Invalid(String),
}

impl ApiError {
    /// TS treats network errors, 404 and 5xx on create as "offline, retry later".
    pub fn is_offline(&self) -> bool {
        match self {
            ApiError::Network(_) => true,
            ApiError::Status { status, .. } => *status == 404 || *status >= 500,
            _ => false,
        }
    }
}

/// A session as held by the CLI (`api/types.ts Session`).
#[derive(Debug, Clone)]
pub struct Session {
    pub id: String,
    pub seq: u64,
    pub key: EncryptionKey,
    pub metadata: Metadata,
    pub metadata_version: u64,
    pub agent_state: Option<AgentState>,
    pub agent_state_version: u64,
}

#[derive(Debug, Clone)]
pub struct Machine {
    pub id: String,
    pub key: EncryptionKey,
    pub metadata: Option<MachineMetadata>,
    pub metadata_version: u64,
    pub daemon_state: Option<DaemonState>,
    pub daemon_state_version: u64,
}

#[derive(Clone)]
pub struct ApiClient {
    pub cfg: Config,
    pub creds: Credentials,
    pub http: reqwest::Client,
}

pub(crate) async fn check(resp: Result<reqwest::Response, reqwest::Error>) -> Result<reqwest::Response, ApiError> {
    let resp = resp.map_err(|e| ApiError::Network(e.to_string()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        let body = resp.text().await.unwrap_or_default();
        return Err(ApiError::Status { status, body });
    }
    Ok(resp)
}

pub(crate) async fn json<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T, ApiError> {
    resp.json().await.map_err(|e| ApiError::Invalid(e.to_string()))
}

impl ApiClient {
    pub fn new(cfg: Config, creds: Credentials) -> Self {
        Self { cfg, creds, http: reqwest::Client::new() }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.server_url)
    }

    pub(crate) fn authed(&self, rb: reqwest::RequestBuilder, client: &str) -> reqwest::RequestBuilder {
        rb.bearer_auth(&self.creds.token).header("Content-Type", "application/json").header("X-Happy-Client", self.cfg.client_header(client))
    }

    /// `getOrCreateSession`: new random dataKey (wrapped for the account) or the legacy secret.
    /// `Ok(None)` = offline (network error, 404, 5xx), like TS.
    pub async fn get_or_create_session(&self, tag: &str, metadata: &Metadata, state: Option<&AgentState>) -> Result<Option<Session>, ApiError> {
        let (key, dek) = match &self.creds.keys {
            CredentialKeys::DataKey { public_key, .. } => {
                let key = EncryptionKey::random_data_key();
                let dek = b64::encode(&crypto::wrap_data_key(&key.key, public_key));
                (key, Some(dek))
            }
            CredentialKeys::Legacy { secret } => (EncryptionKey::new(*secret, Variant::Legacy), None),
        };
        let body = CreateSessionRequest {
            tag: tag.to_owned(),
            metadata: key.encrypt_b64(metadata),
            agent_state: state.map(|s| key.encrypt_b64(s)),
            data_encryption_key: dek,
        };
        let res = check(self.authed(self.http.post(self.url("/v1/sessions")), "cli-coding-session").timeout(Duration::from_secs(60)).json(&body).send().await).await;
        let resp = match res {
            Ok(r) => r,
            Err(e) if e.is_offline() => return Ok(None),
            Err(e) => return Err(e),
        };
        let raw: CreateSessionResponse = json(resp).await?;
        let s = raw.session;
        Ok(Some(Session {
            id: s.id,
            seq: s.seq,
            metadata: key.decrypt_b64(&s.metadata).ok_or_else(|| ApiError::Invalid("session already exists with a different key (tag reused)".into()))?,
            metadata_version: s.metadata_version,
            agent_state: s.agent_state.as_deref().and_then(|c| key.decrypt_b64(c)),
            agent_state_version: s.agent_state_version,
            key,
        }))
    }

    fn machine_key(&self) -> (EncryptionKey, Option<String>) {
        match &self.creds.keys {
            CredentialKeys::DataKey { public_key, machine_key } => {
                (EncryptionKey::new(*machine_key, Variant::DataKey), Some(b64::encode(&crypto::wrap_data_key(machine_key, public_key))))
            }
            CredentialKeys::Legacy { secret } => (EncryptionKey::new(*secret, Variant::Legacy), None),
        }
    }

    /// `getOrCreateMachine`. On offline/403/409 errors returns the local minimal machine (TS
    /// `createMinimalMachine`); `rejected` reports 403/409 (machine id owned by another account).
    pub async fn get_or_create_machine(&self, machine_id: &str, metadata: &MachineMetadata, daemon_state: Option<&DaemonState>) -> Result<(Machine, Option<ApiError>), ApiError> {
        let (key, dek) = self.machine_key();
        let minimal = Machine { id: machine_id.to_owned(), key: key.clone(), metadata: Some(metadata.clone()), metadata_version: 0, daemon_state: daemon_state.cloned(), daemon_state_version: 0 };
        let body = CreateMachineRequest {
            id: machine_id.to_owned(),
            metadata: key.encrypt_b64(metadata),
            daemon_state: daemon_state.map(|d| key.encrypt_b64(d)),
            data_encryption_key: dek,
        };
        let res = check(self.authed(self.http.post(self.url("/v1/machines")), "cli-coding-session").timeout(Duration::from_secs(60)).json(&body).send().await).await;
        match res {
            Ok(r) => {
                let raw: CreateMachineResponse = json(r).await?;
                let m = raw.machine;
                Ok((
                    Machine {
                        id: m.id,
                        metadata: m.metadata.as_deref().and_then(|c| key.decrypt_b64(c)),
                        metadata_version: m.metadata_version,
                        daemon_state: m.daemon_state.as_deref().and_then(|c| key.decrypt_b64(c)),
                        daemon_state_version: m.daemon_state_version,
                        key,
                    },
                    None,
                ))
            }
            Err(e @ ApiError::Network(_)) => Ok((minimal, Some(e))),
            Err(e @ ApiError::Status { status, .. }) if status == 403 || status == 409 || status == 404 || status >= 500 => Ok((minimal, Some(e))),
            Err(e) => Err(e),
        }
    }

    /// `POST /v1/sessions/:id/archive` (3s timeout).
    pub async fn archive_session(&self, session_id: &str) -> Result<(), ApiError> {
        check(self.authed(self.http.post(self.url(&format!("/v1/sessions/{session_id}/archive"))), "cli-coding-session").timeout(Duration::from_secs(3)).json(&json!({})).send().await).await.map(drop)
    }

    /// `registerVendorToken(vendor, apiKey)`: token is sent as a JSON string.
    pub async fn register_vendor_token(&self, vendor: &str, api_key: &Value) -> Result<(), ApiError> {
        let body = VendorTokenRequest { token: api_key.to_string() };
        check(self.authed(self.http.post(self.url(&format!("/v1/connect/{vendor}/register"))), "cli-coding-session").timeout(Duration::from_secs(5)).json(&body).send().await).await.map(drop)
    }

    /// `getVendorToken(vendor)`: `None` on 404.
    pub async fn get_vendor_token(&self, vendor: &str) -> Result<Option<Value>, ApiError> {
        match check(self.authed(self.http.get(self.url(&format!("/v1/connect/{vendor}/token"))), "cli-coding-session").timeout(Duration::from_secs(5)).send().await).await {
            Ok(r) => {
                let v: Value = json(r).await?;
                let token = v.get("token").cloned().unwrap_or(Value::Null);
                Ok(match token {
                    Value::String(s) => Some(serde_json::from_str(&s).unwrap_or(Value::String(s))),
                    Value::Null => None,
                    other => Some(other),
                })
            }
            Err(ApiError::Status { status: 404, .. }) => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// `POST /v1/auth` with an ed25519 challenge signed by the legacy secret (`authGetToken`).
pub async fn auth_get_token(cfg: &Config, secret: &[u8; 32]) -> Result<String, ApiError> {
    let c = crypto::auth_challenge(secret);
    let body = AuthRequest { challenge: b64::encode(&c.challenge), public_key: b64::encode(&c.public_key), signature: b64::encode(&c.signature) };
    let r = check(reqwest::Client::new().post(format!("{}/v1/auth", cfg.server_url)).header("X-Happy-Client", cfg.client_header("cli")).json(&body).send().await).await?;
    let a: AuthResponse = json(r).await?;
    match (a.success, a.token) {
        (true, Some(t)) => Ok(t),
        _ => Err(ApiError::Invalid("Authentication failed".into())),
    }
}

/// Terminal authentication request (`doAuth`): the app approves it by scanning the QR code or
/// via the web URL, then encrypts the account key for our ephemeral public key.
pub struct TerminalAuth {
    cfg: Config,
    secret: [u8; 32],
    pub public_key: [u8; 32],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthPoll {
    Pending,
    Authorized(Credentials),
}

impl TerminalAuth {
    /// Create the keypair and register the request (`POST /v1/auth/request`, `supportsV2`).
    pub async fn start(cfg: &Config) -> Result<Self, ApiError> {
        let secret: [u8; 32] = crypto::random_array();
        let public_key = *crypto_box::SecretKey::from(secret).public_key().as_bytes();
        let me = Self { cfg: cfg.clone(), secret, public_key };
        me.request().await?;
        Ok(me)
    }

    async fn request(&self) -> Result<Value, ApiError> {
        let r = check(
            reqwest::Client::new()
                .post(format!("{}/v1/auth/request", self.cfg.server_url))
                .header("X-Happy-Client", self.cfg.client_header("cli"))
                .json(&json!({ "publicKey": b64::encode(&self.public_key), "supportsV2": true }))
                .send()
                .await,
        )
        .await?;
        json(r).await
    }

    /// QR payload for the mobile app.
    pub fn mobile_url(&self) -> String {
        format!("happy://terminal?{}", b64::encode_url(&self.public_key))
    }

    /// Browser URL (`generateWebAuthUrl`).
    pub fn web_url(&self) -> String {
        format!("{}/terminal/connect#key={}", self.cfg.webapp_url, b64::encode_url(&self.public_key))
    }

    /// One poll (TS polls every 1s). On success the credentials are written to `access.key`.
    pub async fn poll(&self) -> Result<AuthPoll, ApiError> {
        let v = self.request().await?;
        if v["state"] != "authorized" {
            return Ok(AuthPoll::Pending);
        }
        let token = v["token"].as_str().ok_or_else(|| ApiError::Invalid("missing token".into()))?.to_owned();
        let bundle = b64::decode(v["response"].as_str().unwrap_or_default()).map_err(|e| ApiError::Invalid(e.to_string()))?;
        let plain = crypto::open_sealed(&bundle, &self.secret).ok_or_else(|| ApiError::Invalid("Failed to decrypt response".into()))?;
        let creds = if plain.len() == 32 {
            Credentials { token, keys: CredentialKeys::Legacy { secret: plain.try_into().unwrap() } }
        } else if plain.first() == Some(&0) && plain.len() >= 33 {
            Credentials { token, keys: CredentialKeys::DataKey { public_key: plain[1..33].try_into().unwrap(), machine_key: crypto::random_array() } }
        } else {
            return Err(ApiError::Invalid("Failed to decrypt response".into()));
        };
        persistence::write_credentials(&self.cfg, &creds).map_err(|e| ApiError::Invalid(e.to_string()))?;
        Ok(AuthPoll::Authorized(creds))
    }

    /// Poll every second until authorized.
    pub async fn wait(&self) -> Result<Credentials, ApiError> {
        loop {
            if let AuthPoll::Authorized(c) = self.poll().await? {
                return Ok(c);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// `authAndSetupMachineIfNeeded` without the UI: ensure a machine id (new one after a fresh auth).
pub async fn ensure_machine_id(cfg: &Config, new_auth: bool) -> Result<String, crate::persistence::SettingsError> {
    let s = persistence::update_settings(cfg, |mut s| {
        if new_auth || s.machine_id.is_none() {
            s.machine_id = Some(uuid::Uuid::new_v4().to_string());
        }
        s
    })
    .await?;
    Ok(s.machine_id.unwrap())
}
