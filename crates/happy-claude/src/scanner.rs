//! `claude/utils/sessionScanner.ts` on the bounded-memory tailer: follows the current Claude
//! session transcript plus earlier ones it may still write to, emitting each new valid line once.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use happy_transcript::Tailer;
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

use crate::goal::{parse_event, GoalEvent};

#[derive(Debug, Clone)]
pub enum ScannerEvent {
    /// A validated transcript line (`RawJSONLines`).
    Message(Value),
    Goal(GoalEvent),
}

/// `RawJSONLinesSchema.safeParse` + message key. Invalid assistant usage is dropped (`.catch`).
pub fn validate_line(v: &Value) -> Option<(String, Value)> {
    let s = |k: &str| v.get(k).and_then(Value::as_str);
    match s("type")? {
        "user" => {
            let uuid = s("uuid")?;
            if !v.get("message").is_some_and(Value::is_object) {
                return None;
            }
            if v.get("isSidechain").is_some_and(|b| !b.is_boolean()) || v.get("isMeta").is_some_and(|b| !b.is_boolean()) {
                return None;
            }
            Some((uuid.to_owned(), v.clone()))
        }
        "assistant" => {
            let uuid = s("uuid")?.to_owned();
            let mut v = v.clone();
            if let Some(m) = v.get_mut("message") {
                if !m.is_object() {
                    return None;
                }
                if m.get("model").is_some_and(|x| !x.is_string()) {
                    return None;
                }
                let usage_ok = |u: &Value| {
                    let int = |k: &str| u.get(k).is_some_and(|n| n.as_u64().is_some());
                    let opt_int = |k: &str| u.get(k).is_none_or(|n| n.as_u64().is_some());
                    int("input_tokens") && int("output_tokens") && opt_int("cache_creation_input_tokens") && opt_int("cache_read_input_tokens") && u.get("service_tier").is_none_or(|t| t.is_null() || t.is_string())
                };
                if m.get("usage").is_some_and(|u| !u.is_null() && !usage_ok(u)) {
                    m.as_object_mut().unwrap().remove("usage");
                }
            }
            Some((uuid, v))
        }
        "summary" => Some((format!("summary: {}: {}", s("leafUuid")?, s("summary")?), v.clone())),
        "system" => Some((s("uuid")?.to_owned(), v.clone())),
        _ => None,
    }
}

fn key_hash(k: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    k.hash(&mut h);
    h.finish()
}

struct Watched {
    tailer: Tailer,
    missing_since: Option<Instant>,
}

struct State {
    project: PathBuf,
    current: Option<String>,
    pending: Vec<String>,
    finished: HashSet<String>,
    watched: HashMap<String, Watched>,
    dead: HashSet<String>,
    /// 64-bit hashes of processed entry keys (a 200 MB transcript is ~400 KB here).
    processed: HashSet<u64>,
    missing_timeout: Duration,
}

impl State {
    fn tailer(&mut self, sid: &str) -> &mut Watched {
        let path = self.project.join(format!("{sid}.jsonl"));
        self.watched.entry(sid.to_owned()).or_insert_with(|| Watched { tailer: Tailer::new(path), missing_since: None })
    }

    /// Read a session's new lines; returns (key, event) for each valid line.
    fn read(&mut self, sid: &str) -> Vec<(u64, ScannerEvent)> {
        let w = self.tailer(sid);
        let mut out = Vec::new();
        let _ = w.tailer.poll(|v| {
            if let Some(g) = parse_event(&v) {
                out.push((key_hash(&format!("event:{}", g.uuid)), ScannerEvent::Goal(g)));
            } else if let Some((k, v)) = validate_line(&v) {
                out.push((key_hash(&k), ScannerEvent::Message(v)));
            }
        });
        out
    }

    fn mark_existing(&mut self, sid: &str) {
        for (k, _) in self.read(sid) {
            self.processed.insert(k);
        }
    }

    fn sync(&mut self, tx: &mpsc::UnboundedSender<ScannerEvent>) {
        let mut sessions: Vec<String> = self.pending.iter().filter(|p| !self.dead.contains(*p)).cloned().collect();
        if let Some(c) = &self.current {
            if !self.pending.contains(c) && !self.dead.contains(c) {
                sessions.push(c.clone());
            }
        }
        for k in self.watched.keys() {
            if !sessions.contains(k) && !self.dead.contains(k) {
                sessions.push(k.clone());
            }
        }
        for sid in &sessions {
            for (k, ev) in self.read(sid) {
                if self.processed.insert(k) {
                    let _ = tx.send(ev);
                }
            }
            // startFileWatcher give-up: transcript absent for `missing_timeout`.
            let path = self.project.join(format!("{sid}.jsonl"));
            let timeout = self.missing_timeout;
            let w = self.tailer(sid);
            if path.exists() {
                w.missing_since = None;
            } else {
                let since = *w.missing_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= timeout {
                    self.watched.remove(sid);
                    self.dead.insert(sid.clone());
                    self.pending.retain(|p| p != sid);
                }
            }
        }
        let moved: Vec<String> = self.pending.drain(..).filter(|p| sessions.contains(p)).collect();
        self.finished.extend(moved);
    }
}

#[derive(Clone)]
pub struct SessionScanner {
    state: Arc<Mutex<State>>,
    wake: Arc<Notify>,
    tx: mpsc::UnboundedSender<ScannerEvent>,
    task: Arc<tokio::task::JoinHandle<()>>,
    _watcher: Arc<Option<notify::RecommendedWatcher>>,
}

impl SessionScanner {
    /// `createSessionScanner({sessionId, workingDirectory})`. Lines already in the initial
    /// session's transcript are treated as processed.
    pub fn start(initial: Option<String>, working_dir: &Path, missing_timeout: Duration) -> (Self, mpsc::UnboundedReceiver<ScannerEvent>) {
        let project = crate::util::project_path(working_dir);
        let mut st = State { project: project.clone(), current: None, pending: vec![], finished: HashSet::new(), watched: HashMap::new(), dead: HashSet::new(), processed: HashSet::new(), missing_timeout };
        if let Some(sid) = &initial {
            st.mark_existing(sid);
            st.current = Some(sid.clone());
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let state = Arc::new(Mutex::new(st));
        let wake = Arc::new(Notify::new());
        let watcher = {
            use notify::Watcher;
            let w2 = wake.clone();
            let _ = std::fs::create_dir_all(&project);
            notify::recommended_watcher(move |_res: notify::Result<notify::Event>| w2.notify_one()).ok().and_then(|mut w| w.watch(&project, notify::RecursiveMode::NonRecursive).ok().map(|_| w))
        };
        let task = {
            let (state, wake, tx) = (state.clone(), wake.clone(), tx.clone());
            tokio::spawn(async move {
                loop {
                    state.lock().unwrap().sync(&tx);
                    tokio::select! {
                        _ = wake.notified() => {}
                        _ = tokio::time::sleep(Duration::from_secs(3)) => {}
                    }
                }
            })
        };
        (Self { state, wake, tx, task: Arc::new(task), _watcher: Arc::new(watcher) }, rx)
    }

    /// `onNewSession(id, {treatExistingAsProcessed})`.
    pub fn on_new_session(&self, sid: &str, treat_existing_as_processed: bool) {
        let mut st = self.state.lock().unwrap();
        if st.current.as_deref() == Some(sid) {
            return;
        }
        st.dead.remove(sid);
        if st.finished.contains(sid) || st.pending.iter().any(|p| p == sid) {
            return;
        }
        if treat_existing_as_processed {
            st.mark_existing(sid);
        }
        if let Some(c) = st.current.take() {
            st.pending.push(c);
        }
        st.current = Some(sid.to_owned());
        drop(st);
        self.wake.notify_one();
    }

    /// Run one sync now (tests / cleanup).
    pub fn sync_now(&self) {
        self.state.lock().unwrap().sync(&self.tx);
    }

    pub fn stop(&self) {
        self.sync_now();
        self.task.abort();
    }
}
