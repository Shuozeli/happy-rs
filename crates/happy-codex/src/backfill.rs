//! `utils/threadImageBackfill.ts`: replay a Codex thread (fork backfill) as session envelopes,
//! uploading the thread's local image inputs as `file` envelopes before their user message.

use std::future::Future;

use agent_runtime::queue::Attachment;
use happy_protocol::session::{EnvelopeOptions, SessionEnvelope};
use serde_json::Value;

use crate::images::detect_supported_image_type;
use crate::mapper::{map_codex_thread_item_to_session_envelopes, ThreadReplay};

fn local_image_paths(item: &Value) -> Vec<String> {
    if item.get("type").and_then(Value::as_str) != Some("userMessage") {
        return vec![];
    }
    let Some(content) = item.get("content").and_then(Value::as_array) else { return vec![] };
    content.iter().filter(|p| p["type"] == "localImage").filter_map(|p| p["path"].as_str()).filter(|p| !p.is_empty()).map(str::to_owned).collect()
}

async fn local_image_attachment(path: &str, index: usize) -> Option<Attachment> {
    let data = tokio::fs::read(path).await.ok()?;
    let t = detect_supported_image_type(&data)?;
    Some(Attachment { data, mime_type: t.mime_type.into(), name: format!("codex-image-{index}.{}", t.extension) })
}

/// `buildCodexThreadBackfillEnvelopes({thread, uploadLocalImage})`. `upload` gets the attachment
/// and the `{id, time, codexItemId}` envelope options; failures skip the image.
pub async fn build_codex_thread_backfill_envelopes<F, Fut>(thread: &Value, upload: F) -> Vec<SessionEnvelope>
where
    F: Fn(Attachment, EnvelopeOptions) -> Fut,
    Fut: Future<Output = Result<SessionEnvelope, String>>,
{
    let mut out = Vec::new();
    let mut replay = ThreadReplay::default();
    for turn in thread.get("turns").and_then(Value::as_array).into_iter().flatten() {
        let (start, started_at, completed_at) = replay.begin_turn(turn);
        out.push(start);
        for item in turn.get("items").and_then(Value::as_array).into_iter().flatten() {
            let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            for (i, path) in local_image_paths(item).iter().enumerate() {
                let Some(a) = local_image_attachment(path, i + 1).await else { continue };
                let opts = EnvelopeOptions { id: Some(format!("{item_id}:image:{}", i + 1)), time: Some(started_at), codex_item_id: Some(item_id.clone()), ..Default::default() };
                if let Ok(e) = upload(a, opts).await {
                    out.push(e);
                }
            }
            out.extend(map_codex_thread_item_to_session_envelopes(turn, item, started_at, completed_at, &mut replay.state));
        }
        out.extend(replay.end_turn(turn, completed_at));
    }
    out
}
