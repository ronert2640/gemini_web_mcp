//! Response JSON rendering and low-allocation SSE frame encoding for Chat, Responses, and Gemini.
//!
//! Honors the zero-fake-token invariant: `usage: null` on Chat/Responses, no `usageMetadata` on Gemini.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::protocol::{random_hex_16, WorkerEnvelope};

pub const SSE_CHUNK_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireRoute {
    Chat,
    Responses,
    Vertex,
    Gemini,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Render a validated `WorkerEnvelope` into the target API's JSON response object.
pub fn render_json(route: WireRoute, env: &WorkerEnvelope) -> Value {
    let uid = random_hex_16();
    let now = unix_now();
    match route {
        WireRoute::Chat => json!({
            "id": format!("chatcmpl-{uid}"),
            "object": "chat.completion",
            "created": now,
            "model": env.model,
            "usage": Value::Null,
            "choices": [{
                "index": 0,
                "finish_reason": "stop",
                "message": {
                    "role": "assistant",
                    "content": env.response,
                }
            }]
        }),
        WireRoute::Responses => json!({
            "id": format!("resp_{uid}"),
            "object": "response",
            "created_at": now,
            "model": env.model,
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "id": format!("msg_{uid}"),
                "content": [{
                    "type": "output_text",
                    "text": env.response,
                    "annotations": []
                }]
            }],
            "usage": Value::Null,
            "error": Value::Null
        }),
        WireRoute::Vertex | WireRoute::Gemini => json!({
            "candidates": [{
                "index": 0,
                "content": {
                    "role": "model",
                    "parts": [{ "text": env.response }]
                },
                "finishReason": "STOP"
            }],
            "modelVersion": env.model
        }),
    }
}

/// Split `s` into char-boundary-safe chunks of at most `chunk_chars` Unicode scalar values.
pub fn split_chars(s: &str, chunk_chars: usize) -> Vec<&str> {
    assert!(chunk_chars > 0);
    if s.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::with_capacity(s.len() / chunk_chars + 1);
    let mut start = 0usize;
    let mut count = 0usize;
    for (idx, _) in s.char_indices() {
        if count == chunk_chars {
            chunks.push(&s[start..idx]);
            start = idx;
            count = 0;
        }
        count += 1;
    }
    if start < s.len() {
        chunks.push(&s[start..]);
    }
    chunks
}

/// Append a JSON-escaped string (including surrounding quotes) directly to `buf` without
/// intermediate `serde_json::Value` heap trees.
#[inline]
fn push_json_str(buf: &mut String, s: &str) {
    // Fast path for ASCII without control chars, quotes, or backslashes (common case).
    if s.bytes()
        .all(|b| b >= 0x20 && b != b'"' && b != b'\\' && b < 0x80)
    {
        buf.push('"');
        buf.push_str(s);
        buf.push('"');
    } else if let Ok(escaped) = serde_json::to_string(s) {
        buf.push_str(&escaped);
    } else {
        buf.push_str("\"\"");
    }
}

/// Encode a rendered JSON result into complete wire SSE frames.
/// Uses pre-formatted JSON templates to avoid N× `serde_json::Value` tree allocations.
pub fn encode_sse_frames(route: WireRoute, result: &Value) -> Vec<String> {
    match route {
        WireRoute::Gemini | WireRoute::Vertex => {
            let data = serde_json::to_string(result).unwrap_or_default();
            vec![format!("data: {data}\n\n")]
        }
        WireRoute::Chat => {
            let id = result["id"].as_str().unwrap_or("");
            let created = result["created"].as_u64().unwrap_or(0);
            let model = result["model"].as_str().unwrap_or("");
            let content = result["choices"][0]["message"]["content"]
                .as_str()
                .unwrap_or("");
            let finish_reason = result["choices"][0]["finish_reason"]
                .as_str()
                .unwrap_or("stop");

            let parts = split_chars(content, SSE_CHUNK_CHARS);
            let mut frames = Vec::with_capacity(parts.len() + 3);

            // Invariant prefix shared by every chunk in this completion stream.
            let mut prefix = String::with_capacity(128);
            prefix.push_str("data: {\"id\":");
            push_json_str(&mut prefix, id);
            let _ = write!(
                prefix,
                ",\"object\":\"chat.completion.chunk\",\"created\":{created},\"model\":"
            );
            push_json_str(&mut prefix, model);
            prefix.push_str(",\"usage\":null,\"choices\":[{\"index\":0,\"delta\":");

            let mut opening = String::with_capacity(prefix.len() + 48);
            opening.push_str(&prefix);
            opening.push_str("{\"role\":\"assistant\"},\"finish_reason\":null}]}\n\n");
            frames.push(opening);

            for part in parts {
                let mut f = String::with_capacity(prefix.len() + part.len() + 48);
                f.push_str(&prefix);
                f.push_str("{\"content\":");
                push_json_str(&mut f, part);
                f.push_str("},\"finish_reason\":null}]}\n\n");
                frames.push(f);
            }

            let mut closing = String::with_capacity(prefix.len() + 48);
            closing.push_str(&prefix);
            closing.push_str("{},\"finish_reason\":");
            push_json_str(&mut closing, finish_reason);
            closing.push_str("}]}\n\n");
            frames.push(closing);

            frames.push("data: [DONE]\n\n".to_string());
            frames
        }
        WireRoute::Responses => {
            let item = &result["output"][0];
            let item_id = item["id"].as_str().unwrap_or("");
            let part = &item["content"][0];
            let text = part["text"].as_str().unwrap_or("");

            let mut pending = result.clone();
            if let Some(obj) = pending.as_object_mut() {
                obj.insert("output".into(), json!([]));
                obj.insert("status".into(), json!("in_progress"));
            }
            let mut opening = item.clone();
            if let Some(obj) = opening.as_object_mut() {
                obj.insert("status".into(), json!("in_progress"));
                obj.insert("content".into(), json!([]));
            }
            let mut empty_part = part.clone();
            if let Some(obj) = empty_part.as_object_mut() {
                obj.insert("text".into(), json!(""));
            }

            let text_chunks = split_chars(text, SSE_CHUNK_CHARS);
            let mut frames = Vec::with_capacity(text_chunks.len() + 8);
            let mut seq = 0usize;

            fn push_ev(frames: &mut Vec<String>, seq: &mut usize, ev_type: &str, mut val: Value) {
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("sequence_number".into(), json!(*seq));
                }
                *seq += 1;
                frames.push(format!(
                    "event: {ev_type}\ndata: {}\n\n",
                    serde_json::to_string(&val).unwrap_or_default()
                ));
            }

            push_ev(
                &mut frames,
                &mut seq,
                "response.created",
                json!({"type": "response.created", "response": pending}),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.in_progress",
                json!({"type": "response.in_progress", "response": pending}),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.output_item.added",
                json!({"type": "response.output_item.added", "output_index": 0, "item": opening}),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.content_part.added",
                json!({
                    "type": "response.content_part.added",
                    "output_index": 0,
                    "item_id": item_id,
                    "content_index": 0,
                    "part": empty_part
                }),
            );

            // Fast zero-Value-allocation loop for output_text.delta chunks.
            let mut delta_prefix = String::with_capacity(128);
            delta_prefix.push_str(
                "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"item_id\":",
            );
            push_json_str(&mut delta_prefix, item_id);
            delta_prefix.push_str(",\"content_index\":0,\"delta\":");
            for chunk in text_chunks {
                let mut f = String::with_capacity(delta_prefix.len() + chunk.len() + 40);
                f.push_str(&delta_prefix);
                push_json_str(&mut f, chunk);
                let _ = write!(f, ",\"sequence_number\":{seq}}}\n\n");
                seq += 1;
                frames.push(f);
            }

            push_ev(
                &mut frames,
                &mut seq,
                "response.output_text.done",
                json!({
                    "type": "response.output_text.done",
                    "output_index": 0,
                    "item_id": item_id,
                    "content_index": 0,
                    "text": text
                }),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.content_part.done",
                json!({
                    "type": "response.content_part.done",
                    "output_index": 0,
                    "item_id": item_id,
                    "content_index": 0,
                    "part": part
                }),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.output_item.done",
                json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
            );
            push_ev(
                &mut frames,
                &mut seq,
                "response.completed",
                json!({"type": "response.completed", "response": result}),
            );
            frames
        }
    }
}

/// Encode Chat/Responses/Gemini SSE frames directly into a single contiguous `String` buffer
/// (used by high-throughput streaming and microbenchmarks).
pub fn encode_sse_blob(route: WireRoute, result: &Value) -> String {
    let frames = encode_sse_frames(route, result);
    let cap: usize = frames.iter().map(String::len).sum();
    let mut out = String::with_capacity(cap);
    for f in frames {
        out.push_str(&f);
    }
    out
}

/// Render a terminal SSE error event frame.
pub fn encode_sse_error(route: WireRoute, label: &str) -> String {
    match route {
        WireRoute::Responses => {
            let ev = json!({
                "type": "error",
                "code": label,
                "message": label,
                "param": Value::Null,
                "sequence_number": 0
            });
            format!(
                "event: error\ndata: {}\n\n",
                serde_json::to_string(&ev).unwrap_or_default()
            )
        }
        WireRoute::Chat | WireRoute::Vertex | WireRoute::Gemini => {
            let ev = json!({"error": {"code": label, "message": label}});
            format!("data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())
        }
    }
}
