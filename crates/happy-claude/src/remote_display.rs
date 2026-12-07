//! `ui/ink/RemoteModeDisplay.tsx` (terminal shown while the app drives a terminal session):
//! message log + status line; space twice / Ctrl-T switches to local, Ctrl-C twice exits.

use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmation {
    Exit,
    Switch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    None,
    Exit,
    ConfirmExit,
    Switch,
    ConfirmSwitch,
    Reset,
}

/// `interpretRemoteModeKeypress`.
pub fn interpret(confirmation: Option<Confirmation>, in_progress: bool, input: &str, ctrl: bool) -> KeyAction {
    if in_progress {
        return KeyAction::None;
    }
    if ctrl && input == "c" {
        return if confirmation == Some(Confirmation::Exit) { KeyAction::Exit } else { KeyAction::ConfirmExit };
    }
    if ctrl && input == "t" {
        return KeyAction::Switch;
    }
    if input == " " {
        return if confirmation == Some(Confirmation::Switch) { KeyAction::Switch } else { KeyAction::ConfirmSwitch };
    }
    if confirmation.is_some() { KeyAction::Reset } else { KeyAction::None }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayCommand {
    Switch,
    Exit,
}

struct State {
    confirmation: Option<(Confirmation, Instant)>,
    in_progress: Option<&'static str>,
}

pub struct RemoteDisplay {
    state: Arc<Mutex<State>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

const TIMEOUT: Duration = Duration::from_secs(15);

fn footer(st: &State) -> String {
    match (st.in_progress, st.confirmation.filter(|(_, t)| t.elapsed() < TIMEOUT).map(|(c, _)| c)) {
        (Some("exiting"), _) => "Exiting...".into(),
        (Some(_), _) => "Switching to local mode...".into(),
        (None, Some(Confirmation::Exit)) => "⚠️  Press Ctrl-C again to exit completely".into(),
        (None, Some(Confirmation::Switch)) => "⏸️  Press space again (or Ctrl-T) to switch to local mode".into(),
        (None, None) => "📱 Press space (or Ctrl-T) to switch to local mode • Ctrl-C to exit".into(),
    }
}

fn redraw_footer(st: &State) {
    let mut out = std::io::stdout();
    let _ = write!(out, "\r\x1b[2K{}", footer(st));
    let _ = out.flush();
}

impl RemoteDisplay {
    /// Takes over the terminal (raw mode). Commands arrive on the returned receiver.
    pub fn start() -> Option<(Self, mpsc::UnboundedReceiver<DisplayCommand>)> {
        if !std::io::IsTerminal::is_terminal(&std::io::stdin()) || crossterm::terminal::enable_raw_mode().is_err() {
            return None;
        }
        print!("\x1b[2J\x1b[H📡 Remote Mode - Claude Messages\r\n{}\r\nWaiting for messages...\r\n", "─".repeat(60));
        let state = Arc::new(Mutex::new(State { confirmation: None, in_progress: None }));
        redraw_footer(&state.lock().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (st, stp) = (state.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            while !stp.load(std::sync::atomic::Ordering::SeqCst) {
                if !event::poll(Duration::from_millis(200)).unwrap_or(false) {
                    let mut s = st.lock().unwrap();
                    if s.confirmation.is_some_and(|(_, t)| t.elapsed() >= TIMEOUT) {
                        s.confirmation = None;
                        redraw_footer(&s);
                    }
                    continue;
                }
                let Ok(Event::Key(KeyEvent { code, modifiers, .. })) = event::read() else { continue };
                let input = match code {
                    KeyCode::Char(c) => c.to_string(),
                    _ => String::new(),
                };
                let mut s = st.lock().unwrap();
                let conf = s.confirmation.filter(|(_, t)| t.elapsed() < TIMEOUT).map(|(c, _)| c);
                match interpret(conf, s.in_progress.is_some(), &input, modifiers.contains(KeyModifiers::CONTROL)) {
                    KeyAction::Exit => {
                        s.in_progress = Some("exiting");
                        let _ = tx.send(DisplayCommand::Exit);
                    }
                    KeyAction::Switch => {
                        s.in_progress = Some("switching");
                        let _ = tx.send(DisplayCommand::Switch);
                    }
                    KeyAction::ConfirmExit => s.confirmation = Some((Confirmation::Exit, Instant::now())),
                    KeyAction::ConfirmSwitch => s.confirmation = Some((Confirmation::Switch, Instant::now())),
                    KeyAction::Reset => s.confirmation = None,
                    KeyAction::None => {}
                }
                redraw_footer(&s);
            }
        });
        Some((Self { state, stop, thread: Some(thread) }, rx))
    }

    /// `formatClaudeMessageForInk` (condensed): assistant text, tool calls, results.
    pub fn show_message(&self, m: &Value) {
        let mut lines = Vec::new();
        for b in m["message"]["content"].as_array().into_iter().flatten() {
            match (m["type"].as_str(), b["type"].as_str()) {
                (Some("assistant"), Some("text")) => lines.push(format!("🤖 {}", b["text"].as_str().unwrap_or_default())),
                (Some("assistant"), Some("tool_use")) => lines.push(format!("🔧 {}", b["name"].as_str().unwrap_or_default())),
                (Some("user"), Some("tool_result")) => lines.push(format!("   ✓ result{}", if b["is_error"] == true { " (error)" } else { "" })),
                _ => {}
            }
        }
        if m["type"] == "result" {
            lines.push("─".repeat(40));
        }
        if lines.is_empty() {
            return;
        }
        let st = self.state.lock().unwrap();
        let mut out = std::io::stdout();
        let _ = write!(out, "\r\x1b[2K");
        for l in lines {
            let _ = write!(out, "{}\r\n", l.replace('\n', "\r\n"));
        }
        redraw_footer(&st);
    }

    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = crossterm::terminal::disable_raw_mode();
        print!("\r\x1b[2K\r\n");
        let _ = std::io::stdout().flush();
    }
}

impl Drop for RemoteDisplay {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shutdown();
        }
    }
}
