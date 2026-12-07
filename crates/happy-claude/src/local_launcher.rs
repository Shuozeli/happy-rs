//! `claude/claudeLocalLauncher.ts`: local (terminal) mode until the user switches or exits.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::{EnvelopeOptions, TurnEndStatus};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::local::{claude_local, LocalError, LocalOptions};
use crate::scanner::{ScannerEvent, SessionScanner};
use crate::sender::ClaudeSender;
use crate::session::ClaudeSession;
use crate::util::launch_failure_message;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalResult {
    Switch,
    Exit(i32),
}

/// Images pasted into a local transcript user line (`extractLocalTranscriptImageAttachments`).
fn local_images(body: &Value) -> Vec<(Vec<u8>, String, String)> {
    if body["type"] != "user" || body["isMeta"] == true || body["isSidechain"] == true {
        return vec![];
    }
    let Some(content) = body["message"]["content"].as_array() else { return vec![] };
    if content.iter().any(|b| b["type"] == "tool_result") {
        return vec![];
    }
    let mut out = vec![];
    for b in content.iter().filter(|b| b["type"] == "image" && b["source"]["type"] == "base64") {
        let Some(data) = b["source"]["data"].as_str().and_then(|d| happy_protocol::b64::decode(d).ok()).filter(|d| !d.is_empty()) else { continue };
        let mime = b["source"]["media_type"].as_str().filter(|m| m.starts_with("image/")).unwrap_or("image/png").to_owned();
        let ext = match mime.to_lowercase().as_str() {
            "image/jpeg" | "image/jpg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            _ => "png",
        };
        let name = format!("claude-image-{}.{ext}", out.len() + 1);
        out.push((data, mime, name));
    }
    out
}

/// `sendClaudeSessionMessageFromLocalTranscript`.
pub async fn send_local_transcript_line(client: &happy_client::SessionClient, sender: &ClaudeSender, body: &Value) {
    let images = local_images(body);
    if images.is_empty() {
        sender.send(body);
        return;
    }
    sender.close_turn(TurnEndStatus::Completed);
    let claude_uuid = body["uuid"].as_str().map(str::to_owned);
    for (data, mime, name) in images {
        if let Ok(env) = client.upload_attachment(&name, &mime, &data, EnvelopeOptions { claude_uuid: claude_uuid.clone(), ..Default::default() }).await {
            client.send_envelope(env);
        }
    }
    sender.send(body);
}

pub async fn claude_local_launcher(session: Arc<ClaudeSession>, sender: Arc<ClaudeSender>, on_thinking: Option<&crate::hook_server::HookServer>) -> LocalResult {
    let (scanner, mut srx) = SessionScanner::start(session.session_id(), &session.path, Duration::from_secs(60));
    let forward = {
        let (session, sender) = (session.clone(), sender.clone());
        tokio::spawn(async move {
            while let Some(ev) = srx.recv().await {
                if let ScannerEvent::Message(m) = ev {
                    if m["type"] != "summary" {
                        send_local_transcript_line(&session.client, &sender, &m).await;
                    }
                }
            }
        })
    };
    let cb_id = {
        let sc = scanner.clone();
        session.add_session_found_callback(move |sid| sc.on_new_session(sid, false))
    };
    if let Some(h) = on_thinking {
        let s = session.clone();
        h.set_event_handler(move |name, _| match name.as_str() {
            "UserPromptSubmit" => s.set_thinking(true),
            "Stop" | "StopFailure" => s.set_thinking(false),
            _ => {}
        });
    }

    let exit: Arc<Mutex<Option<LocalResult>>> = Default::default();
    let switch_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let abort = CancellationToken::new();
    {
        let (s, exit, ab, sender) = (session.clone(), exit.clone(), abort.clone(), sender.clone());
        session.client.rpc().register("abort", move |_| {
            let (s, exit, abort, sender) = (s.clone(), exit.clone(), ab.clone(), sender.clone());
            async move {
                s.on_abort();
                exit.lock().unwrap().get_or_insert(LocalResult::Switch);
                sender.close_turn(TurnEndStatus::Cancelled);
                s.queue.reset();
                abort.cancel();
                Ok(Value::Null)
            }
        });
        let (sw, ab) = (switch_requested.clone(), abort.clone());
        session.client.rpc().register("switch", move |_| {
            let (sw, abort) = (sw.clone(), ab.clone());
            async move {
                sw.store(true, std::sync::atomic::Ordering::SeqCst);
                abort.cancel();
                Ok(Value::Null)
            }
        });
        let (sw, ab) = (switch_requested.clone(), abort.clone());
        session.queue.set_on_message(Some(move |_: &str, _: &crate::mode::EnhancedMode| {
            sw.store(true, std::sync::atomic::Ordering::SeqCst);
            ab.cancel();
        }));
    }

    let result = if !session.queue.is_empty() {
        LocalResult::Switch
    } else {
        loop {
            if let Some(r) = *exit.lock().unwrap() {
                break r;
            }
            let found = {
                let s = session.clone();
                move |sid: String| s.on_session_found(sid)
            };
            let claude_args = session.claude_args.lock().unwrap().clone();
            let res = claude_local(LocalOptions {
                path: &session.path,
                session_id: session.session_id(),
                mcp_servers: &session.mcp_servers,
                claude_env_vars: &session.claude_env_vars,
                claude_args,
                allowed_tools: &session.allowed_tools,
                hook_settings_path: session.hook_settings_path.as_deref(),
                claude_path: session.claude_path.clone(),
                abort: abort.clone(),
                sandbox: session.sandbox.as_ref(),
                on_session_found: &found,
            })
            .await;
            let switching = switch_requested.load(std::sync::atomic::Ordering::SeqCst) || !session.queue.is_empty();
            match res {
                Ok(_) => {
                    session.consume_one_time_flags();
                    if let Some(r) = *exit.lock().unwrap() {
                        break r;
                    }
                    sender.close_turn(TurnEndStatus::Completed);
                    break if switching { LocalResult::Switch } else { LocalResult::Exit(0) };
                }
                Err(LocalError::ExitCode(c)) => {
                    if let Some(r) = *exit.lock().unwrap() {
                        break r;
                    }
                    sender.close_turn(TurnEndStatus::Failed);
                    break if switching { LocalResult::Switch } else { LocalResult::Exit(c) };
                }
                Err(LocalError::Other(e)) => {
                    if let Some(r) = *exit.lock().unwrap() {
                        break r;
                    }
                    session.client.send_session_event(LegacyEvent::Message { message: launch_failure_message(Some(&e)) });
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
    };
    // finally
    session.client.rpc().register("abort", |_| async { Ok(Value::Null) });
    session.client.rpc().register("switch", |_| async { Ok(Value::Null) });
    session.queue.set_on_message(None::<fn(&str, &crate::mode::EnhancedMode)>);
    session.remove_session_found_callback(cb_id);
    if let Some(h) = on_thinking {
        h.clear_event_handler();
    }
    session.set_thinking(false);
    scanner.stop();
    tokio::time::sleep(Duration::from_millis(200)).await;
    forward.abort();
    result
}
