//! `utils/caffeinate.ts`: keep a macOS machine awake while the daemon runs (`caffeinate -im`,
//! with `-w <daemon pid>` so it cannot outlive us). No-op elsewhere or when
//! `HAPPY_DISABLE_CAFFEINATE` is set.

use happy_client::Config;

pub fn start(cfg: &Config) -> Option<std::process::Child> {
    if cfg.disable_caffeinate || happy_client::config::platform() != "darwin" {
        return None;
    }
    std::process::Command::new("caffeinate")
        .args(["-im", "-w", &std::process::id().to_string()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
}

pub fn stop(child: Option<std::process::Child>) {
    if let Some(mut c) = child {
        let _ = c.kill();
        let _ = c.wait();
    }
}
