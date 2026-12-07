//! `agy/runAgy.ts`: `happy agy` — agy (Antigravity CLI) served as a Happy session using the
//! session protocol (`AcpSessionManager` envelopes), one `agy --print` process per turn.
//!
//! With a TTY the Ink `AgyDisplay` is [`happy_tui::AgentDisplay`] fed by a [`MessageBuffer`]
//! (daemon-spawned sessions are headless).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_runtime::queue::MessageQueue;
use happy_acp::message::{AgentMessage, AgentStatus};
use happy_acp::runtime::{self, MetadataUpdater, RunError};
use happy_acp::session_manager::AcpSessionManager;
use happy_client::session::SessionClientEvent;
use happy_client::{Config, SessionClient};
use happy_protocol::messages::LegacyEvent;
use happy_protocol::session::{SessionEnvelope, TurnEndStatus};
use happy_protocol::Nullable;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::backend::{AgyBackend, AgyBackendOptions, LogFn};
use crate::cli::AgyOptions;
use crate::constants::DEFAULT_AGY_MODEL;
use happy_tui::{AgentDisplay, Flavor, MessageBuffer, MsgType};

/// The `messageBuffer.addMessage` of `onBackendMessage` (runAgy.ts:134-145).
pub fn backend_message_display(msg: &AgentMessage) -> Option<(String, MsgType)> {
    match msg {
        AgentMessage::ModelOutput {
            text_delta: Some(d),
            ..
        } if !d.is_empty() => Some((d.clone(), MsgType::Assistant)),
        AgentMessage::Status {
            status: AgentStatus::Error,
            detail: Some(d),
        } if !d.is_empty() => Some((format!("Error: {d}"), MsgType::Status)),
        _ => None,
    }
}

/// The `messageBuffer.addMessage` calls of `session.onUserMessage` (runAgy.ts:180-193): a
/// `[MODEL:x]` marker for a model pick (TTY only), then the user text. Empty text shows nothing.
pub fn user_message_display(
    text: &str,
    model: Option<&str>,
    has_tty: bool,
) -> Vec<(String, MsgType)> {
    if text.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    if let Some(m) = model.filter(|m| has_tty && !m.is_empty()) {
        out.push((format!("[MODEL:{m}]"), MsgType::System));
    }
    out.push((text.to_owned(), MsgType::User));
    out
}

fn js_prefix(s: &str, n: usize) -> String {
    let u: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&u)
}

struct Shared {
    verbose: bool,
    log: LogFn,
    client: SessionClient,
    sm: Mutex<AcpSessionManager>,
    thinking: AtomicBool,
    should_exit: AtomicBool,
    queue: MessageQueue<()>,
    abort: Mutex<CancellationToken>,
    /// The Ink `messageBuffer`.
    buffer: MessageBuffer,
}

impl Shared {
    fn send_envelopes(&self, envs: Vec<SessionEnvelope>) {
        if !envs.is_empty() {
            self.client.send_envelopes(envs);
        }
    }

    /// `onBackendMessage`.
    fn on_backend_message(&self, msg: &AgentMessage) {
        if self.verbose {
            (self.log)(&format!(
                "Backend message: {}",
                js_prefix(&msg.to_value().to_string(), 200)
            ));
        }
        if let Some((text, kind)) = backend_message_display(msg) {
            self.buffer.add_message(text, kind);
        }
        if let AgentMessage::Status { status, .. } = msg {
            let next = *status == AgentStatus::Running;
            if self.thinking.swap(next, Ordering::SeqCst) != next {
                self.client.keep_alive(next, "remote");
            }
        }
        let envs = self.sm.lock().unwrap().map_message(msg);
        self.send_envelopes(envs);
    }
}

fn handle_abort(sh: &Shared, backend: &AgyBackend) {
    (sh.log)("Abort requested");
    backend.cancel();
    sh.thinking.store(false, Ordering::SeqCst);
    sh.client.keep_alive(false, "remote");
    let old = std::mem::take(&mut *sh.abort.lock().unwrap());
    old.cancel();
}

/// `runAgy(opts)`. `Ok(0)` when the runner stopped (killed / signal); failed turns do not stop
/// it (they end with `turn-end failed`).
pub async fn run_agy(cfg: Config, opts: AgyOptions) -> Result<i32, RunError> {
    let verbose = opts.verbose;
    happy_acp::logger::init(&cfg.logs_dir());
    let log: LogFn = Arc::new(move |msg: &str| {
        happy_acp::logger::debug(format!("[agy] {msg}"));
        if verbose {
            println!("[agy] {msg}");
        }
    });

    let boot = runtime::bootstrap(&cfg, "agy", &opts.common).await?;
    log(&format!("Happy Session ID: {}", boot.client.id()));
    let client = boot.client.clone();
    let queue: MessageQueue<()> = MessageQueue::new(|_: &()| String::new());
    let sh = Arc::new(Shared {
        verbose,
        log: log.clone(),
        client: client.clone(),
        sm: Mutex::new(AcpSessionManager::new()),
        thinking: AtomicBool::new(false),
        should_exit: AtomicBool::new(false),
        queue: queue.clone(),
        abort: Mutex::new(CancellationToken::new()),
        buffer: MessageBuffer::new(),
    });

    let mut bo = AgyBackendOptions::new(boot.cwd.clone(), "default");
    bo.model = Some(DEFAULT_AGY_MODEL.to_owned());
    bo.log = Some(log.clone());
    bo.agy_bin = opts.agy_bin.clone();
    bo.print_timeout = opts.print_timeout.clone();
    if let Some(cache) = opts.conversations_cache.clone() {
        let cache: PathBuf = cache;
        bo.resolve_conversation_id = Some(Arc::new(move |cwd| {
            crate::conversation_store::read_agy_conversation_id(cwd, &cache)
        }));
    }
    let backend = AgyBackend::new(bo);
    let listener = {
        let sh = sh.clone();
        backend.on_message(move |m| sh.on_backend_message(m))
    };

    // Terminal UI (only with a real TTY). Dropping it (every return below) unmounts it and
    // restores cooked mode.
    let tui = {
        let (sh, backend) = (sh.clone(), backend.clone());
        AgentDisplay::start(
            Flavor::Agy,
            sh.buffer.clone(),
            Some(DEFAULT_AGY_MODEL.to_owned()),
            move || {
                // onExit: `shouldExit = true; await handleAbort()`.
                happy_acp::logger::debug("[agy] Exiting agent via Ctrl-C");
                sh.should_exit.store(true, Ordering::SeqCst);
                handle_abort(&sh, &backend);
            },
        )
    };
    let has_tty = tui.is_some();
    if has_tty {
        sh.buffer
            .add_message(format!("[MODEL:{DEFAULT_AGY_MODEL}]"), MsgType::System);
    }

    // session.onUserMessage: meta applies to the backend immediately (subsequent turns).
    let mut events = boot.events;
    let events_task = {
        let (queue, backend, buffer) = (queue.clone(), backend.clone(), sh.buffer.clone());
        tokio::spawn(async move {
            while let Some(ev) = events.recv().await {
                let SessionClientEvent::UserMessage(m) = ev else {
                    continue;
                };
                if m.content.text.is_empty() {
                    continue;
                }
                let mut picked_model = None;
                if let Some(meta) = &m.meta {
                    if let Some(p) = meta.permission_mode.as_deref().filter(|p| !p.is_empty()) {
                        backend.set_permission_mode(p);
                    }
                    if let Nullable::Value(model) = &meta.model {
                        if !model.is_empty() {
                            backend.set_model(Some(model.clone()));
                            picked_model = Some(model.clone());
                        }
                    }
                }
                for (text, kind) in
                    user_message_display(&m.content.text, picked_model.as_deref(), has_tty)
                {
                    buffer.add_message(text, kind);
                }
                let _ = queue.push(m.content.text.clone(), ());
            }
        })
    };
    client.keep_alive(false, "remote");
    let keep_alive = {
        let sh = sh.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                sh.client
                    .keep_alive(sh.thinking.load(Ordering::SeqCst), "remote");
            }
        })
    };
    {
        let (sh, backend) = (sh.clone(), backend.clone());
        client.rpc().register("abort", move |_| {
            handle_abort(&sh, &backend);
            async { Ok(Value::Null) }
        });
    }
    let kill = {
        let (sh, backend) = (sh.clone(), backend.clone());
        move || {
            sh.should_exit.store(true, Ordering::SeqCst);
            sh.queue.close();
            handle_abort(&sh, &backend);
        }
    };
    {
        let kill = kill.clone();
        client.rpc().register("killSession", move |_| {
            kill();
            async { Ok(json!({"success": true, "message": "Killing happy-cli process"})) }
        });
    }
    let signal_task = {
        let kill = kill.clone();
        tokio::spawn(async move {
            runtime::termination_signal().await;
            kill();
        })
    };

    let result = run_loop(&sh, &backend).await;

    // finally
    keep_alive.abort();
    signal_task.abort();
    events_task.abort();
    backend.off_message(listener);
    backend.dispose();
    // inkInstance?.unmount() (+ leave raw mode).
    if let Some(t) = tui {
        t.stop();
    }
    MetadataUpdater::new(client.clone())
        .update_and_wait(|mut m| {
            m.lifecycle_state = Some("archived".into());
            m.lifecycle_state_since = Some(happy_protocol::session::now_ms());
            m.archived_by = Some("cli".into());
            m.archive_reason = Some("Session ended".into());
            m
        })
        .await;
    client.send_session_death();
    client.flush().await;
    client.close().await;
    result
}

async fn run_loop(sh: &Arc<Shared>, backend: &AgyBackend) -> Result<i32, RunError> {
    let session_id = backend.start_session();
    (sh.log)("Backend ready");
    while !sh.should_exit.load(Ordering::SeqCst) {
        let token = sh.abort.lock().unwrap().clone();
        let Some(batch) = sh.queue.next_batch(Some(&token)).await else {
            if sh.should_exit.load(Ordering::SeqCst) {
                break;
            }
            if token.is_cancelled() {
                continue;
            }
            break;
        };
        (sh.log)(&format!(
            "Incoming prompt: {}",
            js_prefix(&batch.message, 200)
        ));
        let envs = sh.sm.lock().unwrap().start_turn();
        sh.send_envelopes(envs);
        let status = match backend.send_prompt(&session_id, &batch.message).await {
            Ok(()) => TurnEndStatus::Completed,
            Err(e) => {
                (sh.log)(&format!("Turn ended: {e}"));
                TurnEndStatus::Failed
            }
        };
        let envs = sh.sm.lock().unwrap().end_turn(status);
        sh.send_envelopes(envs);
        sh.thinking.store(false, Ordering::SeqCst);
        sh.client.keep_alive(false, "remote");
        sh.client.send_session_event(LegacyEvent::Ready {});
    }
    Ok(0)
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    fn backend_messages_like_ts() {
        let out = |d: Option<&str>| AgentMessage::ModelOutput {
            text_delta: d.map(str::to_owned),
            full_text: None,
        };
        assert_eq!(
            backend_message_display(&out(Some("hi"))),
            Some(("hi".into(), MsgType::Assistant))
        );
        assert_eq!(backend_message_display(&out(Some(""))), None);
        assert_eq!(backend_message_display(&out(None)), None);
        assert_eq!(
            backend_message_display(&AgentMessage::status_detail(
                AgentStatus::Error,
                "agy exited with code 1"
            )),
            Some(("Error: agy exited with code 1".into(), MsgType::Status))
        );
        assert_eq!(
            backend_message_display(&AgentMessage::status(AgentStatus::Error)),
            None,
            "no detail -> nothing"
        );
        assert_eq!(
            backend_message_display(&AgentMessage::status(AgentStatus::Running)),
            None
        );
    }

    #[test]
    fn user_messages_like_ts() {
        assert_eq!(user_message_display("", Some("m"), true), vec![]);
        assert_eq!(
            user_message_display("hi", None, true),
            vec![("hi".into(), MsgType::User)]
        );
        assert_eq!(
            user_message_display("hi", Some("gemini-3-pro"), true),
            vec![
                ("[MODEL:gemini-3-pro]".into(), MsgType::System),
                ("hi".into(), MsgType::User)
            ]
        );
        assert_eq!(
            user_message_display("hi", Some("gemini-3-pro"), false),
            vec![("hi".into(), MsgType::User)],
            "marker only with a TTY"
        );
    }
}
