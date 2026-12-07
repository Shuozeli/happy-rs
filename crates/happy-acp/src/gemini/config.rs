//! `gemini/constants.ts` + `gemini/utils/config.ts`: local Gemini CLI config (token, model,
//! Google Cloud project) and model resolution.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

pub const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";
pub const GOOGLE_API_KEY_ENV: &str = "GOOGLE_API_KEY";
pub const GEMINI_MODEL_ENV: &str = "GEMINI_MODEL";
pub const DEFAULT_GEMINI_MODEL: &str = "gemini-2.5-pro";

/// `CHANGE_TITLE_INSTRUCTION` (after `trimIdent`).
pub const CHANGE_TITLE_INSTRUCTION: &str = "Based on this message, call functions.happy__change_title to change chat session title that would represent the current task. If chat idea would change dramatically - call this function again to update the title.";

/// `GeminiLocalConfig`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeminiLocalConfig {
    pub token: Option<String>,
    pub model: Option<String>,
    pub google_cloud_project: Option<String>,
    pub google_cloud_project_email: Option<String>,
}

/// Where the user's home is (`os.homedir()`), overridable for tests.
#[derive(Debug, Clone)]
pub struct GeminiPaths {
    pub home: PathBuf,
}

impl Default for GeminiPaths {
    fn default() -> Self {
        Self {
            home: happy_client::config::home_dir(),
        }
    }
}

impl GeminiPaths {
    pub fn config_dir(&self) -> PathBuf {
        self.home.join(".gemini")
    }
    pub fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.json")
    }
    pub fn oauth_creds_file(&self) -> PathBuf {
        self.config_dir().join("oauth_creds.json")
    }
    fn candidates(&self) -> [PathBuf; 5] {
        let h = &self.home;
        [
            h.join(".gemini").join("oauth_creds.json"),
            h.join(".gemini").join("config.json"),
            h.join(".config").join("gemini").join("config.json"),
            h.join(".gemini").join("auth.json"),
            h.join(".config").join("gemini").join("auth.json"),
        ]
    }
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

/// First truthy string among `keys` (`a || b || c` with a `typeof === 'string'` check after).
fn first_truthy_str(config: &Value, keys: &[&str]) -> Option<String> {
    let v = keys
        .iter()
        .map(|k| config.get(*k))
        .find(|v| session_mappers::js::truthy(*v))
        .flatten()?;
    v.as_str().map(str::to_owned)
}

/// `readGeminiLocalConfig()`. `gcloud` is only consulted when `use_gcloud` (it shells out).
pub fn read_gemini_local_config_at(paths: &GeminiPaths, use_gcloud: bool) -> GeminiLocalConfig {
    let mut c = GeminiLocalConfig::default();
    for p in paths.candidates() {
        if !p.exists() {
            continue;
        }
        let Ok(config) = std::fs::read_to_string(&p)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()))
        else {
            crate::debug!("[Gemini] Failed to read config from {}", p.display());
            continue;
        };
        if c.token.is_none() {
            if let Some(t) = first_truthy_str(
                &config,
                &["access_token", "token", "apiKey", "GEMINI_API_KEY"],
            ) {
                crate::debug!("[Gemini] Found token in {}", p.display());
                c.token = Some(t);
            }
        }
        if c.model.is_none() {
            if let Some(m) = first_truthy_str(&config, &["model", "GEMINI_MODEL"]) {
                crate::debug!("[Gemini] Found model in {}: {m}", p.display());
                c.model = Some(m);
            }
        }
        if c.google_cloud_project.is_none() {
            if let Some(proj) = first_truthy_str(
                &config,
                &["googleCloudProject", "google_cloud_project", "projectId"],
            ) {
                c.google_cloud_project = Some(proj);
                if let Some(Value::String(e)) = config.get("googleCloudProjectEmail") {
                    c.google_cloud_project_email = Some(e.clone());
                }
            }
        }
    }
    if c.token.is_none() && use_gcloud {
        if let Some(t) = gcloud_token() {
            crate::debug!("[Gemini] Found token via gcloud Application Default Credentials");
            c.token = Some(t);
        }
    }
    if c.google_cloud_project.is_none() {
        if let Some(p) =
            env_nonempty("GOOGLE_CLOUD_PROJECT").or_else(|| env_nonempty("GOOGLE_CLOUD_PROJECT_ID"))
        {
            c.google_cloud_project = Some(p);
            c.google_cloud_project_email = None;
        }
    }
    c
}

fn gcloud_token() -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("gcloud")
        .args(["auth", "application-default", "print-access-token"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() > deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    let mut out = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut()?, &mut out).ok()?;
    Some(out.trim().to_owned()).filter(|t| !t.is_empty())
}

pub fn read_gemini_local_config() -> GeminiLocalConfig {
    read_gemini_local_config_at(&GeminiPaths::default(), true)
}

/// Explicit model choice for [`determine_gemini_model`]: `undefined` / `null` / a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelChoice {
    /// `undefined`: env > local config > default.
    Unset,
    /// `null`: env > default (skip local config).
    Reset,
    Explicit(String),
}

/// `determineGeminiModel`.
pub fn determine_gemini_model(explicit: &ModelChoice, local: &GeminiLocalConfig) -> String {
    match explicit {
        ModelChoice::Explicit(m) => m.clone(),
        ModelChoice::Reset => {
            env_nonempty(GEMINI_MODEL_ENV).unwrap_or_else(|| DEFAULT_GEMINI_MODEL.into())
        }
        ModelChoice::Unset => env_nonempty(GEMINI_MODEL_ENV)
            .or_else(|| local.model.clone().filter(|m| !m.is_empty()))
            .unwrap_or_else(|| DEFAULT_GEMINI_MODEL.into()),
    }
}

/// `getGeminiModelSource`.
pub fn gemini_model_source(explicit: &ModelChoice, local: &GeminiLocalConfig) -> &'static str {
    if matches!(explicit, ModelChoice::Explicit(_)) {
        "explicit"
    } else if env_nonempty(GEMINI_MODEL_ENV).is_some() {
        "env-var"
    } else if local.model.as_deref().is_some_and(|m| !m.is_empty()) {
        "local-config"
    } else {
        "default"
    }
}

/// `getInitialGeminiModel`.
pub fn initial_gemini_model(local: &GeminiLocalConfig) -> String {
    determine_gemini_model(&ModelChoice::Unset, local)
}

fn read_json_object(p: &Path) -> Map<String, Value> {
    std::fs::read_to_string(p)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| match v {
            Value::Object(o) => Some(o),
            _ => None,
        })
        .unwrap_or_default()
}

/// `JSON.stringify(config, null, 2)`.
fn write_pretty(p: &Path, v: &Value) -> std::io::Result<()> {
    std::fs::write(p, serde_json::to_string_pretty(v).unwrap())
}

/// `saveGeminiModelToConfig` (errors are logged, not returned).
pub fn save_gemini_model_to_config(paths: &GeminiPaths, model: &str) {
    let r = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(paths.config_dir())?;
        let mut c = read_json_object(&paths.config_file());
        c.insert("model".into(), Value::String(model.into()));
        write_pretty(&paths.config_file(), &Value::Object(c))
    })();
    match r {
        Ok(()) => crate::debug!(
            "[Gemini] Saved model \"{model}\" to {}",
            paths.config_file().display()
        ),
        Err(e) => crate::debug!("[Gemini] Failed to save model to config: {e}"),
    }
}

/// `saveGoogleCloudProjectToConfig`.
pub fn save_google_cloud_project_to_config(
    paths: &GeminiPaths,
    project_id: &str,
    email: Option<&str>,
) -> std::io::Result<()> {
    std::fs::create_dir_all(paths.config_dir())?;
    let mut c = read_json_object(&paths.config_file());
    c.insert(
        "googleCloudProject".into(),
        Value::String(project_id.into()),
    );
    if let Some(e) = email.filter(|e| !e.is_empty()) {
        c.insert("googleCloudProjectEmail".into(), Value::String(e.into()));
    }
    write_pretty(&paths.config_file(), &Value::Object(c))
}

/// `decodeJwtPayload` (`commands/connect/utils.ts`).
pub fn decode_jwt_payload(token: &str) -> Option<Value> {
    use base64::Engine;
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(parts[1].trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_config_and_model() {
        let d = tempfile::tempdir().unwrap();
        let paths = GeminiPaths {
            home: d.path().into(),
        };
        assert_eq!(read_gemini_local_config_at(&paths, false).token, None);
        std::fs::create_dir_all(paths.config_dir()).unwrap();
        std::fs::write(
            paths.oauth_creds_file(),
            r#"{"access_token":"tok","model":""}"#,
        )
        .unwrap();
        std::fs::write(
            paths.config_file(),
            r#"{"model":"gemini-2.5-flash","projectId":"p1","googleCloudProjectEmail":"a@b"}"#,
        )
        .unwrap();
        let c = read_gemini_local_config_at(&paths, false);
        assert_eq!(c.token.as_deref(), Some("tok"));
        assert_eq!(c.model.as_deref(), Some("gemini-2.5-flash"));
        assert_eq!(c.google_cloud_project.as_deref(), Some("p1"));
        assert_eq!(c.google_cloud_project_email.as_deref(), Some("a@b"));
        if std::env::var(GEMINI_MODEL_ENV).is_err() {
            assert_eq!(
                determine_gemini_model(&ModelChoice::Unset, &c),
                "gemini-2.5-flash"
            );
            assert_eq!(
                determine_gemini_model(&ModelChoice::Reset, &c),
                DEFAULT_GEMINI_MODEL
            );
            assert_eq!(gemini_model_source(&ModelChoice::Unset, &c), "local-config");
        }
        assert_eq!(
            determine_gemini_model(&ModelChoice::Explicit("x".into()), &c),
            "x"
        );
        save_gemini_model_to_config(&paths, "gemini-2.5-flash-lite");
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(v["model"], "gemini-2.5-flash-lite");
        assert_eq!(v["projectId"], "p1");
        save_google_cloud_project_to_config(&paths, "proj", Some("me@x")).unwrap();
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(
            (
                v["googleCloudProject"].as_str(),
                v["googleCloudProjectEmail"].as_str()
            ),
            (Some("proj"), Some("me@x"))
        );
    }

    #[test]
    fn jwt() {
        use base64::Engine;
        let p = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"email":"a@b.c"}"#);
        assert_eq!(
            decode_jwt_payload(&format!("h.{p}.s")).unwrap()["email"],
            "a@b.c"
        );
        assert!(decode_jwt_payload("a.b").is_none());
    }
}
