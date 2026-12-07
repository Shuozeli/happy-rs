//! `commands/connect/authenticateGemini.ts` + the gemini branch of `commands/connect.ts`
//! (`happy connect gemini`): Google OAuth (PKCE, local callback server), token registration with
//! the Happy server and the local `~/.gemini/oauth_creds.json` sync.

use std::time::Duration;

use base64::Engine;
use happy_client::{ApiClient, Config};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::config::GeminiPaths;

pub const CLIENT_ID: &str =
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com";
pub const CLIENT_SECRET: &str = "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";
pub const AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const DEFAULT_PORT: u16 = 54545;
pub const SCOPES: &str = "https://www.googleapis.com/auth/cloud-platform https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/userinfo.profile";
const SUCCESS_URL: &str = "https://developers.google.com/gemini-code-assist/auth_success_gemini";
const FAILURE_URL: &str = "https://developers.google.com/gemini-code-assist/auth_failure_gemini";

/// `generatePKCE()` -> (verifier, challenge).
pub fn generate_pkce() -> (String, String) {
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let verifier: String = b64
        .encode(rand::random::<[u8; 32]>())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-._~".contains(*c))
        .collect();
    let challenge = b64.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// `generateState()`.
pub fn generate_state() -> String {
    rand::random::<[u8; 32]>()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `URLSearchParams` encoding (`application/x-www-form-urlencoded`, spaces as `+`).
pub fn form_encode(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                    (b as char).to_string()
                }
                b' ' => "+".into(),
                b => format!("%{b:02X}"),
            })
            .collect()
    }
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn form_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                Some(v) => {
                    out.push(v);
                    i += 2;
                }
                None => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The authorization URL opened in the browser.
pub fn authorization_url(port: u16, challenge: &str, state: &str) -> String {
    let redirect = format!("http://localhost:{port}/oauth2callback");
    let q = form_encode(&[
        ("client_id", CLIENT_ID),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("scope", SCOPES),
        ("access_type", "offline"),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("prompt", "consent"),
    ]);
    format!("{AUTHORIZE_URL}?{q}")
}

/// `exchangeCodeForTokens`.
pub async fn exchange_code_for_tokens(
    token_url: &str,
    code: &str,
    verifier: &str,
    port: u16,
) -> Result<Value, String> {
    let redirect = format!("http://localhost:{port}/oauth2callback");
    let body = form_encode(&[
        ("grant_type", "authorization_code"),
        ("client_id", CLIENT_ID),
        ("client_secret", CLIENT_SECRET),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", &redirect),
    ]);
    let r = reqwest::Client::new()
        .post(token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !r.status().is_success() {
        return Err(format!(
            "Token exchange failed: {}",
            r.text().await.unwrap_or_default()
        ));
    }
    r.json().await.map_err(|e| e.to_string())
}

async fn respond(
    stream: &mut tokio::net::TcpStream,
    status: &str,
    location: Option<&str>,
    body: &str,
) {
    let loc = location
        .map(|l| format!("Location: {l}\r\n"))
        .unwrap_or_default();
    let _ = stream
        .write_all(
            format!(
                "HTTP/1.1 {status}\r\n{loc}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await;
    let _ = stream.shutdown().await;
}

/// `startCallbackServer` on an already-bound listener: waits for `/oauth2callback`.
pub async fn wait_for_callback(
    listener: TcpListener,
    state: &str,
    verifier: &str,
    port: u16,
    token_url: &str,
) -> Result<Value, String> {
    let fut = async {
        loop {
            let (mut stream, _) = listener.accept().await.map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 16 * 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let target = req.split_whitespace().nth(1).unwrap_or("/").to_owned();
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            if path != "/oauth2callback" {
                drop(stream);
                continue;
            }
            let params: Map<String, Value> = query
                .split('&')
                .filter(|s| !s.is_empty())
                .map(|kv| kv.split_once('=').unwrap_or((kv, "")))
                .map(|(k, v)| (form_decode(k), Value::String(form_decode(v))))
                .collect();
            let get = |k: &str| params.get(k).and_then(Value::as_str).map(str::to_owned);
            if let Some(e) = get("error") {
                respond(&mut stream, "302 Found", Some(FAILURE_URL), "").await;
                return Err(format!("Authentication error: {e}"));
            }
            if get("state").as_deref() != Some(state) {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    None,
                    "State mismatch. Possible CSRF attack",
                )
                .await;
                return Err("Invalid state parameter".into());
            }
            let Some(code) = get("code").filter(|c| !c.is_empty()) else {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    None,
                    "No authorization code received",
                )
                .await;
                return Err("No authorization code received".into());
            };
            return match exchange_code_for_tokens(token_url, &code, verifier, port).await {
                Ok(t) => {
                    respond(&mut stream, "302 Found", Some(SUCCESS_URL), "").await;
                    Ok(t)
                }
                Err(e) => {
                    respond(
                        &mut stream,
                        "500 Internal Server Error",
                        None,
                        "Token exchange failed",
                    )
                    .await;
                    Err(e)
                }
            };
        }
    };
    tokio::time::timeout(Duration::from_secs(5 * 60), fut)
        .await
        .unwrap_or_else(|_| Err("Authentication timeout".into()))
}

/// `authenticateGemini()`: full browser OAuth flow; returns the token response.
pub async fn authenticate_gemini() -> Result<Value, String> {
    println!("🚀 Starting Google Gemini authentication...");
    let (verifier, challenge) = generate_pkce();
    let state = generate_state();
    let listener = match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)).await {
        Ok(l) => l,
        Err(_) => {
            println!("Port {DEFAULT_PORT} is in use, finding an available port...");
            TcpListener::bind(("127.0.0.1", 0))
                .await
                .map_err(|e| e.to_string())?
        }
    };
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    println!("📡 Using callback port: {port}");
    let url = authorization_url(port, &challenge, &state);
    println!("\n📋 Opening browser for authentication...");
    println!("If browser doesn't open, visit this URL:");
    println!("\n{url}\n");
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "start"
    } else {
        "xdg-open"
    };
    if std::process::Command::new(opener)
        .arg(&url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| !s.success())
        .unwrap_or(true)
    {
        println!("⚠️  Could not open browser automatically");
    }
    match wait_for_callback(listener, &state, &verifier, port, TOKEN_URL).await {
        Ok(t) => {
            println!("\n🎉 Authentication successful!");
            println!("✅ OAuth tokens received");
            Ok(t)
        }
        Err(e) => {
            eprintln!("\n❌ Failed to authenticate with Google");
            Err(e)
        }
    }
}

/// `updateLocalGeminiCredentials(tokens)`.
pub fn update_local_gemini_credentials(
    paths: &GeminiPaths,
    tokens: &Value,
) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(paths.config_dir())?;
    let t = |k: &str| {
        tokens
            .get(k)
            .filter(|v| session_mappers::js::truthy(Some(v)))
            .cloned()
    };
    let mut c = Map::new();
    c.insert(
        "access_token".into(),
        tokens.get("access_token").cloned().unwrap_or(Value::Null),
    );
    c.insert(
        "token_type".into(),
        t("token_type").unwrap_or_else(|| json!("Bearer")),
    );
    c.insert(
        "scope".into(),
        t("scope").unwrap_or_else(|| json!("https://www.googleapis.com/auth/cloud-platform")),
    );
    for k in ["refresh_token", "id_token", "expires_in"] {
        if let Some(v) = t(k) {
            c.insert(k.into(), v);
        }
    }
    let p = paths.oauth_creds_file();
    std::fs::write(&p, serde_json::to_string_pretty(&Value::Object(c)).unwrap())?;
    Ok(p)
}

/// `happy connect gemini`. Returns the exit code.
pub async fn connect_gemini(cfg: &Config) -> i32 {
    println!("\n🔌 Connecting Gemini to Happy cloud\n");
    let Some(creds) = happy_client::persistence::read_credentials(cfg) else {
        println!("⚠️  Not authenticated with Happy");
        println!("  Please run \"happy auth login\" first");
        return 1;
    };
    let api = ApiClient::new(cfg.clone(), creds);
    println!("🚀 Registering Gemini token with server");
    let tokens = match authenticate_gemini().await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    if let Err(e) = api
        .register_vendor_token("gemini", &json!({"oauth": tokens}))
        .await
    {
        eprintln!("Error: {e}");
        return 1;
    }
    println!("✅ Gemini token registered with server");
    match update_local_gemini_credentials(&GeminiPaths::default(), &tokens) {
        Ok(p) => println!("  Updated local credentials: {}", p.display()),
        Err(e) => println!("  ⚠️ Could not update local credentials: {e}"),
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_and_url() {
        let (v, c) = generate_pkce();
        assert_eq!(v.len(), 43);
        assert_eq!(
            c,
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes()))
        );
        assert_eq!(generate_state().len(), 64);
        let u = authorization_url(54545, "ch", "st");
        assert!(u.starts_with("https://accounts.google.com/o/oauth2/v2/auth?client_id=681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A54545%2Foauth2callback&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcloud-platform+https"));
        assert!(u.ends_with("&state=st&prompt=consent"));
        assert_eq!(form_decode("a+b%2Fc%3"), "a b/c%3");
    }

    #[tokio::test]
    async fn callback_flow() {
        // Fake token endpoint.
        let tok = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tok_url = format!("http://{}/token", tok.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = tok.accept().await.unwrap();
            let mut b = vec![0u8; 8192];
            let n = s.read(&mut b).await.unwrap();
            let req = String::from_utf8_lossy(&b[..n]).into_owned();
            assert!(
                req.contains("grant_type=authorization_code")
                    && req.contains("code=abc")
                    && req.contains("code_verifier=ver")
            );
            let body = r#"{"access_token":"at","token_type":"Bearer","expires_in":3599,"scope":"s","id_token":"x.y.z"}"#;
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes()).await;
        });
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let waiter =
            tokio::spawn(async move { wait_for_callback(l, "st", "ver", port, &tok_url).await });
        let r = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap()
            .get(format!(
                "http://127.0.0.1:{port}/oauth2callback?code=abc&state=st"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 302);
        let tokens = waiter.await.unwrap().unwrap();
        assert_eq!(tokens["access_token"], "at");
        let d = tempfile::tempdir().unwrap();
        let p = update_local_gemini_credentials(
            &GeminiPaths {
                home: d.path().into(),
            },
            &tokens,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(
            v,
            json!({"access_token": "at", "token_type": "Bearer", "scope": "s", "id_token": "x.y.z", "expires_in": 3599})
        );
    }
}
