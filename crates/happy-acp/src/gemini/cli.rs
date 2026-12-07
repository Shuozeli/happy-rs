//! `happy gemini model set|get` and `happy gemini project set|get` (index.ts).

use std::path::PathBuf;

use happy_client::{ApiClient, Config};
use serde_json::Value;

use super::config::{
    decode_jwt_payload, read_gemini_local_config_at, save_google_cloud_project_to_config,
    GeminiPaths,
};
use crate::cli::GeminiCommand;

pub const VALID_MODELS: &[&str] = &[
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
];

/// Runs a non-`Run` [`GeminiCommand`]; returns the exit code (`None` for `Run`).
pub async fn run_subcommand(cfg: &Config, cmd: &GeminiCommand, paths: &GeminiPaths) -> Option<i32> {
    Some(match cmd {
        GeminiCommand::Run { .. } => return None,
        GeminiCommand::ModelSet(m) => model_set(paths, m),
        GeminiCommand::ModelGet => model_get(paths),
        GeminiCommand::ProjectSet(p) => project_set(cfg, paths, p).await,
        GeminiCommand::ProjectGet => project_get(paths),
        GeminiCommand::ProjectHelp => {
            println!("Usage: happy gemini project <command>\n\nCommands:\n  set <project-id>   Set Google Cloud Project ID\n  get                Show current Google Cloud Project ID\n\nGoogle Workspace accounts require a Google Cloud Project.\nIf you see \"Authentication required\" error, set your project ID.\n\nGuide: https://goo.gle/gemini-cli-auth-docs#workspace-gca");
            0
        }
    })
}

fn model_set(paths: &GeminiPaths, model: &str) -> i32 {
    if !VALID_MODELS.contains(&model) {
        eprintln!("Invalid model: {model}");
        eprintln!("Available models: {}", VALID_MODELS.join(", "));
        return 1;
    }
    let r = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(paths.config_dir())?;
        let mut c: serde_json::Map<String, Value> = std::fs::read_to_string(paths.config_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        c.insert("model".into(), Value::String(model.into()));
        std::fs::write(
            paths.config_file(),
            serde_json::to_string_pretty(&Value::Object(c)).unwrap(),
        )
    })();
    match r {
        Ok(()) => {
            println!("✓ Model set to: {model}");
            println!("  Config saved to: {}", paths.config_file().display());
            println!("  This model will be used in future sessions.");
            0
        }
        Err(e) => {
            eprintln!("Failed to save model configuration: {e}");
            1
        }
    }
}

fn model_get(paths: &GeminiPaths) -> i32 {
    let candidates: [PathBuf; 2] = [
        paths.config_file(),
        paths
            .home
            .join(".config")
            .join("gemini")
            .join("config.json"),
    ];
    let mut model = None;
    for p in candidates {
        let Some(v) = std::fs::read_to_string(&p)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        else {
            continue;
        };
        model = [&v["model"], &v["GEMINI_MODEL"]]
            .into_iter()
            .find(|x| session_mappers::js::truthy(Some(x)))
            .map(|x| {
                x.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| x.to_string())
            });
        if model.is_some() {
            break;
        }
    }
    match (
        model,
        std::env::var("GEMINI_MODEL").ok().filter(|v| !v.is_empty()),
    ) {
        (Some(m), _) => println!("Current model: {m}"),
        (None, Some(e)) => println!("Current model: {e} (from GEMINI_MODEL env var)"),
        (None, None) => println!("Current model: gemini-2.5-pro (default)"),
    }
    0
}

async fn project_set(cfg: &Config, paths: &GeminiPaths, project: &str) -> i32 {
    let mut email = None;
    if let Some(creds) = happy_client::persistence::read_credentials(cfg) {
        let api = ApiClient::new(cfg.clone(), creds);
        if let Ok(Some(v)) = api.get_vendor_token("gemini").await {
            if let Some(id) = v["oauth"]["id_token"].as_str() {
                email = decode_jwt_payload(id).and_then(|p| p["email"].as_str().map(str::to_owned));
            }
        }
    }
    match save_google_cloud_project_to_config(paths, project, email.as_deref()) {
        Ok(()) => {
            println!("✓ Google Cloud Project set to: {project}");
            if let Some(e) = &email {
                println!("  Linked to account: {e}");
            }
            println!("  This project will be used for Google Workspace accounts.");
            0
        }
        Err(e) => {
            eprintln!("Failed to save project configuration: {e}");
            1
        }
    }
}

fn project_get(paths: &GeminiPaths) -> i32 {
    let c = read_gemini_local_config_at(paths, true);
    if let Some(p) = &c.google_cloud_project {
        println!("Current Google Cloud Project: {p}");
        match &c.google_cloud_project_email {
            Some(e) => println!("  Linked to account: {e}"),
            None => println!("  Applies to: all accounts (global)"),
        }
    } else if let Some(p) = std::env::var("GOOGLE_CLOUD_PROJECT")
        .ok()
        .filter(|v| !v.is_empty())
    {
        println!("Current Google Cloud Project: {p} (from env var)");
    } else {
        println!("No Google Cloud Project configured.\n\nIf you see \"Authentication required\" error, you may need to set a project:\n  happy gemini project set <your-project-id>\n\nThis is required for Google Workspace accounts.\nGuide: https://goo.gle/gemini-cli-auth-docs#workspace-gca");
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn model_and_project() {
        let d = tempfile::tempdir().unwrap();
        let paths = GeminiPaths {
            home: d.path().into(),
        };
        let cfg = Config::new(d.path().join("happy"), "http://127.0.0.1:1", "1.0.0");
        assert_eq!(
            run_subcommand(&cfg, &GeminiCommand::ModelSet("nope".into()), &paths).await,
            Some(1)
        );
        assert_eq!(
            run_subcommand(
                &cfg,
                &GeminiCommand::ModelSet("gemini-2.5-flash".into()),
                &paths
            )
            .await,
            Some(0)
        );
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(v["model"], "gemini-2.5-flash");
        assert_eq!(
            run_subcommand(&cfg, &GeminiCommand::ProjectSet("proj-1".into()), &paths).await,
            Some(0)
        );
        let v: Value =
            serde_json::from_str(&std::fs::read_to_string(paths.config_file()).unwrap()).unwrap();
        assert_eq!(
            (v["model"].as_str(), v["googleCloudProject"].as_str()),
            (Some("gemini-2.5-flash"), Some("proj-1"))
        );
        assert_eq!(
            run_subcommand(&cfg, &GeminiCommand::Run { started_by: None }, &paths).await,
            None
        );
    }
}
