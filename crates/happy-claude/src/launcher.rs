//! `claude/claudeRemoteLauncher.ts` (headless): run remote turns until exit or switch.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::permission::PermissionHandler;
use agent_runtime::queue::Batch;
use claude_agent::CanUseToolFn;
use happy_client::push::NotificationKind;
use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::TurnEndStatus;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use session_mappers::converter::{ConversionContext, PermissionResponseForLookup, PermissionResponseLookup, SdkToLogConverter};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::mode::EnhancedMode;
use crate::outgoing::OutgoingQueue;
use crate::remote::{claude_remote, NextMessage, RemoteCallbacks, RemoteOptions, SdkMetadata};
use crate::sender::ClaudeSender;
use crate::session::ClaudeSession;
use crate::usage_limits::merge;
use crate::util::{ask_user_question_ids, detect_image_mime, launch_failure_message};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LauncherExit {
    Switch,
    Exit,
}

struct Lookup(Arc<PermissionHandler>);

impl PermissionResponseLookup for Lookup {
    fn get(&self, id: &str) -> Option<PermissionResponseForLookup> {
        self.0.response_for(id).map(|r| PermissionResponseForLookup { approved: r.approved, mode: r.mode.map(|m| m.as_str().to_owned()), reason: r.reason })
    }
}

struct Abort {
    token: Mutex<Option<CancellationToken>>,
    done: Notify,
    exit: Mutex<Option<LauncherExit>>,
}

impl Abort {
    async fn abort(&self) {
        let t = self.token.lock().unwrap().clone();
        if let Some(t) = t {
            if !t.is_cancelled() {
                let waiter = self.done.notified();
                t.cancel();
                let _ = tokio::time::timeout(Duration::from_secs(30), waiter).await;
            }
        }
    }
}

pub async fn claude_remote_launcher(session: Arc<ClaudeSession>) -> LauncherExit {
    let client = session.client.clone();
    let abort = Arc::new(Abort { token: Mutex::new(None), done: Notify::new(), exit: Mutex::new(None) });
    {
        let (a, s) = (abort.clone(), session.clone());
        client.rpc().register("abort", move |_| {
            let (a, s) = (a.clone(), s.clone());
            async move {
                s.on_abort();
                a.abort().await;
                Ok(Value::Null)
            }
        });
        let a = abort.clone();
        client.rpc().register("switch", move |_| {
            let a = a.clone();
            async move {
                a.exit.lock().unwrap().get_or_insert(LauncherExit::Switch);
                a.abort().await;
                Ok(Value::Null)
            }
        });
    }

    // Terminal view while the app drives this session (TS RemoteModeDisplay).
    let display = crate::remote_display::RemoteDisplay::start().map(|(d, mut rx)| {
        let a = abort.clone();
        tokio::spawn(async move {
            while let Some(cmd) = rx.recv().await {
                a.exit.lock().unwrap().get_or_insert(match cmd {
                    crate::remote_display::DisplayCommand::Switch => LauncherExit::Switch,
                    crate::remote_display::DisplayCommand::Exit => LauncherExit::Exit,
                });
                a.abort().await;
            }
        });
        Arc::new(d)
    });
    let permission = PermissionHandler::new(client.clone(), session.api.clone());
    permission.reset("Previous CLI process exited before responding").await;
    let sender = Arc::new(ClaudeSender::new(client.clone()));
    let outgoing = {
        let s = sender.clone();
        OutgoingQueue::new(move |m| s.send(&m))
    };
    {
        let o = outgoing.clone();
        permission.set_on_request(move |id| o.release_tool_call(id));
    }
    let converter = Arc::new(Mutex::new(SdkToLogConverter::new(
        ConversionContext { session_id: session.session_id().unwrap_or_else(|| "unknown".into()), cwd: session.path.display().to_string(), version: None, git_branch: None },
        Some(Box::new(Lookup(permission.clone()))),
    )));
    let ongoing: Arc<Mutex<IndexMap<String, Option<String>>>> = Default::default();
    let notified_questions: Arc<Mutex<HashSet<String>>> = Default::default();

    // TS `onMessage`
    let on_message = {
        let (session, permission, converter, ongoing, outgoing) = (session.clone(), permission.clone(), converter.clone(), ongoing.clone(), outgoing.clone());
        let display = display.clone();
        Arc::new(move |message: &Value| {
            if let Some(d) = &display {
                d.show_message(message);
            }
            let blocks = message["message"]["content"].as_array().cloned().unwrap_or_default();
            if message["type"] == "assistant" {
                for c in blocks.iter().filter(|c| c["type"] == "tool_use") {
                    if let Some(id) = c["id"].as_str() {
                        ongoing.lock().unwrap().insert(id.to_owned(), message["parent_tool_use_id"].as_str().map(str::to_owned));
                    }
                }
            }
            for id in ask_user_question_ids(message) {
                if notified_questions.lock().unwrap().insert(id.clone()) {
                    let mut data = Map::new();
                    data.insert("sessionId".into(), json!(session.client.id()));
                    data.insert("tool".into(), json!("AskUserQuestion"));
                    data.insert("toolCallId".into(), json!(id));
                    data.insert("type".into(), json!("question_request"));
                    data.insert("provider".into(), json!("claude"));
                    session.api.send_session_notification(NotificationKind::Question, Some(&session.client.metadata()), data);
                }
            }
            if message["type"] == "user" {
                for c in blocks.iter().filter(|c| c["type"] == "tool_result") {
                    if let Some(id) = c["tool_use_id"].as_str() {
                        ongoing.lock().unwrap().shift_remove(id);
                        outgoing.release_tool_call(id);
                    }
                }
            }
            let log = converter.lock().unwrap().convert(message).ok().flatten();
            if let Some(mut log) = log {
                if log["type"] == "user" {
                    if let Some(content) = log["message"]["content"].as_array_mut() {
                        for c in content.iter_mut().filter(|c| c["type"] == "tool_result") {
                            let Some(id) = c["tool_use_id"].as_str().map(str::to_owned) else { continue };
                            if let Some(r) = permission.response_for(&id) {
                                let mut p = json!({"date": happy_protocol::session::now_ms(), "result": if r.approved { "approved" } else { "denied" }});
                                if let Some(m) = r.mode {
                                    p["mode"] = json!(m.as_str());
                                }
                                if let Some(t) = r.allow_tools.filter(|t| !t.is_empty()) {
                                    p["allowedTools"] = json!(t);
                                }
                                c["permissions"] = p;
                            }
                        }
                    }
                }
                if log["type"] == "assistant" && message["type"] == "assistant" {
                    let ids: Vec<String> = blocks.iter().filter(|b| b["type"] == "tool_use").filter_map(|b| b["id"].as_str().map(str::to_owned)).collect();
                    // TS: `parent_tool_use_id !== undefined` (present, even if null) counts as sidechain.
                    if !ids.is_empty() && message.get("parent_tool_use_id").is_none() {
                        outgoing.enqueue_delayed(log, Some(Duration::from_millis(250)), ids);
                        return;
                    }
                }
                outgoing.enqueue(log);
            }
            if message["type"] == "assistant" {
                for c in blocks.iter().filter(|c| c["type"] == "tool_use" && c["name"] == "Task") {
                    if let (Some(id), Some(prompt)) = (c["id"].as_str(), c["input"]["prompt"].as_str()) {
                        let l = converter.lock().unwrap().convert_sidechain_user_message(id, prompt);
                        outgoing.enqueue(l);
                    }
                }
            }
        })
    };

    let mut previous_session: Option<String> = None;
    let mut first = true;
    while abort.exit.lock().unwrap().is_none() {
        let is_new = first || session.session_id() != previous_session;
        first = false;
        if is_new {
            permission.reset("Session switched to local mode").await;
            converter.lock().unwrap().reset_parent_chain();
        }
        previous_session = session.session_id();
        let token = CancellationToken::new();
        *abort.token.lock().unwrap() = Some(token.clone());
        let pending: Arc<Mutex<Option<Batch<EnhancedMode>>>> = Default::default();
        let mode_hash: Arc<Mutex<Option<String>>> = Default::default();

        let next_message = {
            let (session, permission, pending, mode_hash, token) = (session.clone(), permission.clone(), pending.clone(), mode_hash.clone(), token.clone());
            Arc::new(move || {
                let (session, permission, pending, mode_hash, token) = (session.clone(), permission.clone(), pending.clone(), mode_hash.clone(), token.clone());
                Box::pin(async move {
                    if let Some(p) = pending.lock().unwrap().take() {
                        permission.handle_mode_change(p.mode.permission_mode);
                        return Some(to_next(p));
                    }
                    let b = session.queue.next_batch(Some(&token)).await?;
                    {
                        let mut h = mode_hash.lock().unwrap();
                        if h.as_ref().is_some_and(|h| *h != b.hash) || b.isolate {
                            *pending.lock().unwrap() = Some(b);
                            return None;
                        }
                        *h = Some(b.hash.clone());
                    }
                    permission.handle_mode_change(b.mode.permission_mode);
                    Some(to_next(b))
                }) as crate::remote::BoxFut<Option<NextMessage>>
            })
        };
        let cb = RemoteCallbacks {
            next_message,
            on_ready: {
                let (s, sender, pending) = (session.clone(), sender.clone(), pending.clone());
                Arc::new(move || {
                    sender.close_turn(TurnEndStatus::Completed);
                    if pending.lock().unwrap().is_none() && s.queue.is_empty() {
                        let mut data = Map::new();
                        data.insert("sessionId".into(), json!(s.client.id()));
                        data.insert("type".into(), json!("ready"));
                        data.insert("provider".into(), json!("claude"));
                        s.api.send_session_notification(NotificationKind::Done, Some(&s.client.metadata()), data);
                    }
                })
            },
            is_aborted: {
                let p = permission.clone();
                Arc::new(move |id| p.is_aborted(id))
            },
            on_session_found: {
                let (s, c) = (session.clone(), converter.clone());
                Arc::new(move |id| {
                    c.lock().unwrap().update_session_id(id.clone());
                    s.on_session_found(id);
                })
            },
            on_thinking_change: {
                let s = session.clone();
                Arc::new(move |t| s.set_thinking(t))
            },
            on_message: on_message.clone(),
            on_completion_event: {
                let c = client.clone();
                Arc::new(move |m| c.send_session_event(LegacyEvent::Message { message: m }))
            },
            on_session_reset: {
                let s = session.clone();
                Arc::new(move || s.clear_session_id())
            },
            on_sdk_metadata: {
                let c = client.clone();
                Arc::new(move |md: SdkMetadata| {
                    let c = c.clone();
                    tokio::spawn(async move {
                        c.update_metadata(move |mut m| {
                            m.tools = Some(md.tools.clone());
                            m.slash_commands = Some(md.slash_commands.clone());
                            m.mcp_servers = Some(md.mcp_servers.iter().map(|(n, s)| happy_protocol::state::McpServerStatus { name: n.clone(), status: s.clone(), extra: Default::default() }).collect());
                            m.skills = Some(md.skills.clone());
                            m
                        })
                        .await
                    });
                })
            },
            on_usage_limits: {
                let c = client.clone();
                Arc::new(move |patch| {
                    let c = c.clone();
                    tokio::spawn(async move {
                        c.update_agent_state(move |mut st| {
                            st.usage_limits = Some(merge(st.usage_limits.as_ref(), &patch));
                            st
                        })
                        .await
                    });
                })
            },
            on_query_ready: {
                let p = permission.clone();
                Arc::new(move |h| {
                    p.set_mode_updater(move |m| {
                        let h = h.clone();
                        tokio::spawn(async move {
                            let _ = h.set_permission_mode(m).await;
                        });
                    })
                })
            },
        };
        let can_use: CanUseToolFn = {
            let p = permission.clone();
            Arc::new(move |req, cancel| {
                let p = p.clone();
                Box::pin(async move { p.can_use_tool(req, cancel).await })
            })
        };
        let opts = RemoteOptions {
            session_id: session.session_id(),
            path: session.path.clone(),
            mcp_servers: session.mcp_servers.clone(),
            claude_env_vars: session.claude_env_vars.clone(),
            claude_args: session.claude_args.lock().unwrap().clone(),
            allowed_tools: session.allowed_tools.clone(),
            can_use_tool: can_use,
            hook_settings_path: session.hook_settings_path.clone(),
            claude_path: session.claude_path.clone(),
            abort: token.clone(),
        };
        let res = claude_remote(opts, cb).await;
        let exit_set = abort.exit.lock().unwrap().is_some();
        match res {
            Ok(()) => {
                session.consume_one_time_flags();
                if !exit_set && token.is_cancelled() {
                    sender.close_turn(TurnEndStatus::Cancelled);
                    client.send_session_event(LegacyEvent::Message { message: "Aborted by user".into() });
                }
            }
            Err(e) => {
                if !exit_set {
                    sender.close_turn(TurnEndStatus::Failed);
                    client.send_session_event(LegacyEvent::Message { message: launch_failure_message(Some(&e)) });
                }
            }
        }
        // finally
        let calls: Vec<(String, Option<String>)> = ongoing.lock().unwrap().drain(..).collect();
        for (id, parent) in calls {
            let l = converter.lock().unwrap().generate_interrupted_tool_result(&id, parent.as_deref());
            sender.send(&l);
        }
        outgoing.flush();
        *abort.token.lock().unwrap() = None;
        abort.done.notify_waiters();
        permission.reset("Session switched to local mode").await;
    }
    permission.reset("Session switched to local mode").await;
    drop(on_message);
    if let Some(d) = display.and_then(|d| Arc::try_unwrap(d).ok()) {
        d.stop();
    }
    let exit = *abort.exit.lock().unwrap();
    exit.unwrap_or(LauncherExit::Exit)
}

fn to_next(b: Batch<EnhancedMode>) -> NextMessage {
    if b.attachments.is_empty() {
        return NextMessage { content: json!(b.message), mode: b.mode };
    }
    let mut blocks: Vec<Value> = b
        .attachments
        .iter()
        .filter_map(|a| detect_image_mime(&a.data).map(|m| json!({"type": "image", "source": {"type": "base64", "media_type": m, "data": happy_protocol::b64::encode(&a.data)}})))
        .collect();
    blocks.push(json!({"type": "text", "text": b.message}));
    NextMessage { content: Value::Array(blocks), mode: b.mode }
}
