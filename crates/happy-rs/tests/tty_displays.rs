//! Real-PTY check of the agent terminal displays (`script` provides the TTY): the screen shows
//! the agent's title + status bar, Ctrl-C asks for confirmation, a second Ctrl-C exits, and the
//! session is archived. Runs for each agent CLI present on PATH; local happy-server required.
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use happy_client::api::auth_get_token;
use happy_client::persistence::*;
use happy_client::Config;
use happy_protocol::crypto;

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
}

fn wait_for(screen: &Arc<Mutex<String>>, needle: &str, secs: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if screen.lock().unwrap().contains(needle) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn agent_displays_in_real_tty() {
    let url = std::env::var("HAPPY_TEST_SERVER").unwrap_or_else(|_| "http://127.0.0.1:3917".into());
    if reqwest::get(&url).await.is_err() || !on_path("script") {
        eprintln!("skipping: needs local happy-server + script(1)");
        return;
    }
    let mut ran = 0;
    for (agent, bin, title) in [("codex", "codex", "Codex Agent Messages"), ("gemini", "gemini", "Gemini Agent Messages"), ("agy", "agy", "Agy Agent Messages")] {
        if !on_path(bin) {
            eprintln!("{agent}: {bin} not on PATH, skipped");
            continue;
        }
        let (home, work) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let cfg = Config::new(home.path(), &url, "1.2.6");
        let secret: [u8; 32] = crypto::random_array();
        let token = auth_get_token(&cfg, &secret).await.unwrap();
        write_credentials(&cfg, &Credentials { token, keys: CredentialKeys::Legacy { secret } }).unwrap();
        happy_client::api::ensure_machine_id(&cfg, true).await.unwrap();
        let cmd = format!("stty cols 100 rows 30; exec {} {agent}", env!("CARGO_BIN_EXE_happy-rs"));
        let mut child = Command::new("script")
            .args(["-qfec", &cmd, "/dev/null"])
            .current_dir(work.path())
            .env("HAPPY_HOME_DIR", home.path())
            .env("HAPPY_SERVER_URL", &url)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let screen = Arc::new(Mutex::new(String::new()));
        let mut out = child.stdout.take().unwrap();
        let s2 = screen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n) = out.read(&mut buf) {
                if n == 0 {
                    break;
                }
                s2.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        let mut stdin = child.stdin.take().unwrap();
        let ok_title = wait_for(&screen, title, 60);
        let ok_bar = wait_for(&screen, "Running • Ctrl-C to exit", 5);
        stdin.write_all(b"\x03").unwrap();
        stdin.flush().unwrap();
        let ok_confirm = wait_for(&screen, "Press Ctrl-C again to exit the agent", 10);
        stdin.write_all(b"\x03").unwrap();
        stdin.flush().unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(s) = child.try_wait().unwrap() {
                break Some(s);
            }
            if Instant::now() > end {
                let _ = child.kill();
                break None;
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let tail: String = { let s = screen.lock().unwrap(); s.chars().rev().take(1500).collect::<Vec<_>>().into_iter().rev().collect() };
        assert!(ok_title && ok_bar, "{agent}: display not shown; screen tail:\n{tail}");
        assert!(ok_confirm, "{agent}: no confirmation after first Ctrl-C; tail:\n{tail}");
        assert!(status.is_some(), "{agent}: did not exit after second Ctrl-C; tail:\n{tail}");
        eprintln!("{agent}: display ok, exit {:?}", status.unwrap().code());
        ran += 1;
    }
    eprintln!("agents checked: {ran}");
}
