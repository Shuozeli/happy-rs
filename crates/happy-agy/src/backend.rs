//! `agy/AgyBackend.ts`: drives `agy --print "<prompt>"` once per turn and maps
//!
//! - spawn           -> `status: running`
//! - stdout chunk    -> `model-output {textDelta}`
//! - exit code 0     -> `status: idle`
//! - exit code != 0  -> `status: error {detail: "agy exited with code N"}` (signal: `null`)
//! - spawn failure   -> `status: error` (ENOENT gets an install hint)
//!
//! The conversation the first turn creates is pinned (read back from agy's per-cwd cache, only
//! when the entry changed during the turn) and resumed with `--conversation` afterwards.
//!
//! Processes are abstracted as Node-style event streams ([`ChildEvent`]) so tests can inject a
//! fake [`SpawnFn`], exactly like the TS `spawnFn` option.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use happy_acp::message::{AgentMessage, AgentStatus};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;

use crate::cli_args::{build_agy_args, BuildAgyArgsOptions};
use crate::constants::{parse_print_timeout_ms, resolve_agy_bin, AGY_PRINT_TIMEOUT};

pub type LogFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type MessageHandler = Arc<dyn Fn(&AgentMessage) + Send + Sync>;
pub type ResolveConversationId = Arc<dyn Fn(&Path) -> Option<String> + Send + Sync>;
pub type KillFn = Arc<dyn Fn(KillSignal) + Send + Sync>;

/// The ENOENT hint (`AgyBackend.ts`).
pub const AGY_NOT_FOUND_DETAIL: &str = "agy executable not found. Install the Antigravity CLI, or set HAPPY_AGY_PATH to its absolute path (tried 'agy' on PATH and ~/.local/bin/agy).";

/// Signals `cancel()` / the watchdog send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KillSignal {
    Term,
    Kill,
}

/// Node `ChildProcess` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildEvent {
    /// A decoded stdout chunk (`setEncoding('utf8')`).
    Stdout(String),
    Stderr(String),
    /// `'error'` (e.g. spawn failure); `not_found` = `err.code === 'ENOENT'`.
    Error {
        not_found: bool,
        message: String,
    },
    /// `'close'`: exit code, `None` when killed by a signal.
    Close(Option<i32>),
}

/// The spawn options (TS passes `{cwd, env: process.env, windowsHide, stdio}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnOptions {
    pub cwd: PathBuf,
    /// Always `["ignore", "pipe", "pipe"]`: agy --print blocks until stdin hits EOF.
    pub stdio: [&'static str; 3],
}

pub struct SpawnedChild {
    pub events: mpsc::UnboundedReceiver<ChildEvent>,
    pub kill: KillFn,
}

/// Injectable `spawn` (`(bin, args, options) -> child`).
pub type SpawnFn = Arc<dyn Fn(&str, &[String], &SpawnOptions) -> SpawnedChild + Send + Sync>;

/// Incremental UTF-8 decoding across chunk boundaries (`StringDecoder`).
#[derive(Default)]
struct Utf8Chunker {
    carry: Vec<u8>,
}

impl Utf8Chunker {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.carry.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.carry) {
            Ok(_) => self.carry.len(),
            Err(e) => match e.error_len() {
                // Incomplete sequence at the end: keep it for the next chunk.
                None => e.valid_up_to(),
                // Invalid bytes: decode lossily up to here.
                Some(_) => self.carry.len(),
            },
        };
        let rest = self.carry.split_off(valid);
        let out = String::from_utf8_lossy(&self.carry).into_owned();
        self.carry = rest;
        out
    }

    fn finish(&mut self) -> String {
        let out = String::from_utf8_lossy(&self.carry).into_owned();
        self.carry.clear();
        out
    }
}

async fn pump(
    mut r: impl AsyncRead + Unpin,
    tx: mpsc::UnboundedSender<ChildEvent>,
    wrap: fn(String) -> ChildEvent,
) {
    let mut dec = Utf8Chunker::default();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let s = dec.push(&buf[..n]);
                if !s.is_empty() {
                    let _ = tx.send(wrap(s));
                }
            }
        }
    }
    let s = dec.finish();
    if !s.is_empty() {
        let _ = tx.send(wrap(s));
    }
}

/// The real spawner (`child_process.spawn` with `stdio: ['ignore', 'pipe', 'pipe']`, inherited
/// environment). `'close'` is emitted after stdout/stderr reached EOF and the process exited.
pub fn default_spawn(bin: &str, args: &[String], opts: &SpawnOptions) -> SpawnedChild {
    let (tx, rx) = mpsc::unbounded_channel();
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .current_dir(&opts.cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let not_found = e.kind() == std::io::ErrorKind::NotFound;
            let message = if not_found {
                format!("spawn {bin} ENOENT")
            } else {
                format!("spawn {bin}: {e}")
            };
            let _ = tx.send(ChildEvent::Error { not_found, message });
            return SpawnedChild {
                events: rx,
                kill: Arc::new(|_| {}),
            };
        }
    };
    let (kill_tx, mut kill_rx) = mpsc::unbounded_channel::<KillSignal>();
    let pid = child.id();
    let (out, err) = (child.stdout.take(), child.stderr.take());
    tokio::spawn(async move {
        let streams = async {
            let o = async {
                if let Some(o) = out {
                    pump(o, tx.clone(), ChildEvent::Stdout).await
                }
            };
            let e = async {
                if let Some(e) = err {
                    pump(e, tx.clone(), ChildEvent::Stderr).await
                }
            };
            tokio::join!(o, e);
        };
        tokio::pin!(streams);
        let mut streams_done = false;
        let status = loop {
            tokio::select! {
                _ = &mut streams, if !streams_done => streams_done = true,
                s = child.wait(), if streams_done => break s.ok(),
                Some(sig) = kill_rx.recv() => {
                    // Signals go through this task, so a reaped pid is never signalled.
                    if let Some(pid) = pid {
                        let s = match sig { KillSignal::Term => libc::SIGTERM, KillSignal::Kill => libc::SIGKILL };
                        unsafe { libc::kill(pid as i32, s) };
                    }
                }
            }
        };
        let _ = tx.send(ChildEvent::Close(status.and_then(|s| s.code())));
    });
    SpawnedChild {
        events: rx,
        kill: Arc::new(move |s| {
            let _ = kill_tx.send(s);
        }),
    }
}

/// `AgyBackendOptions`.
#[derive(Clone)]
pub struct AgyBackendOptions {
    /// Working directory of the agy process (and the conversation cache key).
    pub cwd: PathBuf,
    /// Initial permission mode (updated per turn from message meta).
    pub permission_mode: String,
    /// Initial model display name.
    pub model: Option<String>,
    /// `--print-timeout` (default [`AGY_PRINT_TIMEOUT`]).
    pub print_timeout: Option<String>,
    pub log: Option<LogFn>,
    /// Default: [`default_spawn`].
    pub spawn_fn: Option<SpawnFn>,
    /// Default: [`crate::conversation_store::read_agy_conversation_id_default`].
    pub resolve_conversation_id: Option<ResolveConversationId>,
    /// The executable; default: [`resolve_agy_bin`] at each spawn.
    pub agy_bin: Option<String>,
}

impl AgyBackendOptions {
    pub fn new(cwd: impl Into<PathBuf>, permission_mode: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            permission_mode: permission_mode.into(),
            model: None,
            print_timeout: None,
            log: None,
            spawn_fn: None,
            resolve_conversation_id: None,
            agy_bin: None,
        }
    }
}

struct Inner {
    cwd: PathBuf,
    print_timeout: String,
    log: LogFn,
    spawn_fn: SpawnFn,
    resolve_conversation_id: ResolveConversationId,
    agy_bin: Option<String>,
    handlers: Mutex<Vec<(u64, MessageHandler)>>,
    next_id: AtomicU64,
    permission_mode: Mutex<String>,
    model: Mutex<Option<String>>,
    conversation_id: Mutex<Option<String>>,
    child: Mutex<Option<(u64, KillFn)>>,
}

/// `AgyBackend`. Cheap to clone; `cancel()` may run concurrently with `send_prompt()`.
#[derive(Clone)]
pub struct AgyBackend(Arc<Inner>);

impl AgyBackend {
    pub fn new(opts: AgyBackendOptions) -> Self {
        Self(Arc::new(Inner {
            cwd: opts.cwd,
            print_timeout: opts
                .print_timeout
                .unwrap_or_else(|| AGY_PRINT_TIMEOUT.to_owned()),
            log: opts.log.unwrap_or_else(|| Arc::new(|_| {})),
            spawn_fn: opts.spawn_fn.unwrap_or_else(|| Arc::new(default_spawn)),
            resolve_conversation_id: opts.resolve_conversation_id.unwrap_or_else(|| {
                Arc::new(crate::conversation_store::read_agy_conversation_id_default)
            }),
            agy_bin: opts.agy_bin,
            handlers: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            permission_mode: Mutex::new(opts.permission_mode),
            model: Mutex::new(opts.model),
            conversation_id: Mutex::new(None),
            child: Mutex::new(None),
        }))
    }

    /// `setPermissionMode(mode)` (applies to subsequent turns).
    pub fn set_permission_mode(&self, mode: impl Into<String>) {
        *self.0.permission_mode.lock().unwrap() = mode.into();
    }

    /// `setModel(model)`.
    pub fn set_model(&self, model: Option<String>) {
        *self.0.model.lock().unwrap() = model;
    }

    /// The pinned conversation id, if any.
    pub fn conversation_id(&self) -> Option<String> {
        self.0.conversation_id.lock().unwrap().clone()
    }

    /// `startSession()`: nothing long-lived; the session id is the cwd. Deliberately does not
    /// seed from the cwd cache (it may belong to another live session).
    pub fn start_session(&self) -> String {
        self.0.cwd.display().to_string()
    }

    fn log(&self, m: &str) {
        (self.0.log)(m)
    }

    fn clear_child(&self, seq: u64) {
        let mut c = self.0.child.lock().unwrap();
        if c.as_ref().is_some_and(|(s, _)| *s == seq) {
            *c = None;
        }
    }

    /// `sendPrompt(sessionId, prompt)`: one `agy --print` turn. `Err` carries the TS rejection
    /// message (`agy exited with code N`, or the spawn error message).
    pub async fn send_prompt(&self, _session_id: &str, prompt: &str) -> Result<(), String> {
        let cwd = self.0.cwd.clone();
        let add_dirs = vec![cwd.display().to_string()];
        let (model, conv, mode) = (
            self.0.model.lock().unwrap().clone(),
            self.conversation_id(),
            self.0.permission_mode.lock().unwrap().clone(),
        );
        let args = build_agy_args(&BuildAgyArgsOptions {
            prompt,
            model: model.as_deref(),
            conversation_id: conv.as_deref(),
            permission_mode: &mode,
            add_dirs: &add_dirs,
            print_timeout: Some(&self.0.print_timeout),
        });
        self.emit(&AgentMessage::status(AgentStatus::Running));
        // Until pinned, snapshot the cache to tell after the turn whether the entry is ours.
        let pre_turn = if conv.is_none() {
            (self.0.resolve_conversation_id)(&cwd)
        } else {
            None
        };
        let bin = self.0.agy_bin.clone().unwrap_or_else(resolve_agy_bin);
        let SpawnedChild { mut events, kill } = (self.0.spawn_fn)(
            &bin,
            &args,
            &SpawnOptions {
                cwd: cwd.clone(),
                stdio: ["ignore", "pipe", "pipe"],
            },
        );
        let seq = self.0.next_id.fetch_add(1, Ordering::SeqCst);
        *self.0.child.lock().unwrap() = Some((seq, kill.clone()));
        let watchdog = tokio::time::sleep(Duration::from_millis(
            parse_print_timeout_ms(&self.0.print_timeout).saturating_add(30_000),
        ));
        tokio::pin!(watchdog);
        let mut fired = false;
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Some(ChildEvent::Stdout(s)) => {
                        if !s.is_empty() {
                            self.emit(&AgentMessage::ModelOutput { text_delta: Some(s), full_text: None });
                        }
                    }
                    Some(ChildEvent::Stderr(s)) => {
                        let t = s.trim_end();
                        if !t.is_empty() {
                            self.log(&format!("stderr: {t}"));
                        }
                    }
                    Some(ChildEvent::Error { not_found, message }) => {
                        self.clear_child(seq);
                        let detail = if not_found { AGY_NOT_FOUND_DETAIL.to_owned() } else { message.clone() };
                        self.emit(&AgentMessage::status_detail(AgentStatus::Error, detail));
                        return Err(message);
                    }
                    Some(ChildEvent::Close(code)) => return self.on_close(seq, &cwd, pre_turn, code),
                    None => return self.on_close(seq, &cwd, pre_turn, None),
                },
                _ = &mut watchdog, if !fired => {
                    fired = true;
                    self.log(&format!("agy turn exceeded {}; killing process", self.0.print_timeout));
                    kill(KillSignal::Kill);
                }
            }
        }
    }

    fn on_close(
        &self,
        seq: u64,
        cwd: &Path,
        pre_turn: Option<String>,
        code: Option<i32>,
    ) -> Result<(), String> {
        self.clear_child(seq);
        // Pin the conversation our first turn created (also after failed turns: agy may have
        // created it before erroring). Once pinned, never re-read the cache.
        if self.conversation_id().is_none() {
            let cid = (self.0.resolve_conversation_id)(cwd);
            match cid {
                Some(c) if !c.is_empty() && Some(&c) != pre_turn.as_ref() => {
                    self.log(&format!("pinned agy conversation {c}"));
                    *self.0.conversation_id.lock().unwrap() = Some(c);
                }
                _ => self.log(
                    "agy conversation cache unchanged after turn; not adopting (will retry next turn)",
                ),
            }
        }
        if code == Some(0) {
            self.emit(&AgentMessage::status(AgentStatus::Idle));
            Ok(())
        } else {
            let detail = format!(
                "agy exited with code {}",
                code.map_or("null".to_owned(), |c| c.to_string())
            );
            self.emit(&AgentMessage::status_detail(
                AgentStatus::Error,
                detail.clone(),
            ));
            Err(detail)
        }
    }

    /// `cancel()`: SIGTERM the running child (its non-zero close then rejects the turn).
    pub fn cancel(&self) {
        if let Some((_, kill)) = self.0.child.lock().unwrap().take() {
            kill(KillSignal::Term);
        }
    }

    pub fn on_message(&self, handler: impl Fn(&AgentMessage) + Send + Sync + 'static) -> u64 {
        let id = self.0.next_id.fetch_add(1, Ordering::SeqCst);
        self.0
            .handlers
            .lock()
            .unwrap()
            .push((id, Arc::new(handler)));
        id
    }

    pub fn off_message(&self, id: u64) {
        self.0.handlers.lock().unwrap().retain(|(i, _)| *i != id);
    }

    /// `dispose()`.
    pub fn dispose(&self) {
        self.cancel();
        self.0.handlers.lock().unwrap().clear();
    }

    fn emit(&self, msg: &AgentMessage) {
        let hs: Vec<MessageHandler> = self
            .0
            .handlers
            .lock()
            .unwrap()
            .iter()
            .map(|(_, h)| h.clone())
            .collect();
        for h in hs {
            h(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_chunks() {
        let mut d = Utf8Chunker::default();
        let b = "a😀b".as_bytes();
        assert_eq!(d.push(&b[..2]), "a");
        assert_eq!(d.push(&b[2..4]), "");
        assert_eq!(d.push(&b[4..]), "😀b");
        assert_eq!(d.push(&[0xff, b'x']), "\u{FFFD}x");
        assert_eq!(d.push(&[0xe2, 0x82]), "");
        assert_eq!(d.finish(), "\u{FFFD}");
    }
}
