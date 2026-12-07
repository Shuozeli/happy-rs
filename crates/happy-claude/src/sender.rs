//! apiSession `sendClaudeSessionMessage` / `closeClaudeSessionTurn`: transcript lines -> session
//! envelopes (via the ported mapper) + side effects (usage report, summary -> metadata).

use std::sync::Mutex;

use happy_client::SessionClient;
use happy_protocol::session::TurnEndStatus;
use happy_protocol::state::Summary;
use serde_json::Value;
use session_mappers::mapper::{close_claude_turn_with_status, map_claude_log_message_to_session_envelopes, ClaudeSessionProtocolState};

pub struct ClaudeSender {
    client: SessionClient,
    state: Mutex<ClaudeSessionProtocolState>,
}

impl ClaudeSender {
    pub fn new(client: SessionClient) -> Self {
        Self { client, state: Mutex::new(ClaudeSessionProtocolState::default()) }
    }

    pub fn send(&self, body: &Value) {
        let mapped = {
            let mut st = self.state.lock().unwrap();
            let r = map_claude_log_message_to_session_envelopes(body, &mut st);
            if let Ok(m) = &r {
                st.current_turn_id = m.current_turn_id.clone();
            }
            r
        };
        if let Ok(m) = mapped {
            self.client.send_envelopes(m.envelopes);
        }
        self.side_effects(body);
    }

    fn side_effects(&self, body: &Value) {
        if body["type"] == "assistant" {
            let u = &body["message"]["usage"];
            if u.is_object() {
                let n = |k: &str| u[k].as_u64().unwrap_or(0);
                self.client.send_usage(n("input_tokens"), n("output_tokens"), n("cache_creation_input_tokens"), n("cache_read_input_tokens"), body["message"]["model"].as_str());
            }
        }
        if body["type"] == "summary" && body.get("leafUuid").is_some() {
            if let Some(text) = body["summary"].as_str().map(str::to_owned) {
                let c = self.client.clone();
                tokio::spawn(async move {
                    c.update_metadata(move |mut m| {
                        m.summary = Some(Summary { text: text.clone(), updated_at: happy_protocol::session::now_ms(), extra: Default::default() });
                        m
                    })
                    .await
                });
            }
        }
    }

    pub fn close_turn(&self, status: TurnEndStatus) {
        let mapped = {
            let mut st = self.state.lock().unwrap();
            let r = close_claude_turn_with_status(&mut st, status);
            if let Ok(m) = &r {
                st.current_turn_id = m.current_turn_id.clone();
            }
            r
        };
        if let Ok(m) = mapped {
            self.client.send_envelopes(m.envelopes);
        }
    }
}
