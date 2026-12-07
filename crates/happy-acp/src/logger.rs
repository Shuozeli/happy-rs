//! `ui/logger.ts` (file part) for the ACP runners: `logger.debug` lines go to
//! `<happyHome>/logs/<YYYY-MM-DD-HH-MM-SS>-pid-<pid>.log` once [`init`] was called (a no-op before,
//! e.g. in tests). `HAPPY_ACP_LOG_STDERR=1` mirrors them to stderr.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

static LOG_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn init(logs_dir: &Path) -> PathBuf {
    let _ = std::fs::create_dir_all(logs_dir);
    let p = logs_dir.join(format!(
        "{}-pid-{}.log",
        chrono::Local::now().format("%Y-%m-%d-%H-%M-%S"),
        std::process::id()
    ));
    *LOG_FILE.lock().unwrap() = Some(p.clone());
    p
}

pub fn log_path() -> Option<PathBuf> {
    LOG_FILE.lock().unwrap().clone()
}

pub fn debug(msg: impl AsRef<str>) {
    let line = format!(
        "[{}] {}\n",
        chrono::Local::now().format("%H:%M:%S%.3f"),
        msg.as_ref()
    );
    if std::env::var("HAPPY_ACP_LOG_STDERR").as_deref() == Ok("1") {
        eprint!("{line}");
    }
    let path = LOG_FILE.lock().unwrap().clone();
    if let Some(p) = path {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

/// `logger.debug(...)` with `format!` arguments.
#[macro_export]
macro_rules! debug {
    ($($t:tt)*) => { $crate::logger::debug(format!($($t)*)) };
}
