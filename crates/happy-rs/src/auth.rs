//! `commands/auth.ts` + `ui/auth.ts` + `ui/qrcode.ts`: `happy-rs auth login|logout|status`.

use std::io::{BufRead, Write};

use happy_client::api::{ensure_machine_id, AuthPoll, TerminalAuth};
use happy_client::config::hostname;
use happy_client::persistence::{clear_credentials, read_credentials, read_settings, update_settings};
use happy_client::Config;

fn prompt(q: &str) -> String {
    print!("{q}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    s.trim().to_owned()
}

/// `displayQRCode`: small unicode QR (half blocks), indented like qrcode-terminal `small`.
pub fn display_qr(url: &str) {
    println!("{}", "=".repeat(80));
    println!("📱 To authenticate, scan this QR code with your mobile device:");
    println!("{}", "=".repeat(80));
    if let Ok(code) = qrcode::QrCode::new(url.as_bytes()) {
        let w = code.width();
        let dark = |x: i64, y: i64| x >= 0 && y >= 0 && (x as usize) < w && (y as usize) < w && code[(x as usize, y as usize)] == qrcode::Color::Dark;
        let mut y = -1i64;
        while y < w as i64 + 1 {
            let mut line = " ".repeat(10);
            for x in -1..=w as i64 {
                line.push(match (dark(x, y), dark(x, y + 1)) {
                    (true, true) => ' ',
                    (true, false) => '▄',
                    (false, true) => '▀',
                    (false, false) => '█',
                });
            }
            println!("{line}");
            y += 2;
        }
    }
    println!("{}", "=".repeat(80));
}

fn open_browser(url: &str) -> bool {
    let cmd = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    std::process::Command::new(cmd).arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

/// `doAuth()` + `authAndSetupMachineIfNeeded()`: returns the machine id.
pub async fn login_interactive(cfg: &Config) -> Result<String, String> {
    if read_credentials(cfg).is_some() {
        return ensure_machine_id(cfg, false).await.map_err(|e| e.to_string());
    }
    println!("\nHow would you like to authenticate?\n  1) Mobile app (scan a QR code)\n  2) Web browser");
    let choice = prompt("Select [1/2]: ");
    let ta = TerminalAuth::start(cfg).await.map_err(|_| "Failed to create authentication request, please try again later.".to_string())?;
    if choice == "2" {
        let url = ta.web_url();
        println!("\nWeb Authentication\n\nOpening your browser...");
        if open_browser(&url) {
            println!("✓ Browser opened\n\nComplete authentication in your browser window.");
        } else {
            println!("Could not open browser automatically.");
        }
        println!("\nIf the browser did not open, please copy and paste this URL:\n{url}\n");
    } else {
        println!("\nMobile Authentication\n\nScan this QR code with your Happy mobile app:\n");
        let url = ta.mobile_url();
        display_qr(&url);
        println!("\nOr manually enter this URL:\n{url}\n");
    }
    let mut dots = 0usize;
    loop {
        match ta.poll().await {
            Ok(AuthPoll::Authorized(_)) => break,
            Ok(AuthPoll::Pending) => {}
            Err(e) => return Err(format!("Failed to check authentication status. Please try again. ({e})")),
        }
        print!("\rWaiting for authentication{}   ", ".".repeat(dots % 3 + 1));
        let _ = std::io::stdout().flush();
        dots += 1;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    println!("\n\n✓ Authentication successful\n");
    ensure_machine_id(cfg, true).await.map_err(|e| e.to_string())
}

async fn daemon_running(cfg: &Config) -> bool {
    happy_client::persistence::read_daemon_state(cfg).is_some_and(|s| happy_client::persistence::pid_alive(s.pid))
}

async fn stop_daemon(cfg: &Config) {
    let _ = happy_client::daemon_control::daemon_post(cfg, "/stop", &serde_json::json!({})).await;
}

pub async fn auth_command(cfg: Config, args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => {
            println!("\nhappy-rs auth - Authentication management\n\nUsage:\n  happy-rs auth login [--force]    Authenticate with Happy\n  happy-rs auth logout             Remove authentication and machine data\n  happy-rs auth status             Show authentication status\n\nOptions:\n  --force    Clear credentials, machine ID, and stop daemon before re-auth\n");
            0
        }
        Some("login") => {
            let force = args.iter().any(|a| a == "--force" || a == "-f");
            if force {
                println!("Force authentication requested.");
                stop_daemon(&cfg).await;
                let _ = clear_credentials(&cfg);
                println!("✓ Cleared credentials");
                let _ = update_settings(&cfg, |mut s| {
                    s.machine_id = None;
                    s
                })
                .await;
                println!("✓ Cleared machine ID\n");
            } else if read_credentials(&cfg).is_some() {
                if let Some(m) = read_settings(&cfg).machine_id {
                    println!("✓ Already authenticated\n  Machine ID: {m}\n  Host: {}\n  Use 'happy-rs auth login --force' to re-authenticate", hostname());
                    return 0;
                }
                println!("⚠️  Credentials exist but machine ID is missing\n  Fixing by setting up machine...\n");
            }
            match login_interactive(&cfg).await {
                Ok(m) => {
                    println!("\n✓ Authentication successful\n  Machine ID: {m}");
                    0
                }
                Err(e) => {
                    eprintln!("Authentication failed: {e}");
                    1
                }
            }
        }
        Some("logout") => {
            if read_credentials(&cfg).is_none() {
                println!("Not currently authenticated");
                return 0;
            }
            println!("This will log you out of Happy\n⚠️  You will need to re-authenticate to use Happy again");
            let a = prompt("Are you sure you want to log out? (y/N): ").to_lowercase();
            if a == "y" || a == "yes" {
                stop_daemon(&cfg).await;
                let _ = std::fs::remove_dir_all(&cfg.home_dir);
                println!("✓ Successfully logged out\n  Run \"happy-rs auth login\" to authenticate again");
            } else {
                println!("Logout cancelled");
            }
            0
        }
        Some("status") => {
            println!("\nAuthentication Status\n");
            let Some(c) = read_credentials(&cfg) else {
                println!("✗ Not authenticated\n  Run \"happy-rs auth login\" to authenticate");
                return 0;
            };
            println!("✓ Authenticated\n  Token: {}...", c.token.chars().take(30).collect::<String>());
            match read_settings(&cfg).machine_id {
                Some(m) => println!("✓ Machine registered\n  Machine ID: {m}\n  Host: {}", hostname()),
                None => println!("⚠️  Machine not registered\n  Run \"happy-rs auth login --force\" to fix this"),
            }
            println!("\n  Data directory: {}", cfg.home_dir.display());
            println!("{}", if daemon_running(&cfg).await { "✓ Daemon running" } else { "✗ Daemon not running" });
            0
        }
        Some(other) => {
            eprintln!("Unknown auth subcommand: {other}");
            1
        }
    }
}
