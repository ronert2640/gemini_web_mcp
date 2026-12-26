//! Wire protocol constants, strict JSON decoding, validation, and error tags.

use std::fmt;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserializer, Serialize};
use serde_json::{Map, Number, Value};
use sha2::{Digest, Sha256};

/// Absolute safety invariant: this gateway never executes live trading orders or tool calls.
pub const EXECUTABLE: bool = false;

pub const AUTO_MODEL: &str = "gemini-auto";
pub const AUTO_EFFORT: &str = "auto";
pub const MODELS: [&str; 4] = ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", AUTO_MODEL];
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "default", AUTO_EFFORT];
pub const MODES: [&str; 5] = ["chat", "task", "auto", "regular", "session"];

pub const MAX_TIMEOUT: u64 = 7200;
pub const MAX_WORKERS: usize = 12;
pub const PROMPT_BYTES: usize = 2 * 1024 * 1024;
pub const RESPONSE_BYTES: usize = 512 * 1024;
pub const REQUEST_BYTES: usize = 6 * PROMPT_BYTES + 4096;
pub const WORKER_BYTES: usize = 6 * RESPONSE_BYTES + 4096;
pub const STDERR_BYTES: usize = 65536;
pub const MAX_JSON_DEPTH: usize = 64;

pub const MCP_VERSION: &str = "2025-06-18";
pub const MCP_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", MCP_VERSION, "2025-11-25"];

pub const UNAUTHORIZED: &str = "GW_UNAUTHORIZED";
pub const INVALID_REQUEST: &str = "GW_INVALID_REQUEST";
pub const INVALID_RESPONSE: &str = "GW_INVALID_RESPONSE";
pub const PROTOCOL_ERROR: &str = "GW_PROTOCOL_ERROR";
pub const WORKER_FAILED: &str = "GW_WORKER_FAILED";
pub const LIMIT: &str = "GW_LIMIT";
pub const TIMEOUT: &str = "GW_TIMEOUT";
pub const CANCELLED: &str = "GW_CANCELLED";
pub const BUSY: &str = "GW_BUSY";
pub const BROWSER_UNAVAILABLE: &str = "GW_BROWSER_UNAVAILABLE";
pub const UNSAFE_PAGE: &str = "GW_UNSAFE_PAGE";
pub const NOT_AUTHENTICATED: &str = "GW_NOT_AUTHENTICATED";
pub const FRESH_CHAT_REQUIRED: &str = "GW_FRESH_CHAT_REQUIRED";
pub const SELECTION_UNAVAILABLE: &str = "GW_SELECTION_UNAVAILABLE";
pub const SELECTION_MISMATCH: &str = "GW_SELECTION_MISMATCH";
pub const UNSAFE_UI: &str = "GW_UNSAFE_UI";
pub const PROMPT_MISMATCH: &str = "GW_PROMPT_MISMATCH";
pub const WEB_LIMIT: &str = "GW_WEB_LIMIT";
pub const WEB_BLOCKED: &str = "GW_WEB_BLOCKED";
pub const WEB_IDLE: &str = "GW_WEB_IDLE";
pub const WEB_GENERATION: &str = "GW_WEB_GENERATION";
pub const RESPONSE_INCOMPLETE: &str = "GW_RESPONSE_INCOMPLETE";
pub const FRAGMENT_UNACKNOWLEDGED: &str = "GW_FRAGMENT_UNACKNOWLEDGED";
pub const CLEANUP_FAILED: &str = "GW_CLEANUP_FAILED";
pub const INTERNAL_ERROR: &str = "GW_INTERNAL_ERROR";
pub const TEMPORARY_UNAVAILABLE: &str = "GW_TEMPORARY_UNAVAILABLE";
pub const TASK_UNAVAILABLE: &str = "GW_TASK_UNAVAILABLE";
pub const TASK_INCOMPLETE: &str = "GW_TASK_INCOMPLETE";
pub const TASK_REMOTE_UNKNOWN: &str = "GW_TASK_REMOTE_UNKNOWN";

pub const WORKER_TAGS: [(&str, &str); 27] = [
    ("invalid_request", "GW_INVALID_REQUEST"),
    ("browser_unavailable", "GW_BROWSER_UNAVAILABLE"),
    ("unsafe_page", "GW_UNSAFE_PAGE"),
    ("not_authenticated", "GW_NOT_AUTHENTICATED"),
    ("fresh_chat_required", "GW_FRESH_CHAT_REQUIRED"),
    ("model_upgrade_required", "GW_MODEL_UPGRADE_REQUIRED"),
    ("selection_unavailable", "GW_SELECTION_UNAVAILABLE"),
    ("selection_mismatch", "GW_SELECTION_MISMATCH"),
    ("unsafe_ui", "GW_UNSAFE_UI"),
    ("prompt_mismatch", "GW_PROMPT_MISMATCH"),
    ("web_error", "GW_WEB_ERROR"),
    ("web_idle", "GW_WEB_IDLE"),
    ("web_limit", "GW_WEB_LIMIT"),
    ("web_network", "GW_WEB_NETWORK"),
    ("web_blocked", "GW_WEB_BLOCKED"),
    ("web_banner", "GW_WEB_BANNER"),
    ("web_generation", "GW_WEB_GENERATION"),
    ("web_refusal", "GW_WEB_REFUSAL"),
    ("response_incomplete", "GW_RESPONSE_INCOMPLETE"),
    ("fragment_unacknowledged", "GW_FRAGMENT_UNACKNOWLEDGED"),
    ("timeout", "GW_TIMEOUT"),
    ("cancelled", "GW_CANCELLED"),
    ("cleanup_failed", "GW_CLEANUP_FAILED"),
    ("internal_error", "GW_INTERNAL_ERROR"),
    ("temporary_unavailable", "GW_TEMPORARY_UNAVAILABLE"),
    ("task_unavailable", "GW_TASK_UNAVAILABLE"),
    ("task_incomplete", "GW_TASK_INCOMPLETE"),
];

pub const WORKER_TAG_TASK_PERMISSION: (&str, &str) = ("task_permission", "GW_TASK_PERMISSION");

pub fn lookup_worker_tag(line: &str) -> Option<&'static str> {
    if line == WORKER_TAG_TASK_PERMISSION.0 {
        return Some(WORKER_TAG_TASK_PERMISSION.1);
    }
    for (raw, gw) in WORKER_TAGS {
        if raw == line {
            return Some(gw);
        }
    }
    None
}

pub fn cooldown_seconds(tag: &str) -> Option<u64> {
    match tag {
        "GW_WEB_SORRY" => Some(1800),
        "GW_WEB_LIMIT" => Some(60),
        "GW_WEB_NETWORK" | "GW_WEB_BANNER" | "GW_WEB_GENERATION" | "GW_WEB_ERROR" => Some(8),
        BUSY => Some(2),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GwError {
    pub code: &'static str,
    pub status: u16,
    pub detail: Option<String>,
}

impl GwError {
    pub const fn new(status: u16, code: &'static str) -> Self {
        Self {
            code,
            status,
            detail: None,
        }
    }

    pub fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }

    pub const fn unauthorized() -> Self {
        Self::new(401, UNAUTHORIZED)
    }

    pub const fn forbidden() -> Self {
        Self::new(403, INVALID_REQUEST)
    }

    pub const fn bad_request() -> Self {
        Self::new(400, INVALID_REQUEST)
    }

    pub const fn payload_too_large() -> Self {
        Self::new(413, LIMIT)
    }

    pub const fn rate_limited(code: &'static str) -> Self {
        Self::new(429, code)
    }

    pub const fn bad_gateway(code: &'static str) -> Self {
        Self::new(502, code)
    }

    pub const fn timeout() -> Self {
        Self::new(504, TIMEOUT)
    }

    pub fn from_worker_tag(tag: &'static str) -> Self {
        match tag {
            BUSY => Self::new(429, BUSY),
            INVALID_REQUEST => Self::new(400, INVALID_REQUEST),
            TIMEOUT => Self::new(504, TIMEOUT),
            _ => Self::new(502, tag),
        }
    }
}

impl fmt::Display for GwError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code)
    }
}

impl std::error::Error for GwError {}

/// Request payload serialized as a single compact JSON line to the worker's stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerRequest {
    pub prompt: String,
    pub model: String,
    pub effort: String,
    pub timeout_sec: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expect_json_object: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_thoughts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_signal_timeout_sec: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stalled_progress_timeout_sec: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<usize>,
}

/// Validated response envelope returned by a worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerEnvelope {
    pub model: String,
    pub effort: String,
    pub response: String,
    pub reasoning: Option<String>,
    pub session_id: Option<String>,
}

impl WorkerEnvelope {
    pub fn to_json_value(&self) -> Value {
        let mut map = Map::with_capacity(7);
        map.insert("status".into(), Value::String("SUCCESS".into()));
        map.insert("model".into(), Value::String(self.model.clone()));
        map.insert("effort".into(), Value::String(self.effort.clone()));
        map.insert("response".into(), Value::String(self.response.clone()));
        map.insert("usage".into(), Value::Null);
        if let Some(ref r) = self.reasoning {
            map.insert("reasoning".into(), Value::String(r.clone()));
        }
        if let Some(ref sid) = self.session_id {
            map.insert("session_id".into(), Value::String(sid.clone()));
        }
        Value::Object(map)
    }
}

pub fn valid_text(value: &str, max_bytes: usize) -> bool {
    value.len() <= max_bytes && !value.trim().is_empty()
}

pub fn valid_maybe_text(value: &str, max_bytes: usize, allow_blank: bool) -> bool {
    if allow_blank {
        value.len() <= max_bytes
    } else {
        valid_text(value, max_bytes)
    }
}

/// Validate that `text` (raw or wrapped in a single ```json ... ``` fence) parses as a strict JSON object (`{...}`).
pub fn is_valid_json_object(text: &str) -> bool {
    let trimmed = text.trim();
    if matches!(parse_strict_json(trimmed.as_bytes()), Ok(Value::Object(_))) {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest
            .strip_prefix("json")
            .or_else(|| rest.strip_prefix("JSON"))
            .unwrap_or(rest);
        let after_spaces = after_lang.trim_start_matches([' ', '\t']);
        if let Some(after_nl) = after_spaces
            .strip_prefix("\r\n")
            .or_else(|| after_spaces.strip_prefix('\n'))
        {
            if let Some(before_end) = after_nl.strip_suffix("```") {
                let inner = before_end.trim_end_matches([' ', '\t']);
                if let Some(body) = inner
                    .strip_suffix("\r\n")
                    .or_else(|| inner.strip_suffix('\n'))
                {
                    return matches!(parse_strict_json(body.trim().as_bytes()), Ok(Value::Object(_)));
                }
            }
        }
    }
    false
}

pub fn validate_token(token: &str) -> bool {
    token.len() >= 32
        && token.is_ascii()
        && token.bytes().all(|b| (0x20..=0x7e).contains(&b))
        && !token.trim().is_empty()
}

/// Resolve the optional task prefix once, while the original user text is available.
pub(crate) fn resolve_mode<'a>(mode: &'a str, prompt: &str) -> &'a str {
    if mode != "auto" {
        return mode;
    }
    match prompt.strip_prefix("[task]") {
        Some(rest) if rest.starts_with(char::is_whitespace) && !rest.trim().is_empty() => "task",
        _ => "chat",
    }
}

pub fn validate_worker_request(
    prompt: String,
    model: &str,
    effort: &str,
    mode: &str,
    timeout_sec: u64,
    expect_json_object: bool,
) -> Result<WorkerRequest, GwError> {
    if !valid_text(&prompt, PROMPT_BYTES)
        || !MODELS.contains(&model)
        || !EFFORTS.contains(&effort)
        || !MODES.contains(&mode)
        || !(1..=MAX_TIMEOUT).contains(&timeout_sec)
    {
        return Err(GwError::bad_request());
    }
    if (model == AUTO_MODEL) != (effort == AUTO_EFFORT) || (model == AUTO_MODEL && mode != "chat") {
        return Err(GwError::bad_request());
    }

    let mode = resolve_mode(mode, &prompt);
    let resolved_mode = if mode == "task" {
        Some("task".to_string())
    } else if matches!(mode, "session" | "regular") {
        if effort == "default" {
            return Err(GwError::bad_request());
        }
        Some(mode.to_string())
    } else if effort != "default" {
        None
    } else {
        return Err(GwError::bad_request());
    };

    Ok(WorkerRequest {
        prompt,
        model: model.to_string(),
        effort: effort.to_string(),
        timeout_sec,
        mode: resolved_mode,
        expect_json_object: if expect_json_object { Some(true) } else { None },
        include_thoughts: None,
        session_id: None,
        first_signal_timeout_sec: None,
        stalled_progress_timeout_sec: None,
        max_retries: None,
    })
}

pub fn validate_envelope(value: Value, req: &WorkerRequest) -> Result<WorkerEnvelope, GwError> {
    let obj = match value {
        Value::Object(map) => map,
        _ => return Err(GwError::bad_gateway(INVALID_RESPONSE)),
    };
    let allowed = [
        "status",
        "model",
        "effort",
        "response",
        "usage",
        "reasoning",
        "session_id",
    ];
    if obj.len() < 5 || obj.keys().any(|k| !allowed.contains(&k.as_str())) {
        return Err(GwError::bad_gateway(INVALID_RESPONSE));
    }
    let status = obj.get("status").and_then(Value::as_str);
    let model = obj.get("model").and_then(Value::as_str);
    let effort = obj.get("effort").and_then(Value::as_str);
    let response = obj.get("response").and_then(Value::as_str);
    let usage = obj.get("usage");
    let reasoning = match obj.get("reasoning") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(GwError::bad_gateway(INVALID_RESPONSE)),
    };
    let mut session_id = match obj.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        _ => return Err(GwError::bad_gateway(INVALID_RESPONSE)),
    };
    if matches!(req.mode.as_deref(), Some("regular" | "session")) {
        let supplied = session_id.as_deref().ok_or_else(|| GwError::bad_gateway(INVALID_RESPONSE))?;
        let canonical = crate::cdp::normalize_session_path(supplied)
            .map_err(|_| GwError::bad_gateway(INVALID_RESPONSE))?;
        if req.mode.as_deref() == Some("session")
            && req.session_id.as_deref() != Some(canonical.as_str()) {
            return Err(GwError::bad_gateway(INVALID_RESPONSE));
        }
        session_id = Some(canonical);
    }

    match (status, model, effort, response, usage) {
        (Some("SUCCESS"), Some(m), Some(e), Some(resp), Some(Value::Null))
            if m == req.model && e == req.effort && valid_text(resp, RESPONSE_BYTES) =>
        {
            Ok(WorkerEnvelope {
                model: m.to_string(),
                effort: e.to_string(),
                response: resp.to_string(),
                reasoning,
                session_id,
            })
        }
        _ => Err(GwError::bad_gateway(INVALID_RESPONSE)),
    }
}

/// Cryptographically random 8-byte lowercase hex identifier (16 chars, matches Python `secrets.token_hex(8)`).
pub fn random_hex_8() -> String {
    let mut buf = [0u8; 8];
    getrandom::getrandom(&mut buf).expect("OS CSPRNG unavailable");
    hex::encode(buf)
}

/// Cryptographically random 16-byte lowercase hex identifier (32 chars).
pub fn random_hex_16() -> String {
    let mut buf = [0u8; 16];
    getrandom::getrandom(&mut buf).expect("OS CSPRNG unavailable");
    hex::encode(buf)
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

/// Strict JSON parser matching bridge.py::decode:
/// - Rejects duplicate keys in objects
/// - Rejects NaN / Infinity (enforced by serde_json)
/// - Enforces bounded recursion depth (MAX_JSON_DEPTH)
pub fn parse_strict_json(bytes: &[u8]) -> Result<Value, GwError> {
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let seed = StrictSeed { depth: 0 };
    let val = seed
        .deserialize(&mut de)
        .map_err(|_| GwError::bad_request())?;
    de.end().map_err(|_| GwError::bad_request())?;
    Ok(val)
}

struct StrictSeed {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for StrictSeed {
    type Value = Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        if self.depth > MAX_JSON_DEPTH {
            return Err(de::Error::custom("max JSON depth exceeded"));
        }
        deserializer.deserialize_any(StrictVisitor { depth: self.depth })
    }
}

struct StrictVisitor {
    depth: usize,
}

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a valid strict JSON value")
    }

    fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(v))
    }

    fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(v)))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| de::Error::custom("non-finite float"))
    }

    fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
        Ok(Value::String(v.to_owned()))
    }

    fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
        Ok(Value::String(v))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        let mut vec = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictSeed {
            depth: self.depth + 1,
        })? {
            vec.push(elem);
        }
        Ok(Value::Array(vec))
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut out = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if out.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON key"));
            }
            let val = map.next_value_seed(StrictSeed {
                depth: self.depth + 1,
            })?;
            out.insert(key, val);
        }
        Ok(Value::Object(out))
    }
}

/// Check that a JSON object contains only keys in `allowed`.
pub fn check_allowed_fields(obj: &Map<String, Value>, allowed: &[&str]) -> Result<(), GwError> {
    for key in obj.keys() {
        if !allowed.iter().any(|a| *a == key.as_str()) {
            return Err(GwError::bad_request());
        }
    }
    Ok(())
}

/// Validate JSON-RPC request ID (integer or valid UTF-8 string).
pub fn valid_rpc_id(v: &Value) -> bool {
    match v {
        Value::String(_) => true,
        Value::Number(n) => n.is_i64() || n.is_u64(),
        _ => false,
    }
}
