//! `api/pushNotifications.ts`: session notifications via the server, direct Expo fallback.

use std::time::{Duration, Instant};

use happy_protocol::state::Metadata;
use serde_json::{json, Map, Value};

use crate::api::{check, json as parse, ApiClient};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    Done,
    Permission,
    Question,
}

impl NotificationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Permission => "permission",
            Self::Question => "question",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Done => "It's ready!",
            Self::Permission => "Permission request",
            Self::Question => "Clarification needed",
        }
    }
}

/// `getSessionTitle`: summary text, else last path segment, else "Session".
pub fn session_title(metadata: Option<&Metadata>) -> String {
    if let Some(t) = metadata.and_then(|m| m.summary.as_ref()).map(|s| s.text.trim()).filter(|t| !t.is_empty()) {
        return t.to_owned();
    }
    let path = metadata.map(|m| m.path.trim()).unwrap_or("");
    path.split(['/', '\\']).rfind(|s| !s.is_empty()).unwrap_or("Session").to_owned()
}

/// Expo's `isExpoPushToken`.
pub fn is_expo_push_token(t: &str) -> bool {
    let bracket = (t.starts_with("ExponentPushToken[") || t.starts_with("ExpoPushToken[")) && t.ends_with(']');
    let uuid_like = {
        let parts: Vec<&str> = t.split('-').collect();
        parts.len() == 5 && [8, 4, 4, 4, 12].iter().zip(&parts).all(|(n, p)| p.len() == *n && p.chars().all(|c| c.is_ascii_alphanumeric()))
    };
    bracket || uuid_like
}

impl ApiClient {
    /// `sendSessionNotification`: posts to the server's push-event endpoint (falls back to direct
    /// Expo delivery when `data.sessionId` is missing). Fire-and-forget.
    pub fn send_session_notification(&self, kind: NotificationKind, metadata: Option<&Metadata>, data: Map<String, Value>) {
        let title = kind.title().to_owned();
        let body = session_title(metadata);
        let session_id = data.get("sessionId").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let mut payload = data;
        payload.insert("kind".into(), json!(kind.as_str()));
        payload.insert("sessionTitle".into(), json!(body));
        if let Some(sid) = &session_id {
            payload.insert("url".into(), json!(format!("/session/{}", socketio::engine::encode_uri_component(sid))));
        }
        let this = self.clone();
        tokio::spawn(async move {
            match session_id {
                Some(sid) => {
                    let req = happy_protocol::api::PushEventRequest { kind: kind.as_str().into(), title, body, data: payload };
                    let _ = check(
                        this.authed(this.http.post(this.url(&format!("/v1/sessions/{}/push-event", socketio::engine::encode_uri_component(&sid)))), "cli-daemon")
                            .timeout(Duration::from_secs(15))
                            .json(&req)
                            .send()
                            .await,
                    )
                    .await;
                }
                None => this.send_to_all_devices(&title, Some(&body), Some(Value::Object(payload))).await,
            }
        });
    }

    /// `fetchPushTokens` (3 attempts, exponential backoff).
    pub async fn fetch_push_tokens(&self) -> Vec<Value> {
        for attempt in 1..=3u32 {
            let r = check(self.authed(self.http.get(self.url("/v1/push-tokens")), "cli-daemon").send().await).await;
            match r {
                Ok(r) => return parse::<happy_protocol::api::PushTokensResponse>(r).await.map(|t| t.tokens).unwrap_or_default(),
                Err(_) if attempt < 3 => tokio::time::sleep(Duration::from_millis(1000 * 2u64.pow(attempt - 1))).await,
                Err(_) => {}
            }
        }
        Vec::new()
    }

    /// `sendToAllDevices` via Expo (`exp.host`), chunks of 100, retry up to 5 minutes.
    pub async fn send_to_all_devices(&self, title: &str, body: Option<&str>, data: Option<Value>) {
        let tokens = self.fetch_push_tokens().await;
        let messages: Vec<Value> = tokens
            .iter()
            .filter_map(|t| t["token"].as_str())
            .filter(|t| is_expo_push_token(t))
            .map(|to| {
                let mut m = json!({"to": to, "title": title, "sound": "default", "priority": "high"});
                if let Some(b) = body.filter(|b| !b.is_empty()) {
                    m["body"] = json!(b);
                }
                if let Some(d) = &data {
                    m["data"] = d.clone();
                }
                m
            })
            .collect();
        for chunk in messages.chunks(100) {
            let start = Instant::now();
            let mut attempt = 0u32;
            loop {
                let ok = match self.http.post("https://exp.host/--/api/v2/push/send").json(&chunk).send().await {
                    Ok(r) if r.status().is_success() => {
                        let v: Value = r.json().await.unwrap_or(Value::Null);
                        let tickets = v["data"].as_array().cloned().unwrap_or_default();
                        !(tickets.len() == chunk.len() && tickets.iter().all(|t| t["status"] == "error"))
                    }
                    _ => false,
                };
                if ok || start.elapsed() >= Duration::from_secs(300) {
                    break;
                }
                attempt += 1;
                let wait = Duration::from_millis((1000 * 2u64.pow(attempt)).min(30_000)).min(Duration::from_secs(300).saturating_sub(start.elapsed()));
                tokio::time::sleep(wait).await;
            }
        }
    }
}
