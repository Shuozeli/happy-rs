//! The Rust option mapping must produce exactly what the TS SDK sends: argv, env, initialize.
//! Fixture: `tests/ts/ts_capture.json` from `tsx tests/ts/capture.mts <happy root>` (same cases).

use std::collections::BTreeMap;
use std::sync::Arc;

use claude_agent::hooks::{HookCallback, HookEvent, HookMatcher};
use claude_agent::*;
use serde_json::{json, Map, Value};

fn ts() -> Value {
    serde_json::from_str(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/ts/ts_capture.json")).unwrap()).unwrap()
}

fn noop() -> HookCallback {
    Arc::new(|_, _, _| Box::pin(async { json!({}) }))
}

fn cases() -> Vec<(&'static str, Options)> {
    let base = || Options { path_to_claude_code_executable: Some("/fake/claude".into()), ..Default::default() };
    let allow: CanUseToolFn = Arc::new(|_, _| Box::pin(async { Ok(PermissionResult::allow()) }));
    let tools_server = SdkMcpServer::new("tools", "1.0.0", vec![SdkTool::new("add", "Add", json!({"type": "object"}), |_| async { ToolResult::text("") })]);
    let mut mcp = BTreeMap::new();
    mcp.insert("fs".to_string(), McpServerConfig::Stdio { command: "mcp-fs".into(), args: vec!["--root".into(), "/".into()], env: Map::new() });
    let mut headers = Map::new();
    headers.insert("A".into(), json!("b"));
    mcp.insert("web".to_string(), McpServerConfig::Http { url: "http://127.0.0.1:9/mcp".into(), headers });
    mcp.insert("tools".to_string(), McpServerConfig::Sdk(tools_server));
    let mut hooks = BTreeMap::new();
    hooks.insert(HookEvent::PreToolUse, vec![HookMatcher { matcher: Some("Bash".into()), hooks: vec![noop(), noop()], timeout: Some(5) }]);
    hooks.insert(HookEvent::Stop, vec![HookMatcher { matcher: None, hooks: vec![noop()], timeout: None }]);
    let extra = vec![("foo-bar".to_string(), Some("x".to_string())), ("flag".to_string(), None)];
    let mut env = BTreeMap::new();
    env.insert("ONLY".to_string(), "1".to_string());
    env.insert("NODE_OPTIONS".to_string(), "x".to_string());
    env.insert("DEBUG".to_string(), "1".to_string());
    vec![
        ("minimal", base()),
        (
            "common",
            Options {
                model: Some("opus".into()),
                fallback_model: Some("sonnet".into()),
                effort: Some(Effort::High),
                max_turns: Some(3),
                max_budget_usd: Some(1.5),
                allowed_tools: vec!["Read".into(), "Bash(ls:*)".into()],
                disallowed_tools: vec!["Write".into()],
                tools: Some(Tools::List(vec!["Read".into(), "Bash".into()])),
                resume: Some("abc".into()),
                permission_mode: Some(PermissionMode::Plan),
                can_use_tool: Some(allow),
                cwd: Some("/tmp".into()),
                ..base()
            },
        ),
        ("thinking_adaptive", Options { thinking: Some(Thinking::Adaptive { display: Some("summarized".into()) }), ..base() }),
        ("thinking_budget", Options { thinking: Some(Thinking::Enabled { budget_tokens: Some(2048), display: None }), ..base() }),
        ("max_thinking_zero", Options { max_thinking_tokens: Some(0), ..base() }),
        ("prompt_custom", Options { system_prompt: SystemPrompt::Custom("You are terse.".into()), ..base() }),
        ("prompt_preset", Options { system_prompt: SystemPrompt::Preset { append: Some("Extra rules".into()), exclude_dynamic_sections: Some(true) }, ..base() }),
        ("prompt_parts", Options { system_prompt: SystemPrompt::Parts(vec!["a".into(), "b".into()]), ..base() }),
        ("mcp", Options { mcp_servers: mcp, ..base() }),
        ("sandbox_settings", Options { sandbox: Some(json!({"enabled": true})), settings: Some(Settings::Object(json!({"model": "x"}))), ..base() }),
        (
            "skills_agents_hooks",
            Options {
                skills: Some(Skills::List(vec!["pdf".into(), "docx".into()])),
                allowed_tools: vec!["Read".into()],
                agents: Some(json!({"rev": {"description": "reviewer", "prompt": "review"}})),
                hooks,
                ..base()
            },
        ),
        (
            "misc",
            Options {
                extra_args: extra,
                additional_directories: vec!["/a".into(), "/b".into()],
                plugins: vec!["/plug".into()],
                fork_session: true,
                session_id: Some("sid".into()),
                persist_session: Some(false),
                include_partial_messages: true,
                include_hook_events: true,
                strict_mcp_config: true,
                setting_sources: Some(vec!["user".into(), "project".into()]),
                betas: vec!["context-1m-2025-08-07".into()],
                json_schema: Some(json!({"type": "object"})),
                debug: true,
                title: Some("T".into()),
                prompt_suggestions: Some(true),
                agent_progress_summaries: Some(false),
                forward_subagent_text: Some(true),
                plan_mode_instructions: Some("plan!".into()),
                allow_dangerously_skip_permissions: true,
                enable_file_checkpointing: true,
                resume_session_at: Some("u1".into()),
                continue_conversation: true,
                agent: Some("rev".into()),
                task_budget: Some(1000),
                tool_config: Some(json!({"askUserQuestion": {"previewFormat": "markdown"}})),
                ..base()
            },
        ),
        ("tools_empty", Options { tools: Some(Tools::List(vec![])), ..base() }),
        ("tools_preset", Options { tools: Some(Tools::Default), ..base() }),
        ("skills_all", Options { skills: Some(Skills::All), ..base() }),
        ("env_replace", Options { env: Some(env), ..base() }),
    ]
}

#[test]
fn argv_env_initialize_match_ts_sdk() {
    for k in ["CLAUDE_CODE_ENTRYPOINT", "DEBUG_CLAUDE_AGENT_SDK", "DEBUG", "CLAUDE_AGENT_SDK_VERSION"] {
        // Same normalization as capture.mts.
        unsafe { std::env::remove_var(k) };
    }
    let ts = ts();
    let mut checked = 0;
    for (name, opts) in cases() {
        let t = &ts[name];
        assert!(t.get("error").is_none(), "{name}: TS capture failed");
        // Hook ids are assigned in event/matcher/hook order, as in the TS SDK.
        let mut ids = BTreeMap::new();
        let mut n = 0;
        for (ev, ms) in &opts.hooks {
            ids.insert(*ev, ms.iter().map(|m| m.hooks.iter().map(|_| { n += 1; format!("hook_{}", n - 1) }).collect()).collect());
        }
        let sdk: Vec<String> = opts.sdk_servers().into_iter().map(|(n, _)| n).collect();
        let plan = opts.plan(&ids, &sdk).unwrap();
        assert_eq!(plan.program, t["command"].as_str().unwrap(), "{name}: program");
        let ts_args: Vec<String> = serde_json::from_value(t["args"].clone()).unwrap();
        assert_eq!(plan.args, ts_args, "{name}: argv");
        assert_eq!(plan.cwd.as_ref().map(|p| p.display().to_string()), t["cwd"].as_str().map(str::to_owned), "{name}: cwd");
        for (k, v) in t["env"].as_object().unwrap() {
            assert_eq!(plan.env.get(k).map(String::as_str), v.as_str(), "{name}: env {k}");
        }
        for k in ["NODE_OPTIONS", "DEBUG", "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING", "CLAUDE_CODE_QUESTION_PREVIEW_FORMAT", "ONLY"] {
            assert_eq!(plan.env.contains_key(k), t["env"].get(k).is_some(), "{name}: env presence {k}");
        }
        if name == "env_replace" {
            assert_eq!(plan.env.len() as u64, t["envCount"].as_u64().unwrap(), "env replaces, not merges");
        }
        assert_eq!(plan.initialize, t["initialize"], "{name}: initialize");
        checked += 1;
    }
    assert_eq!(checked, 16);
}

#[test]
fn option_validation_matches_ts() {
    let allow: CanUseToolFn = Arc::new(|_, _| Box::pin(async { Ok(PermissionResult::allow()) }));
    let e = Options { can_use_tool: Some(allow), permission_prompt_tool_name: Some("x".into()), ..Default::default() }.plan(&BTreeMap::new(), &[]).unwrap_err();
    assert!(e.0.starts_with("canUseTool callback cannot be used with permissionPromptToolName"));
    let e = Options { model: Some("m".into()), fallback_model: Some("m".into()), ..Default::default() }.plan(&BTreeMap::new(), &[]).unwrap_err();
    assert!(e.0.starts_with("Fallback model cannot be the same as the main model"));
    let e = Options { sandbox: Some(json!({"enabled": true})), settings: Some(Settings::Raw("/etc/settings.json".into())), ..Default::default() }.plan(&BTreeMap::new(), &[]).unwrap_err();
    assert!(e.0.starts_with("Cannot use both a settings file path and the sandbox option"));
}

#[test]
fn js_cli_path_uses_executable() {
    let o = Options { path_to_claude_code_executable: Some("/x/cli.js".into()), executable: Some("bun".into()), executable_args: vec!["--smol".into()], ..Default::default() };
    let p = o.plan(&BTreeMap::new(), &[]).unwrap();
    assert_eq!(p.program, "bun");
    assert_eq!(&p.args[..3], ["--smol", "/x/cli.js", "--output-format"]);
}
