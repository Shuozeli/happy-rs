//! `ui/logger.ts` (file part): the daemon writes `<logs>/<YYYY-MM-DD-HH-MM-SS>-pid-<pid>-daemon.log`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOG_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// `createTimestampForFilename` (sv-SE local time with `[: ]` -> `-`) + `-pid-<pid>`.
pub fn log_file_name(daemon: bool) -> String {
    let ts = chrono::Local::now().format("%Y-%m-%d-%H-%M-%S");
    let pid = std::process::id();
    if daemon {
        format!("{ts}-pid-{pid}-daemon.log")
    } else {
        format!("{ts}-pid-{pid}.log")
    }
}

/// Start logging to a new daemon log file in `logs_dir`; returns its path.
pub fn init_daemon_log(logs_dir: &Path) -> PathBuf {
    let _ = std::fs::create_dir_all(logs_dir);
    let p = logs_dir.join(log_file_name(true));
    *LOG_FILE.lock().unwrap() = Some(p.clone());
    p
}

pub fn log_path() -> Option<PathBuf> {
    LOG_FILE.lock().unwrap().clone()
}

/// `logger.debug`: `[HH:MM:SS.mmm] message` appended to the log file (silently no-op otherwise).
pub fn debug(msg: impl AsRef<str>) {
    let path = LOG_FILE.lock().unwrap().clone();
    let line = format!("[{}] {}\n", chrono::Local::now().format("%H:%M:%S%.3f"), msg.as_ref());
    if let Some(p) = path {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = f.write_all(line.as_bytes());
        }
    }
    if std::env::var_os("HAPPY_DAEMON_LOG_STDERR").is_some() {
        eprint!("{line}");
    }
}

#[macro_export]
macro_rules! dlog {
    ($($t:tt)*) => { $crate::logger::debug(format!($($t)*)) };
}

/// JS `new Date().toLocaleString()` in the en-US locale: `12/6/2026, 6:09:46 PM`.
pub fn js_locale_now() -> String {
    chrono::Local::now().format("%-m/%-d/%Y, %-I:%M:%S %p").to_string()
}

/// `listDaemonLogFiles`/`getLatestDaemonLog`: newest `*-daemon.log` first, but the path the
/// running daemon recorded in `daemon.state.json` wins.
pub fn list_daemon_logs(logs_dir: &Path, recorded: Option<&str>) -> Vec<PathBuf> {
    let mut logs: Vec<(PathBuf, std::time::SystemTime)> = std::fs::read_dir(logs_dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().ends_with("-daemon.log"))
                .filter_map(|e| Some((e.path(), e.metadata().ok()?.modified().ok()?)))
                .collect()
        })
        .unwrap_or_default();
    logs.sort_by_key(|l| std::cmp::Reverse(l.1));
    let mut out: Vec<PathBuf> = logs.into_iter().map(|(p, _)| p).collect();
    if let Some(r) = recorded.map(PathBuf::from).filter(|p| p.exists()) {
        out.retain(|p| p != &r);
        out.insert(0, r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_listing() {
        let n = log_file_name(true);
        assert!(n.ends_with(&format!("-pid-{}-daemon.log", std::process::id())) && n.len() > 30, "{n}");
        assert!(!log_file_name(false).contains("daemon"));
        let s = js_locale_now();
        assert!(s.contains(", ") && (s.ends_with(" AM") || s.ends_with(" PM")), "{s}");

        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("2026-01-01-00-00-00-pid-1-daemon.log");
        let b = d.path().join("2026-01-02-00-00-00-pid-2-daemon.log");
        std::fs::write(&a, "a").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&b, "b").unwrap();
        std::fs::write(d.path().join("x.log"), "").unwrap();
        assert_eq!(list_daemon_logs(d.path(), None), vec![b.clone(), a.clone()]);
        assert_eq!(list_daemon_logs(d.path(), Some(a.to_str().unwrap())), vec![a.clone(), b.clone()]);
        assert_eq!(list_daemon_logs(d.path(), Some("/nonexistent")), vec![b, a]);
    }
}
