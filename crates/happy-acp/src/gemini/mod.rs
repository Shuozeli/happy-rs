//! Gemini CLI over ACP: `agent/factories/gemini.ts`, `gemini/*`, `commands/connect/authenticateGemini.ts`
//! and the `happy gemini ...` subcommands of `index.ts`.

pub mod cli;
pub mod config;
pub mod connect;
pub mod display;
pub mod run;
pub mod utils;

use std::path::PathBuf;
use std::sync::Arc;

use crate::backend::{AcpBackend, AcpBackendOptions, AcpPermissionHandler, McpServerSpec};
use crate::transport::GeminiTransport;
use config::{
    determine_gemini_model, gemini_model_source, read_gemini_local_config, GeminiLocalConfig,
    ModelChoice, GEMINI_API_KEY_ENV, GEMINI_MODEL_ENV, GOOGLE_API_KEY_ENV,
};

/// `GeminiBackendOptions`.
#[derive(Clone, Default)]
pub struct GeminiBackendOptions {
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub api_key: Option<String>,
    pub cloud_token: Option<String>,
    pub current_user_email: Option<String>,
    pub model: Option<ModelChoice>,
    pub mcp_servers: Vec<McpServerSpec>,
    pub permission_handler: Option<Arc<dyn AcpPermissionHandler>>,
    /// `gemini` binary (TS hardcodes `'gemini'`).
    pub command: Option<String>,
    pub client_version: String,
    /// Pre-read local config (`None` = read `~/.gemini` now, like TS).
    pub local_config: Option<GeminiLocalConfig>,
}

/// `GeminiBackendResult`.
pub struct GeminiBackendResult {
    pub backend: AcpBackend,
    pub model: String,
    pub model_source: &'static str,
}

/// `createGeminiBackend`.
pub fn create_gemini_backend(o: GeminiBackendOptions) -> GeminiBackendResult {
    let local = o
        .local_config
        .clone()
        .unwrap_or_else(read_gemini_local_config);
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let api_key = o
        .cloud_token
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| local.token.clone())
        .or_else(|| env(GEMINI_API_KEY_ENV))
        .or_else(|| env(GOOGLE_API_KEY_ENV))
        .or_else(|| o.api_key.clone().filter(|s| !s.is_empty()));
    if api_key.is_none() {
        crate::debug!("[Gemini] No API key found. Run 'happy connect gemini' to authenticate via Google OAuth, or set {GEMINI_API_KEY_ENV} environment variable.");
    }
    let choice = o.model.clone().unwrap_or(ModelChoice::Unset);
    let model = determine_gemini_model(&choice, &local);
    let mut project = None;
    if let Some(p) = &local.google_cloud_project {
        match &local.google_cloud_project_email {
            None => project = Some(p.clone()),
            Some(stored) if Some(stored) == o.current_user_email.as_ref() => project = Some(p.clone()),
            Some(stored) => crate::debug!("[Gemini] Skipping stored Google Cloud Project (stored for {stored}, current user is {})", o.current_user_email.as_deref().unwrap_or("unknown")),
        }
    }
    let mut env_vars = o.env.clone();
    if let Some(k) = &api_key {
        env_vars.push((GEMINI_API_KEY_ENV.into(), k.clone()));
        env_vars.push((GOOGLE_API_KEY_ENV.into(), k.clone()));
    }
    env_vars.push((GEMINI_MODEL_ENV.into(), model.clone()));
    if let Some(p) = project {
        env_vars.push(("GOOGLE_CLOUD_PROJECT".into(), p.clone()));
        env_vars.push(("GOOGLE_CLOUD_PROJECT_ID".into(), p));
    }
    env_vars.push(("NODE_ENV".into(), "production".into()));
    env_vars.push(("DEBUG".into(), String::new()));
    let mut opts = AcpBackendOptions::new(
        "gemini",
        o.cwd.clone(),
        o.command.clone().unwrap_or_else(|| "gemini".into()),
        vec!["--experimental-acp".into()],
    );
    opts.env = env_vars;
    opts.mcp_servers = o.mcp_servers.clone();
    opts.permission_handler = o.permission_handler.clone();
    opts.transport = Arc::new(GeminiTransport);
    opts.has_change_title_instruction = Some(Arc::new(utils::gemini_change_title_detector));
    opts.client_version = o.client_version.clone();
    let model_source = gemini_model_source(&choice, &local);
    crate::debug!("[Gemini] Creating ACP backend: cwd={} model={model} ({model_source}) hasApiKey={} mcpServers={}", o.cwd.display(), api_key.is_some(), o.mcp_servers.len());
    GeminiBackendResult {
        backend: AcpBackend::new(opts),
        model,
        model_source,
    }
}
