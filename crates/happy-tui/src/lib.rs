//! `ui/ink/messageBuffer.ts` + `CodexDisplay.tsx` / `GeminiDisplay.tsx` / `AgyDisplay.tsx`.
//! The runner feeds a [`MessageBuffer`]; [`AgentDisplay`] renders it full-screen (message box +
//! status bar) and turns Ctrl-C twice (15 s window) into an exit request.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Alignment, Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MsgType {
    User,
    Assistant,
    System,
    Tool,
    Result,
    Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferedMessage {
    pub id: String,
    pub content: String,
    pub kind: MsgType,
}

#[derive(Default)]
struct BufInner {
    messages: Vec<BufferedMessage>,
    next_id: u64,
    version: u64,
}

/// `MessageBuffer`: cheap to clone (shared); every mutation bumps a version the display polls.
#[derive(Clone, Default)]
pub struct MessageBuffer(Arc<Mutex<BufInner>>);

impl MessageBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_message(&self, content: impl Into<String>, kind: MsgType) {
        let mut b = self.0.lock().unwrap();
        b.next_id += 1;
        let id = format!("msg-{}", b.next_id);
        b.messages.push(BufferedMessage { id, content: content.into(), kind });
        b.version += 1;
    }

    /// Append to the last message of `kind` (or add one).
    pub fn update_last_message(&self, delta: &str, kind: MsgType) {
        let mut b = self.0.lock().unwrap();
        if let Some(m) = b.messages.iter_mut().rev().find(|m| m.kind == kind) {
            m.content.push_str(delta);
            b.version += 1;
            return;
        }
        drop(b);
        self.add_message(delta, kind);
    }

    pub fn remove_last_message(&self, kind: MsgType) -> bool {
        let mut b = self.0.lock().unwrap();
        match b.messages.iter().rposition(|m| m.kind == kind) {
            Some(i) => {
                b.messages.remove(i);
                b.version += 1;
                true
            }
            None => false,
        }
    }

    pub fn messages(&self) -> Vec<BufferedMessage> {
        self.0.lock().unwrap().messages.clone()
    }

    pub fn clear(&self) {
        let mut b = self.0.lock().unwrap();
        b.messages.clear();
        b.next_id = 0;
        b.version += 1;
    }

    fn version(&self) -> u64 {
        self.0.lock().unwrap().version
    }
}

/// Which TS component is mirrored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Codex,
    Gemini,
    Agy,
}

impl Flavor {
    fn title(self) -> (&'static str, Color) {
        match self {
            Flavor::Codex => ("🤖 Codex Agent Messages", Color::Gray),
            Flavor::Gemini => ("✨ Gemini Agent Messages", Color::Cyan),
            Flavor::Agy => ("🪐 Agy Agent Messages", Color::LightBlue),
        }
    }
    fn running(self) -> (&'static str, Color) {
        match self {
            Flavor::Codex => ("🤖 Codex Agent Running • Ctrl-C to exit", Color::Green),
            Flavor::Gemini => ("✨ Gemini Agent Running • Ctrl-C to exit", Color::Cyan),
            Flavor::Agy => ("🪐 Agy Agent Running • Ctrl-C to exit", Color::LightBlue),
        }
    }
    fn color(self, t: MsgType) -> Color {
        match (self, t) {
            (_, MsgType::User) => Color::Magenta,
            (Flavor::Agy, MsgType::Assistant) => Color::Blue,
            (_, MsgType::Assistant) => Color::Cyan,
            (Flavor::Agy, MsgType::System) => Color::LightBlue,
            (_, MsgType::System) => Color::Blue,
            (_, MsgType::Tool) => Color::Yellow,
            (_, MsgType::Result) => Color::Green,
            (_, MsgType::Status) => Color::Gray,
        }
    }
    fn has_model(self) -> bool {
        self != Flavor::Codex
    }
}

/// Model shown in the status bar: the latest `[MODEL:x]` system message, else the initial one.
pub fn current_model(messages: &[BufferedMessage], initial: Option<&str>) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter(|m| m.kind == MsgType::System)
        .find_map(|m| m.content.strip_prefix("[MODEL:").and_then(|r| r.find(']').filter(|&i| i > 0).map(|i| r[..i].to_owned())))
        .or_else(|| initial.map(str::to_owned))
}

/// Messages shown in the box (Gemini/Agy hide empty system, `[MODEL:` and Gemini's `Using model:`).
pub fn visible(flavor: Flavor, messages: &[BufferedMessage]) -> Vec<BufferedMessage> {
    messages
        .iter()
        .filter(|m| {
            if flavor == Flavor::Codex || m.kind != MsgType::System {
                return true;
            }
            !(m.content.trim().is_empty() || m.content.starts_with("[MODEL:") || (flavor == Flavor::Gemini && m.content.starts_with("Using model:")))
        })
        .cloned()
        .collect()
}

/// `formatMessage`: hard-wrap each line at `width - 10` UTF-16 units (TS slices by code unit;
/// we slice by char, identical for BMP text).
pub fn format_message(content: &str, terminal_width: u16) -> Vec<String> {
    let max = (terminal_width as usize).saturating_sub(10).max(1);
    let mut out = Vec::new();
    for line in content.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() <= max {
            out.push(line.to_owned());
        } else {
            out.extend(chars.chunks(max).map(|c| c.iter().collect::<String>()));
        }
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ui {
    Normal,
    Confirm(Instant),
    Exiting,
}

/// Pure Ctrl-C logic (`useInput`): returns the new state and whether to exit.
fn on_key(state: Ui, ctrl_c: bool, now: Instant) -> (Ui, bool) {
    match state {
        Ui::Exiting => (state, false),
        Ui::Confirm(t) if ctrl_c && now.duration_since(t) < CONFIRM => (Ui::Exiting, true),
        _ if ctrl_c => (Ui::Confirm(now), false),
        Ui::Confirm(_) => (Ui::Normal, false),
        Ui::Normal => (Ui::Normal, false),
    }
}

const CONFIRM: Duration = Duration::from_secs(15);

/// Draw one frame (testable with ratatui's TestBackend).
pub fn draw(f: &mut ratatui::Frame, flavor: Flavor, buffer: &MessageBuffer, initial_model: Option<&str>, confirm: bool, exiting: bool) {
    let area = f.area();
    let [main, bar] = Layout::vertical([Constraint::Length(area.height.saturating_sub(4)), Constraint::Min(0)]).areas(area);
    let msgs = buffer.messages();
    let vis = visible(flavor, &msgs);
    let (title, tcolor) = flavor.title();
    let mut lines = vec![
        Line::styled(title, Style::default().fg(tcolor).add_modifier(Modifier::BOLD)),
        Line::styled("─".repeat((area.width as usize).saturating_sub(4).min(60)), Style::default().fg(Color::Gray).add_modifier(Modifier::DIM)),
        Line::raw(""),
    ];
    let room = (area.height as usize).saturating_sub(10).max(1);
    if vis.is_empty() {
        lines.push(Line::styled("Waiting for messages...", Style::default().fg(Color::Gray).add_modifier(Modifier::DIM)));
    } else {
        let shown = &vis[vis.len().saturating_sub(room)..];
        let mut body: Vec<Line> = Vec::new();
        for (i, m) in shown.iter().enumerate() {
            let st = Style::default().fg(flavor.color(m.kind)).add_modifier(Modifier::DIM);
            body.extend(format_message(&m.content, area.width).into_iter().map(|l| Line::styled(l, st)));
            if flavor == Flavor::Codex || i + 1 < shown.len() {
                body.push(Line::raw(""));
            }
        }
        // overflow="hidden" on a bottom-anchored log: keep the newest lines that fit.
        let cap = (area.height as usize).saturating_sub(10);
        let skip = body.len().saturating_sub(cap.max(1));
        lines.extend(body.into_iter().skip(skip));
    }
    f.render_widget(Paragraph::new(lines).block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(Color::Gray)).padding(ratatui::widgets::Padding::horizontal(1))), main);

    let (running, rcolor) = flavor.running();
    let (border, mut status): (Color, Vec<Line>) = if exiting {
        (Color::Gray, vec![Line::styled("Exiting agent...", Style::default().fg(Color::Gray).add_modifier(Modifier::BOLD))])
    } else if confirm {
        (Color::Red, vec![Line::styled("⚠️  Press Ctrl-C again to exit the agent", Style::default().fg(Color::Red).add_modifier(Modifier::BOLD))])
    } else {
        let mut v = vec![Line::styled(running, Style::default().fg(rcolor).add_modifier(Modifier::BOLD))];
        if flavor.has_model() {
            if let Some(m) = current_model(&msgs, initial_model) {
                v.push(Line::from(Span::styled(format!("Model: {m}"), Style::default().fg(Color::Gray).add_modifier(Modifier::DIM))));
            }
        }
        (rcolor, v)
    };
    if std::env::var_os("DEBUG").is_some() {
        if let Ok(p) = std::env::var("HAPPY_LOG_PATH") {
            status.push(Line::styled(format!("Debug logs: {p}"), Style::default().fg(Color::Gray)));
        }
    }
    f.render_widget(Paragraph::new(status).alignment(Alignment::Center).block(Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(Style::default().fg(border))), bar);
}

/// A running display. `on_exit` fires once on the second Ctrl-C (TS `onExit`).
pub struct AgentDisplay {
    stop: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl AgentDisplay {
    /// `None` unless stdin and stdout are terminals (TS `hasTTY`).
    pub fn start(flavor: Flavor, buffer: MessageBuffer, initial_model: Option<String>, on_exit: impl Fn() + Send + 'static) -> Option<Self> {
        use std::io::IsTerminal;
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return None;
        }
        crossterm::terminal::enable_raw_mode().ok()?;
        let mut term = ratatui::Terminal::new(ratatui::backend::CrosstermBackend::new(std::io::stdout())).ok()?;
        let _ = term.clear();
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let st = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut ui = Ui::Normal;
            let mut last = (u64::MAX, ui);
            while !st.load(std::sync::atomic::Ordering::SeqCst) {
                if let Ui::Confirm(t) = ui {
                    if t.elapsed() >= CONFIRM {
                        ui = Ui::Normal;
                    }
                }
                let v = buffer.version();
                if (v, ui) != last {
                    last = (v, ui);
                    let _ = term.draw(|f| draw(f, flavor, &buffer, initial_model.as_deref(), matches!(ui, Ui::Confirm(_)), ui == Ui::Exiting));
                }
                if event::poll(Duration::from_millis(100)).unwrap_or(false) {
                    match event::read() {
                        Ok(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => {
                            let ctrl_c = code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL);
                            let (next, exit) = on_key(ui, ctrl_c, Instant::now());
                            ui = next;
                            if exit {
                                let _ = term.draw(|f| draw(f, flavor, &buffer, initial_model.as_deref(), false, true));
                                std::thread::sleep(Duration::from_millis(100));
                                on_exit();
                            }
                        }
                        Ok(Event::Resize(..)) => last.0 = u64::MAX,
                        _ => {}
                    }
                }
            }
            let _ = term.show_cursor();
        });
        Some(Self { stop, thread: Some(thread) })
    }

    /// Unmount + restore the terminal (TS `inkInstance.unmount()` + setRawMode(false)).
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
            let _ = crossterm::terminal::disable_raw_mode();
            println!();
        }
    }
}

impl Drop for AgentDisplay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_ops_match_ts() {
        let b = MessageBuffer::new();
        b.update_last_message("hel", MsgType::Assistant); // none yet -> add
        b.add_message("Thinking...", MsgType::System);
        b.update_last_message("lo", MsgType::Assistant);
        assert!(b.remove_last_message(MsgType::System));
        assert!(!b.remove_last_message(MsgType::Tool));
        let m = b.messages();
        assert_eq!((m.len(), m[0].id.as_str(), m[0].content.as_str()), (1, "msg-1", "hello"));
        b.add_message("x", MsgType::Tool);
        assert_eq!(b.messages()[1].id, "msg-3", "ids keep counting after removals");
        b.clear();
        b.add_message("y", MsgType::User);
        assert_eq!(b.messages()[0].id, "msg-1", "clear resets ids");
    }

    #[test]
    fn model_and_filters() {
        let b = MessageBuffer::new();
        b.add_message("[MODEL:gemini-2.5-pro]", MsgType::System);
        b.add_message("Using model: x", MsgType::System);
        b.add_message("  ", MsgType::System);
        b.add_message("[MODEL:gemini-3]", MsgType::System);
        b.add_message("hi", MsgType::Assistant);
        let m = b.messages();
        assert_eq!(current_model(&m, Some("init")).as_deref(), Some("gemini-3"));
        assert_eq!(current_model(&[], Some("init")).as_deref(), Some("init"));
        assert_eq!(visible(Flavor::Gemini, &m).len(), 1);
        assert_eq!(visible(Flavor::Agy, &m).len(), 2, "agy keeps `Using model:`");
        assert_eq!(visible(Flavor::Codex, &m).len(), 5, "codex filters nothing");
    }

    #[test]
    fn wraps_long_lines() {
        assert_eq!(format_message("abcdefghij\nxy", 15), vec!["abcde", "fghij", "xy"]);
    }

    #[test]
    fn ctrl_c_twice_exits_within_15s() {
        let t0 = Instant::now();
        let (s, e) = on_key(Ui::Normal, true, t0);
        assert!(matches!(s, Ui::Confirm(_)) && !e);
        assert_eq!(on_key(s, true, t0 + Duration::from_secs(1)), (Ui::Exiting, true));
        assert_eq!(on_key(s, false, t0).0, Ui::Normal, "other key resets");
        assert!(matches!(on_key(s, true, t0 + Duration::from_secs(16)).0, Ui::Confirm(_)), "expired confirmation re-arms");
        assert_eq!(on_key(Ui::Exiting, true, t0), (Ui::Exiting, false));
    }

    #[test]
    fn renders_frame() {
        let b = MessageBuffer::new();
        b.add_message("[MODEL:gemini-3]", MsgType::System);
        b.add_message("hello world", MsgType::Assistant);
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
        t.draw(|f| draw(f, Flavor::Gemini, &b, None, false, false)).unwrap();
        let text: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        for want in ["Gemini Agent Messages", "hello world", "Ctrl-C to exit", "Model: gemini-3"] {
            assert!(text.contains(want), "{want} missing");
        }
        t.draw(|f| draw(f, Flavor::Codex, &MessageBuffer::new(), None, true, false)).unwrap();
        let text: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Waiting for messages") && text.contains("Press Ctrl-C again to exit the agent"));
    }
}
