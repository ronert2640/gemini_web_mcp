//! Response JSON rendering and low-allocation SSE frame encoding for
//! OpenAI Chat, OpenAI Responses, Anthropic Messages, and Gemini/Vertex.
//!
//! Honors the zero-fake-token invariant: `usage: null` on Chat/Responses/Anthropic,
//! no `usageMetadata` on Gemini. Supports both verified-completion SSE and live incremental SSE,
//! optional reasoning/thinking output, and optional client tool-call rendering.

use std::fmt::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::protocol::{random_hex_16, WorkerEnvelope};
use crate::tool_bridge::{extract_tool_calls, ParsedToolCall};

pub const SSE_CHUNK_CHARS: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireRoute {
    Chat,
    Responses,
    Anthropic,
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
    render_json_with_options(route, env, false)
}

/// Render a validated `WorkerEnvelope` with optional `<client_tool_call>` extraction.
pub fn render_json_with_options(
    route: WireRoute,
    env: &WorkerEnvelope,
    parse_tools: bool,
) -> Value {
    let uid = random_hex_16();
    let now = unix_now();
    let (clean_text, tool_calls): (String, Vec<ParsedToolCall>) = if parse_tools {
        extract_tool_calls(&env.response)
    } else {
        (env.response.clone(), Vec::new())
    };
    let reasoning = env
        .reasoning
        .as_deref()
        .filter(|s| !s.trim().is_empty());

    match route {
        WireRoute::Chat => {
            let mut msg = serde_json::Map::new();
            msg.insert("role".into(), json!("assistant"));
            if tool_calls.is_empty() || !clean_text.is_empty() {
                msg.insert("content".into(), json!(clean_text));
            } else {
                msg.insert("content".into(), Value::Null);
            }
            if let Some(r) = reasoning {
                msg.insert("reasoning_content".into(), json!(r));
            }
            if !tool_calls.is_empty() {
                let tcs: Vec<Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        json!({
                            "id": tc.id,
                            "type": "function",
                            "function": {
                                "name": tc.name,
                                "arguments": tc.arguments,
                            }
                        })
                    })
                    .collect();
                msg.insert("tool_calls".into(), Value::Array(tcs));
            }
            let finish_reason = if tool_calls.is_empty() {
                "stop"
            } else {
                "tool_calls"
            };
            json!({
                "id": format!("chatcmpl-{uid}"),
                "object": "chat.completion",
                "created": now,
                "model": env.model,
                "usage": Value::Null,
                "choices": [{
                    "index": 0,
                    "finish_reason": finish_reason,
                    "message": Value::Object(msg),
                }]
            })
        }
        WireRoute::Responses => {
            let mut output = Vec::new();
            if let Some(r) = reasoning {
                output.push(json!({
                    "type": "reasoning",
                    "id": format!("rs_{uid}"),
                    "summary": [{"type": "summary_text", "text": r}],
                }));
            }
            if !clean_text.is_empty() || tool_calls.is_empty() {
                output.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "id": format!("msg_{uid}"),
                    "content": [{
                        "type": "output_text",
                        "text": clean_text,
                        "annotations": []
                    }]
                }));
            }
            for (idx, tc) in tool_calls.iter().enumerate() {
                output.push(json!({
                    "type": "function_call",
                    "id": format!("fc_{uid}_{idx}"),
                    "call_id": tc.id,
                    "name": tc.name,
                    "arguments": tc.arguments,
                    "status": "completed",
                }));
            }
            json!({
                "id": format!("resp_{uid}"),
                "object": "response",
                "created_at": now,
                "model": env.model,
                "status": "completed",
                "output": output,
                "usage": Value::Null,
                "error": Value::Null
            })
        }
        WireRoute::Anthropic => {
            let mut content = Vec::new();
            if let Some(r) = reasoning {
                content.push(json!({
                    "type": "thinking",
                    "thinking": r,
                }));
            }
            if !clean_text.is_empty() {
                content.push(json!({
                    "type": "text",
                    "text": clean_text,
                }));
            }
            for tc in &tool_calls {
                let input: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                content.push(json!({
                    "type": "tool_use",
                    "id": tc.id,
                    "name": tc.name,
                    "input": input,
                }));
            }
            if content.is_empty() {
                content.push(json!({"type": "text", "text": ""}));
            }
            let stop_reason = if tool_calls.is_empty() {
                "end_turn"
            } else {
                "tool_use"
            };
            json!({
                "id": format!("msg_{uid}"),
                "type": "message",
                "role": "assistant",
                "model": env.model,
                "content": content,
                "stop_reason": stop_reason,
                "stop_sequence": Value::Null,
                "usage": Value::Null
            })
        }
        WireRoute::Vertex | WireRoute::Gemini => {
            let mut parts = Vec::new();
            if let Some(r) = reasoning {
                parts.push(json!({"thought": true, "text": r}));
            }
            if !clean_text.is_empty() || tool_calls.is_empty() {
                parts.push(json!({"text": clean_text}));
            }
            for tc in &tool_calls {
                let args: Value = serde_json::from_str(&tc.arguments).unwrap_or_else(|_| json!({}));
                parts.push(json!({
                    "functionCall": {
                        "name": tc.name,
                        "args": args,
                    }
                }));
            }
            json!({
                "candidates": [{
                    "index": 0,
                    "content": {
                        "role": "model",
                        "parts": parts,
                    },
                    "finishReason": "STOP"
                }],
                "modelVersion": env.model
            })
        }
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

#[inline]
fn push_json_str(buf: &mut String, s: &str) {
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

/// Stateful incremental SSE encoder for true live streaming (low TTFT).
pub struct LiveSseEncoder {
    route: WireRoute,
    id: String,
    item_id: String,
    model: String,
    created: u64,
    started: bool,
    seq: usize,
    // Anthropic block tracking
    anth_block_idx: usize,
    anth_active_block: Option<&'static str>, // "thinking" | "text"
    // Responses text state
    resp_text_opened: bool,
    full_text: String,
}

impl LiveSseEncoder {
    pub fn new(route: WireRoute, model: String) -> Self {
        let uid = random_hex_16();
        let id = match route {
            WireRoute::Chat => format!("chatcmpl-{uid}"),
            WireRoute::Responses => format!("resp_{uid}"),
            WireRoute::Anthropic => format!("msg_{uid}"),
            WireRoute::Vertex | WireRoute::Gemini => uid.clone(),
        };
        Self {
            route,
            id,
            item_id: format!("msg_{uid}"),
            model,
            created: unix_now(),
            started: false,
            seq: 0,
            anth_block_idx: 0,
            anth_active_block: None,
            resp_text_opened: false,
            full_text: String::new(),
        }
    }

    fn emit_responses_ev(&mut self, out: &mut String, ev_type: &str, mut val: Value) {
        if let Some(obj) = val.as_object_mut() {
            obj.insert("sequence_number".into(), json!(self.seq));
        }
        self.seq += 1;
        let _ = write!(
            out,
            "event: {ev_type}\ndata: {}\n\n",
            serde_json::to_string(&val).unwrap_or_default()
        );
    }

    fn ensure_started(&mut self, out: &mut String) {
        if self.started {
            return;
        }
        self.started = true;
        match self.route {
            WireRoute::Chat => {
                let ev = json!({
                    "id": &self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": &self.model,
                    "usage": Value::Null,
                    "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": Value::Null}]
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
            WireRoute::Responses => {
                let pending = json!({
                    "id": &self.id,
                    "object": "response",
                    "created_at": self.created,
                    "model": &self.model,
                    "status": "in_progress",
                    "output": [],
                    "usage": Value::Null,
                    "error": Value::Null
                });
                self.emit_responses_ev(
                    out,
                    "response.created",
                    json!({"type": "response.created", "response": &pending}),
                );
                self.emit_responses_ev(
                    out,
                    "response.in_progress",
                    json!({"type": "response.in_progress", "response": &pending}),
                );
            }
            WireRoute::Anthropic => {
                let ev = json!({
                    "type": "message_start",
                    "message": {
                        "id": &self.id,
                        "type": "message",
                        "role": "assistant",
                        "model": &self.model,
                        "content": [],
                        "stop_reason": Value::Null,
                        "stop_sequence": Value::Null,
                        "usage": Value::Null
                    }
                });
                let _ = write!(
                    out,
                    "event: message_start\ndata: {}\n\n",
                    serde_json::to_string(&ev).unwrap_or_default()
                );
            }
            WireRoute::Gemini | WireRoute::Vertex => {}
        }
    }

    pub fn push_reasoning_delta(&mut self, delta: &str) -> String {
        if delta.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        self.ensure_started(&mut out);
        match self.route {
            WireRoute::Chat => {
                let ev = json!({
                    "id": &self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": &self.model,
                    "usage": Value::Null,
                    "choices": [{"index": 0, "delta": {"reasoning_content": delta}, "finish_reason": Value::Null}]
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
            WireRoute::Anthropic => {
                if self.anth_active_block != Some("thinking") {
                    if self.anth_active_block.is_some() {
                        let stop = json!({"type": "content_block_stop", "index": self.anth_block_idx});
                        let _ = write!(
                            out,
                            "event: content_block_stop\ndata: {}\n\n",
                            serde_json::to_string(&stop).unwrap_or_default()
                        );
                        self.anth_block_idx += 1;
                    }
                    let start = json!({
                        "type": "content_block_start",
                        "index": self.anth_block_idx,
                        "content_block": {"type": "thinking", "thinking": ""}
                    });
                    let _ = write!(
                        out,
                        "event: content_block_start\ndata: {}\n\n",
                        serde_json::to_string(&start).unwrap_or_default()
                    );
                    self.anth_active_block = Some("thinking");
                }
                let ev = json!({
                    "type": "content_block_delta",
                    "index": self.anth_block_idx,
                    "delta": {"type": "thinking_delta", "thinking": delta}
                });
                let _ = write!(
                    out,
                    "event: content_block_delta\ndata: {}\n\n",
                    serde_json::to_string(&ev).unwrap_or_default()
                );
            }
            WireRoute::Gemini | WireRoute::Vertex => {
                let ev = json!({
                    "candidates": [{
                        "index": 0,
                        "content": {"role": "model", "parts": [{"thought": true, "text": delta}]}
                    }],
                    "modelVersion": &self.model
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
            WireRoute::Responses => {
                self.emit_responses_ev(
                    &mut out,
                    "response.reasoning_summary_text.delta",
                    json!({
                        "type": "response.reasoning_summary_text.delta",
                        "delta": delta
                    }),
                );
            }
        }
        out
    }

    pub fn push_text_delta(&mut self, delta: &str) -> String {
        if delta.is_empty() {
            return String::new();
        }
        self.full_text.push_str(delta);
        let mut out = String::new();
        self.ensure_started(&mut out);
        match self.route {
            WireRoute::Chat => {
                let ev = json!({
                    "id": &self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": &self.model,
                    "usage": Value::Null,
                    "choices": [{"index": 0, "delta": {"content": delta}, "finish_reason": Value::Null}]
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
            WireRoute::Responses => {
                if !self.resp_text_opened {
                    self.resp_text_opened = true;
                    let item = json!({
                        "type": "message",
                        "role": "assistant",
                        "status": "in_progress",
                        "id": &self.item_id,
                        "content": []
                    });
                    self.emit_responses_ev(
                        &mut out,
                        "response.output_item.added",
                        json!({"type": "response.output_item.added", "output_index": 0, "item": item}),
                    );
                    self.emit_responses_ev(
                        &mut out,
                        "response.content_part.added",
                        json!({
                            "type": "response.content_part.added",
                            "output_index": 0,
                            "item_id": &self.item_id,
                            "content_index": 0,
                            "part": {"type": "output_text", "text": "", "annotations": []}
                        }),
                    );
                }
                self.emit_responses_ev(
                    &mut out,
                    "response.output_text.delta",
                    json!({
                        "type": "response.output_text.delta",
                        "output_index": 0,
                        "item_id": &self.item_id,
                        "content_index": 0,
                        "delta": delta
                    }),
                );
            }
            WireRoute::Anthropic => {
                if self.anth_active_block != Some("text") {
                    if self.anth_active_block.is_some() {
                        let stop = json!({"type": "content_block_stop", "index": self.anth_block_idx});
                        let _ = write!(
                            out,
                            "event: content_block_stop\ndata: {}\n\n",
                            serde_json::to_string(&stop).unwrap_or_default()
                        );
                        self.anth_block_idx += 1;
                    }
                    let start = json!({
                        "type": "content_block_start",
                        "index": self.anth_block_idx,
                        "content_block": {"type": "text", "text": ""}
                    });
                    let _ = write!(
                        out,
                        "event: content_block_start\ndata: {}\n\n",
                        serde_json::to_string(&start).unwrap_or_default()
                    );
                    self.anth_active_block = Some("text");
                }
                let ev = json!({
                    "type": "content_block_delta",
                    "index": self.anth_block_idx,
                    "delta": {"type": "text_delta", "text": delta}
                });
                let _ = write!(
                    out,
                    "event: content_block_delta\ndata: {}\n\n",
                    serde_json::to_string(&ev).unwrap_or_default()
                );
            }
            WireRoute::Gemini | WireRoute::Vertex => {
                let ev = json!({
                    "candidates": [{
                        "index": 0,
                        "content": {"role": "model", "parts": [{"text": delta}]}
                    }],
                    "modelVersion": &self.model
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
        }
        out
    }

    pub fn finish(&mut self, env: &WorkerEnvelope) -> String {
        let mut out = String::new();
        // If no deltas were sent yet, emit the verified full response cleanly.
        if !self.started {
            let rendered = render_json(self.route, env);
            return encode_sse_blob(self.route, &rendered);
        }
        // Flush any unsent suffix if final body extends what was emitted (or recover tail after
        // longest common UTF-8 char prefix so formatting adjustments never silently truncate output).
        if env.response != self.full_text {
            if env.response.len() > self.full_text.len() && env.response.starts_with(&self.full_text) {
                let rem = env.response[self.full_text.len()..].to_string();
                out.push_str(&self.push_text_delta(&rem));
            } else {
                let common_bytes: usize = self
                    .full_text
                    .chars()
                    .zip(env.response.chars())
                    .take_while(|(a, b)| a == b)
                    .map(|(a, _)| a.len_utf8())
                    .sum();
                if common_bytes < env.response.len() {
                    let rem = env.response[common_bytes..].to_string();
                    out.push_str(&self.push_text_delta(&rem));
                }
            }
        }

        match self.route {
            WireRoute::Chat => {
                let closing = json!({
                    "id": &self.id,
                    "object": "chat.completion.chunk",
                    "created": self.created,
                    "model": &self.model,
                    "usage": Value::Null,
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                });
                let _ = write!(
                    out,
                    "data: {}\n\ndata: [DONE]\n\n",
                    serde_json::to_string(&closing).unwrap_or_default()
                );
            }
            WireRoute::Responses => {
                let part = json!({"type": "output_text", "text": &env.response, "annotations": []});
                let item = json!({
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "id": &self.item_id,
                    "content": [&part]
                });
                if !self.resp_text_opened {
                    out.push_str(&self.push_text_delta(&env.response));
                }
                self.emit_responses_ev(
                    &mut out,
                    "response.output_text.done",
                    json!({
                        "type": "response.output_text.done",
                        "output_index": 0,
                        "item_id": &self.item_id,
                        "content_index": 0,
                        "text": &env.response
                    }),
                );
                self.emit_responses_ev(
                    &mut out,
                    "response.content_part.done",
                    json!({
                        "type": "response.content_part.done",
                        "output_index": 0,
                        "item_id": &self.item_id,
                        "content_index": 0,
                        "part": &part
                    }),
                );
                self.emit_responses_ev(
                    &mut out,
                    "response.output_item.done",
                    json!({"type": "response.output_item.done", "output_index": 0, "item": &item}),
                );
                let final_resp = json!({
                    "id": &self.id,
                    "object": "response",
                    "created_at": self.created,
                    "model": &self.model,
                    "status": "completed",
                    "output": [&item],
                    "usage": Value::Null,
                    "error": Value::Null
                });
                self.emit_responses_ev(
                    &mut out,
                    "response.completed",
                    json!({"type": "response.completed", "response": final_resp}),
                );
            }
            WireRoute::Anthropic => {
                if self.anth_active_block.is_some() {
                    let stop = json!({"type": "content_block_stop", "index": self.anth_block_idx});
                    let _ = write!(
                        out,
                        "event: content_block_stop\ndata: {}\n\n",
                        serde_json::to_string(&stop).unwrap_or_default()
                    );
                }
                let md = json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": Value::Null},
                    "usage": Value::Null
                });
                let _ = write!(
                    out,
                    "event: message_delta\ndata: {}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                    serde_json::to_string(&md).unwrap_or_default()
                );
            }
            WireRoute::Gemini | WireRoute::Vertex => {
                let ev = json!({
                    "candidates": [{
                        "index": 0,
                        "content": {"role": "model", "parts": [{"text": ""}]},
                        "finishReason": "STOP"
                    }],
                    "modelVersion": &self.model
                });
                let _ = write!(out, "data: {}\n\n", serde_json::to_string(&ev).unwrap_or_default());
            }
        }
        out
    }

    /// Encode a mid-stream error preserving monotonic `sequence_number` on `WireRoute::Responses`.
    pub fn encode_error(&mut self, code: &str) -> String {
        if !self.started {
            return encode_sse_error(self.route, code);
        }
        match self.route {
            WireRoute::Responses => {
                let mut out = String::new();
                self.emit_responses_ev(
                    &mut out,
                    "error",
                    json!({
                        "type": "error",
                        "code": code,
                        "message": code,
                        "param": Value::Null,
                    }),
                );
                out
            }
            other => encode_sse_error(other, code),
        }
    }
}

/// Encode a rendered JSON result into complete wire SSE frames.
pub fn encode_sse_frames(route: WireRoute, result: &Value) -> Vec<String> {
    match route {
        WireRoute::Gemini | WireRoute::Vertex => {
            let data = serde_json::to_string(result).unwrap_or_default();
            vec![format!("data: {data}\n\n")]
        }
        WireRoute::Anthropic => {
            let mut frames = Vec::new();
            let id = result["id"].as_str().unwrap_or("");
            let model = result["model"].as_str().unwrap_or("");
            let stop_reason = result["stop_reason"].as_str().unwrap_or("end_turn");

            let start = json!({
                "type": "message_start",
                "message": {
                    "id": id,
                    "type": "message",
                    "role": "assistant",
                    "model": model,
                    "content": [],
                    "stop_reason": Value::Null,
                    "stop_sequence": Value::Null,
                    "usage": Value::Null
                }
            });
            frames.push(format!(
                "event: message_start\ndata: {}\n\n",
                serde_json::to_string(&start).unwrap_or_default()
            ));

            if let Some(blocks) = result.get("content").and_then(Value::as_array) {
                for (idx, block) in blocks.iter().enumerate() {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("text");
                    if btype == "thinking" {
                        let txt = block.get("thinking").and_then(Value::as_str).unwrap_or("");
                        frames.push(format!(
                            "event: content_block_start\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "thinking", "thinking": ""}
                            }))
                            .unwrap_or_default()
                        ));
                        for piece in split_chars(txt, SSE_CHUNK_CHARS) {
                            frames.push(format!(
                                "event: content_block_delta\ndata: {}\n\n",
                                serde_json::to_string(&json!({
                                    "type": "content_block_delta",
                                    "index": idx,
                                    "delta": {"type": "thinking_delta", "thinking": piece}
                                }))
                                .unwrap_or_default()
                            ));
                        }
                        frames.push(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_stop",
                                "index": idx
                            }))
                            .unwrap_or_default()
                        ));
                    } else if btype == "tool_use" {
                        frames.push(format!(
                            "event: content_block_start\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {
                                    "type": "tool_use",
                                    "id": block["id"],
                                    "name": block["name"],
                                    "input": {}
                                }
                            }))
                            .unwrap_or_default()
                        ));
                        let pjson = serde_json::to_string(&block["input"]).unwrap_or_else(|_| "{}".into());
                        frames.push(format!(
                            "event: content_block_delta\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_delta",
                                "index": idx,
                                "delta": {"type": "input_json_delta", "partial_json": pjson}
                            }))
                            .unwrap_or_default()
                        ));
                        frames.push(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_stop",
                                "index": idx
                            }))
                            .unwrap_or_default()
                        ));
                    } else {
                        let txt = block.get("text").and_then(Value::as_str).unwrap_or("");
                        frames.push(format!(
                            "event: content_block_start\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_start",
                                "index": idx,
                                "content_block": {"type": "text", "text": ""}
                            }))
                            .unwrap_or_default()
                        ));
                        for piece in split_chars(txt, SSE_CHUNK_CHARS) {
                            frames.push(format!(
                                "event: content_block_delta\ndata: {}\n\n",
                                serde_json::to_string(&json!({
                                    "type": "content_block_delta",
                                    "index": idx,
                                    "delta": {"type": "text_delta", "text": piece}
                                }))
                                .unwrap_or_default()
                            ));
                        }
                        frames.push(format!(
                            "event: content_block_stop\ndata: {}\n\n",
                            serde_json::to_string(&json!({
                                "type": "content_block_stop",
                                "index": idx
                            }))
                            .unwrap_or_default()
                        ));
                    }
                }
            }

            frames.push(format!(
                "event: message_delta\ndata: {}\n\n",
                serde_json::to_string(&json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": stop_reason, "stop_sequence": Value::Null},
                    "usage": Value::Null
                }))
                .unwrap_or_default()
            ));
            frames.push("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n".to_string());
            frames
        }
        WireRoute::Chat => {
            let id = result["id"].as_str().unwrap_or("");
            let created = result["created"].as_u64().unwrap_or(0);
            let model = result["model"].as_str().unwrap_or("");
            let msg = &result["choices"][0]["message"];
            let content = msg["content"].as_str().unwrap_or("");
            let reasoning = msg["reasoning_content"].as_str().unwrap_or("");
            let finish_reason = result["choices"][0]["finish_reason"]
                .as_str()
                .unwrap_or("stop");

            let parts = split_chars(content, SSE_CHUNK_CHARS);
            let r_parts = split_chars(reasoning, SSE_CHUNK_CHARS);
            let mut frames = Vec::with_capacity(parts.len() + r_parts.len() + 4);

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

            for rp in r_parts {
                let mut f = String::with_capacity(prefix.len() + rp.len() + 56);
                f.push_str(&prefix);
                f.push_str("{\"reasoning_content\":");
                push_json_str(&mut f, rp);
                f.push_str("},\"finish_reason\":null}]}\n\n");
                frames.push(f);
            }

            for part in parts {
                let mut f = String::with_capacity(prefix.len() + part.len() + 48);
                f.push_str(&prefix);
                f.push_str("{\"content\":");
                push_json_str(&mut f, part);
                f.push_str("},\"finish_reason\":null}]}\n\n");
                frames.push(f);
            }

            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                for (idx, tc) in tcs.iter().enumerate() {
                    let mut indexed = tc.clone();
                    if let Some(o) = indexed.as_object_mut() {
                        o.insert("index".into(), json!(idx));
                    }
                    let tc_json = serde_json::to_string(&json!({"tool_calls": [indexed]}))
                        .unwrap_or_else(|_| "{}".into());
                    frames.push(format!("{prefix}{tc_json},\"finish_reason\":null}}]}}\n\n"));
                }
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
            let output_arr = result
                .get("output")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut pending = result.clone();
            if let Some(obj) = pending.as_object_mut() {
                obj.insert("output".into(), json!([]));
                obj.insert("status".into(), json!("in_progress"));
            }

            let mut frames = Vec::with_capacity(16);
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

            for (output_idx, item) in output_arr.iter().enumerate() {
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("message");
                let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
                if itype == "function_call" {
                    let mut opening = item.clone();
                    if let Some(obj) = opening.as_object_mut() {
                        obj.insert("status".into(), json!("in_progress"));
                        obj.insert("arguments".into(), json!(""));
                    }
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.added",
                        json!({"type": "response.output_item.added", "output_index": output_idx, "item": opening}),
                    );
                    let args_str = item.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.function_call_arguments.delta",
                        json!({
                            "type": "response.function_call_arguments.delta",
                            "output_index": output_idx,
                            "item_id": item_id,
                            "delta": args_str
                        }),
                    );
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.function_call_arguments.done",
                        json!({
                            "type": "response.function_call_arguments.done",
                            "output_index": output_idx,
                            "item_id": item_id,
                            "arguments": args_str
                        }),
                    );
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.done",
                        json!({"type": "response.output_item.done", "output_index": output_idx, "item": item}),
                    );
                } else if itype == "reasoning" {
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.added",
                        json!({"type": "response.output_item.added", "output_index": output_idx, "item": item}),
                    );
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.done",
                        json!({"type": "response.output_item.done", "output_index": output_idx, "item": item}),
                    );
                } else {
                    let part = &item["content"][0];
                    let text = part["text"].as_str().unwrap_or("");
                    let mut opening = item.clone();
                    if let Some(obj) = opening.as_object_mut() {
                        obj.insert("status".into(), json!("in_progress"));
                        obj.insert("content".into(), json!([]));
                    }
                    let mut empty_part = part.clone();
                    if let Some(obj) = empty_part.as_object_mut() {
                        obj.insert("text".into(), json!(""));
                    }

                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.added",
                        json!({"type": "response.output_item.added", "output_index": output_idx, "item": opening}),
                    );
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.content_part.added",
                        json!({
                            "type": "response.content_part.added",
                            "output_index": output_idx,
                            "item_id": item_id,
                            "content_index": 0,
                            "part": empty_part
                        }),
                    );

                    let mut delta_prefix = String::with_capacity(128);
                    let _ = write!(
                        delta_prefix,
                        "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"output_index\":{output_idx},\"item_id\":"
                    );
                    push_json_str(&mut delta_prefix, item_id);
                    delta_prefix.push_str(",\"content_index\":0,\"delta\":");
                    for chunk in split_chars(text, SSE_CHUNK_CHARS) {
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
                            "output_index": output_idx,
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
                            "output_index": output_idx,
                            "item_id": item_id,
                            "content_index": 0,
                            "part": part
                        }),
                    );
                    push_ev(
                        &mut frames,
                        &mut seq,
                        "response.output_item.done",
                        json!({"type": "response.output_item.done", "output_index": output_idx, "item": item}),
                    );
                }
            }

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

/// Encode SSE frames directly into a single contiguous `String` buffer.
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
        WireRoute::Anthropic => {
            let ev = json!({
                "type": "error",
                "error": {"type": label, "message": label}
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
