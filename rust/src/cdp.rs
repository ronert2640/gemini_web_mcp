//! Native async Rust Chrome DevTools Protocol (CDP) driver for Gemini Web.
//!
//! Replaces Node.js `worker.mjs` completely with an in-process zero-V8 Rust driver:
//! - Loopback-only HTTP/1.1 (`/json/version`, `/json/list`, `/json/close/{id}`) + WebSocket CDP.
//! - Dual-channel observation: DOM state + CDP `Network.enable` (catches 429, `/sorry/`,
//!   `accounts.google.com` redirects immediately — zero Cookie reading!).
//! - True incremental streaming via `tokio::sync::mpsc` (`CdpStreamEvent`) with UTF-8 / UTF-16
//!   surrogate-safe stable-prefix deltas + optional `model-thoughts` reasoning extraction.
//! - 24,000 UTF-16 safe prompt chunking with `GEMINI_ACK_<uuid>_<n>` acknowledgements.
//! - 5x exponential-backoff retry for `mode=chat` (NEVER retrying `mode=task`).
//! - Per-slot `WarmTabPool` for near-instant tab startup while preserving `GW-MCP-03` tab isolation
//!   and 12-second verified `/json/list` disappearance on close.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{Method, Request};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message as WsMessage;

use crate::config::{parse_cdp_url, CdpEndpoint, DEFAULT_TIMEOUT_SEC};
use crate::framing::{split_utf16_safe, utf16_len};
use crate::protocol::{
    is_valid_json_object, lookup_worker_tag, random_hex_16, GwError, WorkerEnvelope, WorkerRequest,
    AUTO_EFFORT, AUTO_MODEL, BROWSER_UNAVAILABLE, BUSY, CANCELLED, CLEANUP_FAILED, FRAGMENT_UNACKNOWLEDGED,
    FRESH_CHAT_REQUIRED, INTERNAL_ERROR, INVALID_REQUEST, MAX_TIMEOUT, NOT_AUTHENTICATED,
    PROMPT_MISMATCH, RESPONSE_BYTES, RESPONSE_INCOMPLETE, SELECTION_MISMATCH,
    SELECTION_UNAVAILABLE, TASK_INCOMPLETE, TASK_UNAVAILABLE, TEMPORARY_UNAVAILABLE, TIMEOUT,
    UNSAFE_PAGE, UNSAFE_UI, WEB_BLOCKED, WEB_GENERATION, WEB_IDLE, WEB_LIMIT,
};
use crate::selectors::{build_page_expression, load_selectors};

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
pub const UI_LIMIT_UTF16: usize = 24_000;
pub const STARTUP_TIMEOUT_MS: u64 = 60_000;
pub const TEMPORARY_SETTLE_MS: u64 = 12_000;
pub const CLOSE_TIMEOUT_MS: u64 = 12_000;
pub const IDLE_TIMEOUT_MS: u64 = 45_000;
pub const DEFAULT_FIRST_SIGNAL_TIMEOUT_MS: u64 = DEFAULT_TIMEOUT_SEC * 1000;
pub const DEFAULT_STALLED_PROGRESS_TIMEOUT_MS: u64 = DEFAULT_TIMEOUT_SEC * 1000;
pub const DEFAULT_MAX_RETRIES: usize = 5;
pub const MAX_RETRIES: usize = 8;
pub const WEB_NETWORK: &str = "GW_WEB_NETWORK";
pub const JSON_SUFFIX_SENTINEL: &str =
    "Return exactly one JSON object in a single json code block.";

/// Events emitted during incremental CDP streaming.
#[derive(Debug, Clone)]
pub enum CdpStreamEvent {
    ReasoningDelta(String),
    TextDelta(String),
    Complete(WorkerEnvelope),
}

/// Account capability discovery result from `probe_account_capabilities`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AccountProbe {
    pub authenticated: bool,
    pub has_mode_button: bool,
    pub has_editor: bool,
    pub has_temporary_toggle: bool,
    pub has_task_picker: bool,
    pub mode_button_text: String,
    pub available_models: Vec<String>,
}

/// Callback invoked immediately when CDP `Network.enable` detects HTTP 429 or `/sorry/`.
/// Argument `is_sorry`: `true` for Google `/sorry/` interstitial (`1800s` circuit breaker), `false` for HTTP 429.
#[derive(Clone)]
pub struct RateLimitHook(pub Arc<dyn Fn(bool) + Send + Sync>);

impl std::fmt::Debug for RateLimitHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RateLimitHook(..)")
    }
}

/// Emit compact zero-secret single-line JSONL diagnostics to stderr (never prints prompts/responses/tokens).
pub fn emit_diag(event: &str, fields: Value) {
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut obj = match fields {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    obj.insert("ts_ms".to_string(), json!(ts_ms));
    obj.insert("event".to_string(), json!(event));
    if let Ok(line) = serde_json::to_string(&Value::Object(obj)) {
        eprintln!("{line}");
    }
}

/// Read default single-file upload threshold (UTF-16 code units; `0` disables upload and forces chunking).
pub fn default_upload_threshold_u16() -> usize {
    std::env::var("GWM_UPLOAD_THRESHOLD_U16")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(UI_LIMIT_UTF16)
}

pub(crate) fn configured_timeout_override_sec(name: &str, allow_zero: bool) -> Option<u64> {
    let raw = std::env::var(name).ok();
    parse_timeout_override_sec(raw.as_deref(), allow_zero)
}

fn parse_timeout_override_sec(raw: Option<&str>, allow_zero: bool) -> Option<u64> {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|sec| *sec <= MAX_TIMEOUT && (allow_zero || *sec > 0))
}

fn configured_timeout_ms(name: &str, default_ms: u64, allow_zero: bool) -> u64 {
    configured_timeout_override_sec(name, allow_zero).map(|sec| sec * 1000).unwrap_or(default_ms)
}

fn progress_budget_ms(explicit_sec: Option<u64>, configured_ms: u64, default_ms: u64, env_sec: Option<u64>, remaining: Duration) -> u64 {
    if let Some(sec) = explicit_sec { return sec.saturating_mul(1000); }
    if let Some(sec) = env_sec { return sec * 1000; }
    if configured_ms != default_ms { return configured_ms; }
    // Without an explicit watchdog, a longer caller budget must not inherit a shorter fixed cap.
    remaining.as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(test)]
mod timeout_config_tests {
    use super::*;

    #[test]
    fn phase_timeout_overrides_are_bounded_and_zero_is_explicit() {
        for seconds in 1..=MAX_TIMEOUT {
            assert_eq!(parse_timeout_override_sec(Some(&seconds.to_string()), false), Some(seconds));
        }
        for invalid in [None, Some(""), Some("-1"), Some("7201"), Some("999999999999999999999"), Some("invalid")] {
            assert_eq!(parse_timeout_override_sec(invalid, true), None);
        }
        assert_eq!(parse_timeout_override_sec(Some("0"), false), None);
        assert_eq!(parse_timeout_override_sec(Some("0"), true), Some(0));
        let duration = Duration::from_secs(7200);
        assert_eq!(progress_budget_ms(None, 3_600_000, 3_600_000, None, duration), 7_200_000);
        assert_eq!(progress_budget_ms(None, 3_600_000, 3_600_000, Some(3600), duration), 3_600_000);
        assert_eq!(progress_budget_ms(Some(0), 3_600_000, 3_600_000, Some(3600), duration), 0);
        assert_eq!(progress_budget_ms(None, 1000, 3_600_000, None, duration), 1000);
    }
}

fn default_max_retries() -> usize {
    std::env::var("GWM_MAX_RETRIES")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_RETRIES)
        .min(MAX_RETRIES)
}

fn default_retry_min_remaining_ms() -> u64 {
    configured_timeout_ms("GWM_RETRY_MIN_REMAINING_SEC", 0, true)
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true"))
        .unwrap_or(false)
}

fn upload_fallback_on_gen_err() -> bool {
    env_flag("GWM_UPLOAD_FALLBACK_ON_GEN_ERR")
}

fn allow_chunk_fallback() -> bool {
    env_flag("GWM_ALLOW_CHUNK_FALLBACK")
}

/// Configuration knobs for running a CDP request (customizable for Mock CDP tests).
#[derive(Debug, Clone)]
pub struct CdpRunOptions {
    pub cdp_url: String,
    pub gemini_url: String,
    pub slot: usize,
    pub selectors: Value,
    pub pause_ms: u64,
    pub startup_timeout_ms: u64,
    pub temporary_settle_ms: u64,
    pub close_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub send_timeout_ms: u64,
    pub task_send_timeout_ms: u64,
    pub recovery_reserve_ms: u64,
    pub recovery_probe_timeout_ms: u64,
    pub backoff_ms: u64,
    pub enable_network_watch: bool,
    pub upload_threshold_u16: usize,
    pub upload_timeout_ms: u64,
    pub ack_first_signal_timeout_ms: u64,
    pub ack_turn_hard_timeout_ms: u64,
    pub first_signal_timeout_ms: u64,
    pub stalled_progress_timeout_ms: u64,
    pub max_retries: usize,
    pub retry_min_remaining_ms: u64,
    pub rpm_window: Option<(Arc<Mutex<VecDeque<Instant>>>, usize)>,
    pub pace_file: Option<std::path::PathBuf>,
    pub ui_op_lock: Option<Arc<Mutex<()>>>,
    pub on_rate_limit: Option<RateLimitHook>,
}

/// Resolve Gemini Web app URL supporting Google multi-account index via `GWM_AUTHUSER` (`0..=9`).
/// When unset (or `0`), defaults to `https://gemini.google.com/app`; when `N` (`1..=9`), uses `/u/N/app`.
pub fn default_gemini_app_url() -> String {
    if let Ok(raw) = std::env::var("GWM_AUTHUSER") {
        if let Ok(idx) = raw.trim().parse::<u8>() {
            if (1..=9).contains(&idx) {
                return format!("https://gemini.google.com/u/{idx}/app");
            }
        }
    }
    GEMINI_APP_URL.to_string()
}

fn app_path_from_gemini_url(gemini_url: &str) -> String {
    if let Some(rest) = gemini_url.strip_prefix("https://gemini.google.com") {
        let clean = rest.split(['?', '#']).next().unwrap_or("/app");
        if clean == "/app"
            || (clean.starts_with("/u/") && clean.ends_with("/app") && clean.len() <= 10)
        {
            return clean.to_string();
        }
    }
    "/app".to_string()
}

impl CdpRunOptions {
    pub fn default_for(cdp_url: String, slot: usize, selectors: Value) -> Self {
        Self {
            cdp_url,
            gemini_url: default_gemini_app_url(),
            slot,
            selectors,
            pause_ms: 250,
            startup_timeout_ms: configured_timeout_ms("GWM_STARTUP_TIMEOUT_SEC", STARTUP_TIMEOUT_MS, false),
            temporary_settle_ms: configured_timeout_ms("GWM_MODE_SETTLE_TIMEOUT_SEC", TEMPORARY_SETTLE_MS, false),
            close_timeout_ms: CLOSE_TIMEOUT_MS,
            idle_timeout_ms: configured_timeout_ms("GWM_UI_IDLE_TIMEOUT_SEC", IDLE_TIMEOUT_MS, true),
            send_timeout_ms: configured_timeout_ms("GWM_SEND_TIMEOUT_SEC", 15_000, false),
            task_send_timeout_ms: configured_timeout_ms("GWM_SEND_TIMEOUT_SEC", 20_000, false),
            recovery_reserve_ms: configured_timeout_ms("GWM_RECOVERY_RESERVE_SEC", 60_000, true),
            recovery_probe_timeout_ms: configured_timeout_ms("GWM_RECOVERY_PROBE_TIMEOUT_SEC", 20_000, false),
            backoff_ms: 2000,
            enable_network_watch: true,
            upload_threshold_u16: default_upload_threshold_u16(),
            upload_timeout_ms: configured_timeout_ms("GWM_UPLOAD_TIMEOUT_SEC", 60_000, false),
            ack_first_signal_timeout_ms: configured_timeout_ms("GWM_ACK_FIRST_SIGNAL_TIMEOUT_SEC", 60_000, true),
            ack_turn_hard_timeout_ms: configured_timeout_ms("GWM_ACK_TURN_TIMEOUT_SEC", 90_000, true),
            first_signal_timeout_ms: configured_timeout_ms("GWM_FIRST_SIGNAL_TIMEOUT_SEC", DEFAULT_FIRST_SIGNAL_TIMEOUT_MS, true),
            stalled_progress_timeout_ms: configured_timeout_ms("GWM_STALLED_PROGRESS_TIMEOUT_SEC", DEFAULT_STALLED_PROGRESS_TIMEOUT_MS, true),
            max_retries: default_max_retries(),
            retry_min_remaining_ms: default_retry_min_remaining_ms(),
            rpm_window: None,
            pace_file: None,
            ui_op_lock: None,
            on_rate_limit: None,
        }
    }
}

/// Validate a Chrome DevTools target ID (`^[A-Za-z0-9_-]{1,128}$`).
pub fn is_valid_target_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Validate a Gemini thread path (`/app/<id>` or `/u/<N>/app/<id>` -> canonical `/app/<id>`).
pub fn normalize_session_path(raw: &str) -> Result<String, GwError> {
    let trimmed = raw.trim();
    let id = if let Some(rest) = trimmed.strip_prefix("/app/") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("/u/") {
        let mut chars = rest.chars();
        match (chars.next(), rest.get(1..)) {
            (Some(d), Some(after_digit)) if d.is_ascii_digit() => {
                after_digit.strip_prefix("/app/").ok_or_else(GwError::bad_request)?
            }
            _ => return Err(GwError::bad_request()),
        }
    } else {
        trimmed
    };
    if !(8..=128).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(GwError::bad_request());
    }
    Ok(format!("/app/{id}"))
}

/// Build `Target.createTarget` window parameters for slot `1..=12`.
pub fn window_target_params(marker: &str, slot: usize) -> Result<Value, GwError> {
    if !(1..=12).contains(&slot) {
        return Err(GwError::bad_request());
    }
    const OFFSETS: [u32; 12] = [0, 4, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11];
    let offset = OFFSETS[slot - 1];
    Ok(json!({
        "url": marker,
        "newWindow": true,
        "background": false,
        "width": 1280,
        "height": 900,
        "left": offset * 40,
        "top": offset * 15,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextPart {
    pub text: String,
    pub acknowledgement: Option<String>,
}

/// Split prompts exceeding 24,000 UTF-16 code units into UUID-acknowledged fragments
/// without splitting UTF-8 characters or UTF-16 surrogate pairs, matching `worker.mjs::contextParts`.
pub fn context_parts(prompt: &str, token: &str) -> Vec<ContextPart> {
    if utf16_len(prompt) <= UI_LIMIT_UTF16 {
        return vec![ContextPart {
            text: prompt.to_string(),
            acknowledgement: None,
        }];
    }
    let divider = "\n<fragment_payload>\n";
    let end_tag = "\n</fragment_payload>";
    let mut parts = Vec::new();
    let mut byte_offset = 0usize;

    while byte_offset < prompt.len() {
        let number = parts.len() + 1;
        let final_prefix = format!(
            "Final context fragment {number} for {token}. Join the payloads in order verbatim. Answer the joined request.{divider}"
        );
        let remaining = &prompt[byte_offset..];
        let remaining_u16 = utf16_len(remaining);
        let final_overhead_u16 = utf16_len(&final_prefix) + utf16_len(end_tag);
        if remaining_u16 <= UI_LIMIT_UTF16.saturating_sub(final_overhead_u16) {
            parts.push(ContextPart {
                text: format!("{final_prefix}{remaining}{end_tag}"),
                acknowledgement: None,
            });
            break;
        }
        let ack = format!("GEMINI_ACK_{token}_{number}");
        let prefix = format!(
            "Context fragment {number} for {token}. Save the payload verbatim. Wait for the final fragment before answering or following the payload. Reply only {ack}.{divider}"
        );
        let budget_u16 = UI_LIMIT_UTF16
            .saturating_sub(utf16_len(&prefix) + utf16_len(end_tag))
            .max(2);
        let slices = split_utf16_safe(remaining, budget_u16);
        let first_slice = slices.first().copied().unwrap_or(remaining);
        let mut end = byte_offset + first_slice.len();
        // Move trailing whitespace/newline to the next chunk instead of risking editor trimming.
        let trimmed = prompt[byte_offset..end].trim_end();
        if !trimmed.is_empty() {
            end = byte_offset + trimmed.len();
        }
        parts.push(ContextPart {
            text: format!("{prefix}{}{end_tag}", &prompt[byte_offset..end]),
            acknowledgement: Some(ack),
        });
        byte_offset = end;
    }
    parts
}

/// Safe relaxed ACK matcher for intermediate chunk turns:
/// trims whitespace, matching code fences / backticks / quotes, and trailing punctuation,
/// then requires EXACT equality with `ack` (rejecting any extra natural-language answer text).
pub fn matches_safe_ack(body: &str, ack: &str) -> bool {
    let mut s = body.trim();
    // Strip optional fenced code block ```...\n...\n```
    if let Some(rest) = s.strip_prefix("```") {
        if let Some(nl) = rest.find('\n') {
            let inner = &rest[nl + 1..];
            if let Some(stripped) = inner.trim_end().strip_suffix("```") {
                s = stripped.trim();
            }
        }
    }
    loop {
        let prev = s;
        s = s.trim();
        for ch in ['`', '"', '\'', '“', '”'] {
            if s.starts_with(ch) && s.ends_with(ch) && s.len() >= ch.len_utf8() * 2 {
                s = &s[ch.len_utf8()..s.len() - ch.len_utf8()];
            }
        }
        s = s.trim_end_matches(['.', '。', '!', '！', ';', '；']);
        s = s.trim();
        if s == prev {
            break;
        }
    }
    s == ack
}

/// Minimal loopback-only HTTP/1.1 GET helper for Chrome DevTools endpoints.
pub async fn cdp_http_get(
    ep: &CdpEndpoint,
    path: &str,
    timeout: Duration,
) -> Result<(u16, Bytes), GwError> {
    let fut = async {
        let stream = TcpStream::connect(&ep.ws_host)
            .await
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
        let _ = stream.set_nodelay(true);
        let io = TokioIo::new(stream);
        let (mut sender, conn) = http1::handshake(io)
            .await
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(http::header::HOST, &ep.ws_host)
            .header(http::header::CONNECTION, "close")
            .body(Empty::<Bytes>::new())
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
        let status = resp.status().as_u16();
        let body = resp
            .into_body()
            .collect()
            .await
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?
            .to_bytes();
        Ok((status, body))
    };
    tokio::time::timeout(timeout, fut)
        .await
        .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?
}

/// Probe `GET /json/version` safely (strict GW-MCP-03 read-only health check).
pub async fn probe_cdp_version(cdp_url: &str, timeout: Duration) -> Result<Value, GwError> {
    let ep = parse_cdp_url(cdp_url)?;
    let (status, body) = cdp_http_get(&ep, "/json/version", timeout).await?;
    if status != 200 {
        return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
    }
    serde_json::from_slice(&body).map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))
}

pub(crate) async fn list_targets(ep: &CdpEndpoint, timeout: Duration) -> Result<Vec<Value>, GwError> {
    let (status, body) = cdp_http_get(ep, "/json/list", timeout).await?;
    if status != 200 {
        return Err(GwError::bad_gateway(CLEANUP_FAILED));
    }
    let val: Value =
        serde_json::from_slice(&body).map_err(|_| GwError::bad_gateway(CLEANUP_FAILED))?;
    let arr = val
        .as_array()
        .ok_or_else(|| GwError::bad_gateway(CLEANUP_FAILED))?;
    for target in arr {
        let ok = target
            .get("id")
            .and_then(Value::as_str)
            .map(is_valid_target_id)
            .unwrap_or(false);
        if !ok {
            return Err(GwError::bad_gateway(CLEANUP_FAILED));
        }
    }
    Ok(arr.clone())
}

/// Close a created CDP target and poll `/json/list` until verified disappearance within `timeout`.
pub async fn close_target(
    ep: &CdpEndpoint,
    target_id: &str,
    timeout: Duration,
) -> Result<(), GwError> {
    let deadline = Instant::now() + timeout;
    let mut next_close = Instant::now();
    let mut pause_ms = 80u64;

    while Instant::now() < deadline {
        let now = Instant::now();
        if now >= next_close {
            let rem = deadline.saturating_duration_since(now).min(Duration::from_millis(1200));
            let _ = cdp_http_get(ep, &format!("/json/close/{target_id}"), rem).await;
            next_close = Instant::now() + Duration::from_millis((pause_ms * 2).max(400));
        }
        let rem = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(3));
        if rem.is_zero() {
            break;
        }
        if let Ok(targets) = list_targets(ep, rem).await {
            if targets
                .iter()
                .all(|t| t.get("id").and_then(Value::as_str) != Some(target_id))
            {
                return Ok(());
            }
        }
        let sleep_dur = Duration::from_millis(pause_ms)
            .min(deadline.saturating_duration_since(Instant::now()));
        if sleep_dur.is_zero() {
            break;
        }
        tokio::time::sleep(sleep_dur).await;
        pause_ms = (pause_ms * 2).min(500);
    }
    Err(GwError::bad_gateway(CLEANUP_FAILED))
}

fn stream_rpc_name(url: &str) -> Option<&'static str> {
    if url.contains("executeGraphqlStream") {
        Some("executeGraphqlStream")
    } else if url.contains("StreamGenerate") {
        Some("StreamGenerate")
    } else {
        None
    }
}

/// Detect true upstream rate-limit HTTP responses without false-positiving on
/// non-critical telemetry/auxiliary requests. Covers Document, StreamGenerate,
/// executeGraphqlStream, executeQuery, batchexecute, and `/sorry/`.
pub fn is_rate_limit_response(resource_type: &str, status: u64, url: &str) -> bool {
    if url.starts_with("https://www.google.com/sorry/") {
        return true;
    }
    let is_gemini_host = url.contains("gemini.google.com")
        || url.contains("geminiweb-pa.clients6.google.com");
    status == 429
        && is_gemini_host
        && (resource_type == "Document"
            || url.contains("StreamGenerate")
            || url.contains("batchexecute")
            || url.contains("executeGraphqlStream")
            || url.contains("executeQuery"))
}

/// Detect true top-level Google sign-in redirects without false-positiving on background
/// `accounts.google.com/RotateCookies` or `ListAccounts` subresource/iframe requests.
pub fn is_top_level_signin_redirect(resource_type: &str, url: &str, doc_url: &str) -> bool {
    if resource_type != "Document" {
        return false;
    }
    if !url.starts_with("https://accounts.google.com/") {
        return false;
    }
    if !doc_url.is_empty() && !doc_url.starts_with("https://accounts.google.com/") {
        return false;
    }
    url.contains("/signin")
        || url.contains("/ServiceLogin")
        || url.contains("/InteractiveLogin")
        || url.contains("/AccountChooser")
}

fn json_nonneg_u64(val: Option<&Value>) -> u64 {
    val.and_then(|v| v.as_u64().or_else(|| v.as_i64().map(|n| n.max(0) as u64)))
        .unwrap_or(0)
}

#[derive(Debug)]
enum DocumentFailure {
    SignIn,
    Blocked,
    Limited,
}

/// Network-layer signals observed passively via CDP `Network.enable` (zero Cookie inspection).
#[derive(Debug, Default)]
pub struct NetworkSignals {
    pub saw_rate_limit: bool,
    pub saw_sorry: bool,
    pub saw_auth_redirect: bool,
    main_frame_id: Option<String>,
    blocked: bool,
    early_documents: Vec<(String, DocumentFailure)>,
    pub inflight_requests: usize,
    pub active_stream_req_id: Option<String>,
    pub stream_rpc: Option<&'static str>,
    pub stream_bytes_received: u64,
    pub stream_failed: bool,
}

impl NetworkSignals {
    // The response may arrive before Page.navigate tells us which frame is ours.
    // A subframe's documentURL can equal its own URL, just like the main frame.
    fn document_failure(&mut self, frame: Option<&str>, failure: DocumentFailure) -> bool {
        if let Some(id) = frame {
            match &self.main_frame_id {
                Some(main) if main != id => return false,
                None if self.early_documents.len() < 64 => {
                    self.early_documents.push((id.to_owned(), failure));
                    return false;
                }
                _ => {}
            }
        }
        match failure {
            DocumentFailure::Blocked => self.blocked = true,
            DocumentFailure::SignIn => self.saw_auth_redirect = true,
            DocumentFailure::Limited => return !std::mem::replace(&mut self.saw_rate_limit, true),
        }
        false
    }

    fn bind_main_frame(&mut self, id: Option<&str>) -> bool {
        self.main_frame_id = id.map(str::to_owned);
        let mut limited = false;
        for (frame, failure) in std::mem::take(&mut self.early_documents) {
            if id.is_none_or(|main| main == frame) {
                limited |= self.document_failure(None, failure);
            }
        }
        limited
    }
}

/// Multiplexed async CDP JSON-RPC session over a loopback WebSocket.
pub struct CdpSession {
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, GwError>>>>>,
    next_id: std::sync::atomic::AtomicU64,
    pub network: Arc<Mutex<NetworkSignals>>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
}

impl CdpSession {
    pub async fn connect(ws_url: &str, timeout: Duration) -> Result<Self, GwError> {
        Self::connect_with_hook(ws_url, timeout, None).await
    }

    pub async fn connect_with_hook(
        ws_url: &str,
        timeout: Duration,
        on_rate_limit: Option<RateLimitHook>,
    ) -> Result<Self, GwError> {
        let (ws_stream, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(ws_url))
            .await
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?
            .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;

        let (mut ws_sink, mut ws_source) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, GwError>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let network = Arc::new(Mutex::new(NetworkSignals::default()));

        let writer_task = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if ws_sink.send(WsMessage::Text(msg.into())).await.is_err() {
                    break;
                }
            }
            let _ = ws_sink.close().await;
        });

        let pending_r = pending.clone();
        let network_r = network.clone();
        let rl_hook = on_rate_limit;
        let reader_task = tokio::spawn(async move {
            while let Some(Ok(frame)) = ws_source.next().await {
                let text = match frame {
                    WsMessage::Text(t) => t.to_string(),
                    WsMessage::Close(_) => break,
                    _ => continue,
                };
                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    break;
                };
                if let Some(id) = val.get("id").and_then(Value::as_u64) {
                    let sender = pending_r.lock().await.remove(&id);
                    if let Some(tx) = sender {
                        if val.get("error").is_some() {
                            let _ = tx.send(Err(GwError::bad_gateway(BROWSER_UNAVAILABLE)));
                        } else {
                            let res = val.get("result").cloned().unwrap_or(Value::Null);
                            let _ = tx.send(Ok(res));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let params = val.get("params");
                    match method {
                        "Network.requestWillBeSent" => {
                            let url = params
                                .and_then(|p| p.get("request"))
                                .and_then(|r| r.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let rtype = params
                                .and_then(|p| p.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let doc_url = params
                                .and_then(|p| p.get("documentURL"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let req_id = params
                                .and_then(|p| p.get("requestId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mut fire_sorry = false;
                            {
                                let mut net = network_r.lock().await;
                                net.inflight_requests = net.inflight_requests.saturating_add(1);
                                if !req_id.is_empty() {
                                    if let Some(rpc) = stream_rpc_name(url) {
                                        net.active_stream_req_id = Some(req_id.to_string());
                                        net.stream_rpc = Some(rpc);
                                        net.stream_failed = false;
                                    }
                                }
                                if is_top_level_signin_redirect(rtype, url, doc_url) {
                                    let frame = params.and_then(|p| p["frameId"].as_str());
                                    net.document_failure(frame, DocumentFailure::SignIn);
                                }
                                if url.starts_with("https://www.google.com/sorry/") {
                                    if !net.saw_sorry {
                                        fire_sorry = true;
                                    }
                                    net.saw_sorry = true;
                                    net.saw_rate_limit = true;
                                }
                            }
                            if fire_sorry {
                                if let Some(ref hook) = rl_hook {
                                    (hook.0)(true);
                                }
                            }
                        }
                        "Network.responseReceived" => {
                            let resp = params.and_then(|p| p.get("response"));
                            let status = resp
                                .and_then(|r| r.get("status"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                            let url = resp
                                .and_then(|r| r.get("url"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let rtype = params
                                .and_then(|p| p.get("type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let frame = params.and_then(|p| p["frameId"].as_str());
                            if rtype == "Document" && frame.is_some() {
                                if status == 403 && url.starts_with("https://gemini.google.com/") {
                                    network_r.lock().await.document_failure(frame, DocumentFailure::Blocked);
                                } else if is_top_level_signin_redirect(rtype, url, url) {
                                    network_r.lock().await.document_failure(frame, DocumentFailure::SignIn);
                                }
                            }
                            if is_rate_limit_response(rtype, status, url) {
                                let is_sorry = url.starts_with("https://www.google.com/sorry/");
                                let fire = {
                                    let mut net = network_r.lock().await;
                                    if is_sorry {
                                        net.saw_rate_limit = true;
                                        !std::mem::replace(&mut net.saw_sorry, true)
                                    } else {
                                        // An actual quota response from an RPC always applies.
                                        let doc = if rtype == "Document" { frame } else { None };
                                        net.document_failure(doc, DocumentFailure::Limited)
                                    }
                                };
                                if fire {
                                    if let Some(ref hook) = rl_hook {
                                        (hook.0)(is_sorry);
                                    }
                                }
                            }
                        }
                        "Network.dataReceived" => {
                            let req_id = params
                                .and_then(|p| p.get("requestId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !req_id.is_empty() {
                                let data_len =
                                    json_nonneg_u64(params.and_then(|p| p.get("dataLength")));
                                let enc_len =
                                    json_nonneg_u64(params.and_then(|p| p.get("encodedDataLength")));
                                let added = data_len.max(enc_len);
                                let mut net = network_r.lock().await;
                                if net.active_stream_req_id.as_deref() == Some(req_id) {
                                    net.stream_bytes_received =
                                        net.stream_bytes_received.saturating_add(added);
                                }
                            }
                        }
                        "Network.loadingFinished" => {
                            let mut net = network_r.lock().await;
                            net.inflight_requests = net.inflight_requests.saturating_sub(1);
                        }
                        "Network.loadingFailed" => {
                            let req_id = params
                                .and_then(|p| p.get("requestId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            let mut net = network_r.lock().await;
                            net.inflight_requests = net.inflight_requests.saturating_sub(1);
                            if !req_id.is_empty()
                                && net.active_stream_req_id.as_deref() == Some(req_id)
                            {
                                net.stream_failed = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            // Fail all remaining callers on disconnect.
            let mut map = pending_r.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(GwError::bad_gateway(BROWSER_UNAVAILABLE)));
            }
        });

        Ok(Self {
            tx,
            pending,
            next_id: std::sync::atomic::AtomicU64::new(1),
            network,
            reader_task,
            writer_task,
        })
    }

    pub async fn send(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, GwError> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let frame = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|_| GwError::bad_gateway(INTERNAL_ERROR))?;

        if self.tx.send(frame).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            _ => {
                self.pending.lock().await.remove(&id);
                Err(GwError::bad_gateway(BROWSER_UNAVAILABLE))
            }
        }
    }

    async fn evaluate(&self, payload: Value, timeout: Duration) -> Result<Value, GwError> {
        let expression = build_page_expression(&payload)?;
        let res = self
            .send(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
                timeout,
            )
            .await?;
        if res.get("exceptionDetails").is_some() {
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }
        res
            .get("result")
            .and_then(|r| r.get("value"))
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))
    }

    pub fn close(&self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

impl Drop for CdpSession {
    fn drop(&mut self) {
        self.close();
    }
}

// Own the newly created target even if a timeout cancels ManagedTab::open before
// it can construct the normal ManagedTab guard.
struct PendingTarget {
    ep: CdpEndpoint,
    marker: String,
    target_id: Option<String>,
    close_timeout: Duration,
    armed: bool,
}

async fn cleanup_pending_target(
    ep: &CdpEndpoint,
    marker: &str,
    target_id: Option<&str>,
    timeout: Duration,
) -> Result<(), GwError> {
    if let Some(id) = target_id {
        return close_target(ep, id, timeout).await;
    }
    // A createTarget reply can be lost even when Chrome created the window.
    let deadline = Instant::now() + timeout.min(Duration::from_secs(4));
    let mut observed = false;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        observed = false;
        if let Ok(targets) = list_targets(ep, remaining.min(Duration::from_secs(1))).await {
            observed = true;
            if let Some(id) = targets
                .iter()
                .find(|t| t.get("url").and_then(Value::as_str) == Some(marker))
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
            {
                return close_target(ep, id, timeout).await;
            }
        }
        tokio::time::sleep(
            Duration::from_millis(80).min(deadline.saturating_duration_since(Instant::now())),
        )
        .await;
    }
    if observed {
        Ok(())
    } else {
        Err(GwError::bad_gateway(CLEANUP_FAILED))
    }
}

impl PendingTarget {
    async fn close(&mut self) -> Result<(), GwError> {
        cleanup_pending_target(
            &self.ep,
            &self.marker,
            self.target_id.as_deref(),
            self.close_timeout,
        )
        .await?;
        self.armed = false;
        Ok(())
    }
}

// The one-shot stdio worker must wait for its own cancellation cleanup before
// its runtime shuts down. Long-lived gateways keep the same background cleanup.
tokio::task_local! {
    static WORKER_CLEANUPS: mpsc::UnboundedSender<tokio::task::JoinHandle<Result<(), GwError>>>;
}

fn spawn_cleanup(future: impl std::future::Future<Output = Result<(), GwError>> + Send + 'static) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let job = handle.spawn(future);
        let _ = WORKER_CLEANUPS.try_with(|tx| tx.send(job));
    }
}

impl Drop for PendingTarget {
    fn drop(&mut self) {
        if self.armed {
            let ep = self.ep.clone();
            let marker = std::mem::take(&mut self.marker);
            let target_id = self.target_id.take();
            let timeout = self.close_timeout;
            spawn_cleanup(async move {
                cleanup_pending_target(&ep, &marker, target_id.as_deref(), timeout).await
            });
        }
    }
}

fn sanitize_error_class(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty()
        || s.len() > 40
        || !s
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(s.to_string())
}

/// An isolated Chromium tab/window owned by a single request or pre-warmed slot.
pub struct ManagedTab {
    pub ep: CdpEndpoint,
    pub target_id: String,
    pub token: String,
    pub selectors: Value,
    pub session: Arc<CdpSession>,
    pending_draft: bool,
    pub close_timeout: Duration,
    pub app_path: String,
    pub session_path: Option<String>,
    session_lock: Option<crate::slots::FlockFdGuard>,
    closed: bool,
    last_error_class: std::sync::Mutex<Option<String>>,
}

impl Drop for ManagedTab {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            let draft = self.pending_draft.then(|| self.clear_draft());
            // Best-effort async target close if Dropped on cancellation/timeout without close_verified().
            let ep = self.ep.clone();
            let tid = self.target_id.clone();
            let close_to = self.close_timeout;
            let session_lock = self.session_lock.take();
            spawn_cleanup(async move {
                let _session_lock = session_lock;
                if let Some(draft) = draft {
                    draft.await;
                }
                close_target(&ep, &tid, close_to).await
            });
        }
    }
}

impl ManagedTab {
    pub async fn open(
        opts: &CdpRunOptions,
        navigate_url: &str,
        startup_deadline: Instant,
    ) -> Result<Self, GwError> {
        let ep = parse_cdp_url(&opts.cdp_url)?;
        let rem = || {
            startup_deadline
                .checked_duration_since(Instant::now())
                .ok_or_else(|| GwError::bad_gateway(WEB_IDLE))
        };

        let ver = probe_cdp_version(&opts.cdp_url, rem()?.min(Duration::from_secs(3))).await?;
        let ws_browser = ver
            .get("webSocketDebuggerUrl")
            .and_then(Value::as_str)
            .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
        let expected_prefix = format!("ws://{}/devtools/browser/", ep.ws_host);
        let suffix = ws_browser
            .strip_prefix(&expected_prefix)
            .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
        if !is_valid_target_id(suffix) {
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }

        let token = random_hex_16();
        let marker = format!("about:blank#gw-mcp-{token}");
        let win_params = window_target_params(&marker, opts.slot)?;

        let browser = CdpSession::connect(ws_browser, rem()?.min(Duration::from_secs(5))).await?;
        let mut pending = PendingTarget { ep: ep.clone(), marker: marker.clone(), target_id: None, close_timeout: Duration::from_millis(opts.close_timeout_ms), armed: true };
        let created = browser
            .send("Target.createTarget", win_params, Duration::from_secs(4))
            .await;
        let target_id = match created {
            Ok(v) => v
                .get("targetId")
                .and_then(Value::as_str)
                .filter(|s| is_valid_target_id(s))
                .map(String::from)
                .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE)),
            Err(e) => Err(e),
        };
        let target_id = match target_id {
            Ok(id) => id,
            Err(e) => {
                browser.close();
                pending.close().await?;
                return Err(e);
            }
        };
        pending.target_id = Some(target_id.clone());

        // Confirm target is ready with our marker URL.
        let confirm_deadline = Instant::now() + Duration::from_millis(2500);
        let mut confirmed = false;
        while Instant::now() < confirm_deadline && Instant::now() < startup_deadline {
            if let Ok(info) = browser
                .send(
                    "Target.getTargetInfo",
                    json!({"targetId": &target_id}),
                    Duration::from_secs(2),
                )
                .await
            {
                let ti = info.get("targetInfo");
                if ti.and_then(|x| x.get("targetId")).and_then(Value::as_str)
                    == Some(target_id.as_str())
                    && ti.and_then(|x| x.get("type")).and_then(Value::as_str) == Some("page")
                    && ti.and_then(|x| x.get("url")).and_then(Value::as_str)
                        == Some(marker.as_str())
                {
                    confirmed = true;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        browser.close();
        if !confirmed {
            pending.close().await?;
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }

        let page_ws = format!("ws://{}/devtools/page/{target_id}", ep.ws_host);
        let connect_timeout = match rem() {
            Ok(d) => d.min(Duration::from_secs(5)),
            Err(e) => {
                pending.close().await?;
                return Err(e);
            }
        };
        let session = match CdpSession::connect_with_hook(
            &page_ws,
            connect_timeout,
            opts.on_rate_limit.clone(),
        )
        .await
        {
            Ok(s) => s,
            Err(e) => {
                pending.close().await?;
                return Err(e);
            }
        };

        if opts.enable_network_watch {
            // Best-effort Network.enable for passive 429/redirect detection; tolerate mock servers that ignore it.
            let _ = session
                .send("Network.enable", json!({}), Duration::from_secs(2))
                .await;
        }

        // Enforce desktop viewport (1280x900, dpr=1, mobile=false) before navigation so Chrome
        // profile zoom or narrow default windows never force Gemini into `.is-mobile` layout.
        enforce_desktop_viewport_on(&session, 1.0).await;

        let nav_timeout = match rem() {
            Ok(d) => d,
            Err(e) => {
                session.close();
                pending.close().await?;
                return Err(e);
            }
        };
        let nav = session
            .send("Page.navigate", json!({"url": navigate_url}), nav_timeout)
            .await;
        let nav_ok = match nav {
            Ok(ref v) => v.get("errorText").and_then(Value::as_str).is_none(),
            Err(_) => false,
        };
        if !nav_ok {
            session.close();
            pending.close().await?;
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }
        let frame = nav.as_ref().ok().and_then(|v| v["frameId"].as_str());
        if session.network.lock().await.bind_main_frame(frame) {
            if let Some(ref hook) = opts.on_rate_limit {
                (hook.0)(false);
            }
        }

        pending.armed = false;
        Ok(Self {
            ep,
            target_id,
            token,
            selectors: opts.selectors.clone(),
            session: Arc::new(session),
            pending_draft: false,
            close_timeout: Duration::from_millis(opts.close_timeout_ms),
            app_path: app_path_from_gemini_url(&opts.gemini_url),
            session_path: None,
            session_lock: None,
            closed: false,
            last_error_class: std::sync::Mutex::new(None),
        })
    }

    pub fn last_error_class(&self) -> Option<String> {
        self.last_error_class
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn payload(&self, operation: &str, mut args: Value) -> Value {
        // Propagate `appPath` (multi-account `/u/N/app` or `/app`) and `sessionPath` automatically.
        if let Some(obj) = args.as_object_mut() {
            if self.app_path != "/app" {
                obj.entry("appPath".to_string())
                    .or_insert_with(|| Value::String(self.app_path.clone()));
            }
            if let Some(ref sp) = self.session_path {
                obj.entry("sessionPath".to_string())
                    .or_insert_with(|| Value::String(sp.clone()));
            }
        }
        json!({
            "operation": operation,
            "args": args,
            "token": &self.token,
            "selectors": &self.selectors,
        })
    }

    pub async fn call(&self, operation: &str, args: Value, timeout: Duration) -> Result<Value, GwError> {
        *self.last_error_class.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let val = self.session.evaluate(self.payload(operation, args), timeout).await?;
        if let Some(err_label) = val.get("error").and_then(Value::as_str) {
            let detail = sanitize_error_class(val.get("detail").and_then(Value::as_str));
            *self
                .last_error_class
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = detail;
            let tag = lookup_worker_tag(err_label).unwrap_or(INTERNAL_ERROR);
            return Err(GwError::from_worker_tag(tag));
        }
        Ok(val)
    }

    // Retain the CDP connection until the page has checked draft ownership.
    pub fn clear_draft(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        let session = self.session.clone();
        let payload = self.payload("clear-draft", json!({}));
        async move {
            if let Ok(res) = session.evaluate(payload, Duration::from_millis(1500)).await {
                if res["cleared"] == true {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
            }
        }
    }

    pub async fn escape(&self) -> Result<(), GwError> {
        for kind in ["keyDown", "keyUp"] {
            self.session
                .send(
                    "Input.dispatchKeyEvent",
                    json!({
                        "type": kind,
                        "key": "Escape",
                        "code": "Escape",
                        "windowsVirtualKeyCode": 27,
                    }),
                    Duration::from_secs(3),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn enforce_desktop_viewport(&self, zoom_scale: f64) {
        enforce_desktop_viewport_on(&self.session, zoom_scale).await;
    }

    pub async fn bring_to_front(&self) {
        let _ = self
            .session
            .send("Page.bringToFront", json!({}), Duration::from_secs(2))
            .await;
    }

    pub async fn close_verified(&mut self) -> Result<(), GwError> {
        if self.closed {
            return Ok(());
        }
        self.session.close();
        close_target(&self.ep, &self.target_id, self.close_timeout).await?;
        self.closed = true;
        Ok(())
    }
}

async fn enforce_desktop_viewport_on(session: &CdpSession, zoom_scale: f64) {
    let scale = if zoom_scale.is_finite() {
        zoom_scale.clamp(1.0, 4.0)
    } else {
        1.0
    };
    let width = (1280.0 * scale).round() as u64;
    let height = (900.0 * scale).round() as u64;
    let _ = session
        .send(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
            Duration::from_secs(2),
        )
        .await;
    let _ = session
        .send(
            "Emulation.setPageScaleFactor",
            json!({ "pageScaleFactor": 1 }),
            Duration::from_secs(2),
        )
        .await;
}

fn parse_viewport(val: &Value) -> Option<(u64, u64, f64, bool)> {
    let vp = val.get("viewport")?;
    let w = vp.get("w").and_then(Value::as_u64)?;
    let h = vp.get("h").and_then(Value::as_u64)?;
    let dpr = vp.get("dpr").and_then(Value::as_f64).unwrap_or(1.0);
    let mobile = vp.get("mobile").and_then(Value::as_bool).unwrap_or(false);
    Some((w, h, dpr, mobile))
}

fn viewport_needs_fix(val: &Value) -> Option<(u64, u64, f64, bool)> {
    let (w, h, dpr, mobile) = parse_viewport(val)?;
    if mobile || w < 1024 || ((dpr - 1.0).abs() > 0.05 && w < 1280) {
        Some((w, h, dpr, mobile))
    } else {
        None
    }
}

fn viewport_dpr_mismatch(val: &Value) -> Option<(u64, u64, f64, bool)> {
    let (w, h, dpr, mobile) = parse_viewport(val)?;
    if (dpr - 1.0).abs() > 0.05 {
        Some((w, h, dpr, mobile))
    } else {
        None
    }
}

/// Wait until `ready` passes on a newly opened tab (detecting 4 consecutive signed-out checks
/// and compensating for persisted Chrome per-host zoom levels that force `.is-mobile`).
async fn wait_tab_ready(
    tab: &ManagedTab,
    session_path: Option<&str>,
    recovery_readback: bool,
    startup_deadline: Instant,
    pause_ms: u64,
) -> Result<Value, GwError> {
    let mut login_checks = 0usize;
    let mut viewport_fixes = 0usize;
    let mut dpr_warned = false;
    let args = match session_path {
        Some(p) => json!({ "sessionPath": p, "recoveryReadback": recovery_readback }),
        None => json!({}),
    };
    loop {
        if Instant::now() >= startup_deadline {
            return Err(GwError::bad_gateway(WEB_IDLE));
        }
        {
            let net = tab.session.network.lock().await;
            if net.saw_auth_redirect {
                return Err(GwError::bad_gateway(NOT_AUTHENTICATED));
            }
            if net.saw_rate_limit {
                return Err(GwError::bad_gateway(WEB_LIMIT));
            }
            if net.blocked {
                return Err(GwError::bad_gateway(WEB_BLOCKED));
            }
        }
        let rem = startup_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(10));
        let page = tab.call("ready", args.clone(), rem).await?;
        if let Some((w, h, dpr, mobile)) = viewport_needs_fix(&page) {
            if viewport_fixes < 3 {
                viewport_fixes += 1;
                let comp_scale = if dpr > 1.05 {
                    dpr
                } else {
                    (1280.0 / (w.max(320) as f64)).max(1.0)
                };
                emit_diag(
                    "viewport_fix",
                    json!({
                        "viewport": format!("{w}x{h}@{dpr}"),
                        "mobile": mobile,
                        "compensate_scale": comp_scale,
                    }),
                );
                tab.enforce_desktop_viewport(comp_scale).await;
                tokio::time::sleep(Duration::from_millis(pause_ms.max(150))).await;
                continue;
            }
        } else if !dpr_warned {
            if let Some((w, h, dpr, mobile)) = viewport_dpr_mismatch(&page) {
                dpr_warned = true;
                emit_diag(
                    "viewport_warn",
                    json!({
                        "viewport": format!("{w}x{h}@{dpr}"),
                        "mobile": mobile,
                    }),
                );
            }
        }
        if page.get("login").and_then(Value::as_bool) == Some(true) {
            login_checks += 1;
            if login_checks >= 4 {
                return Err(GwError::bad_gateway(NOT_AUTHENTICATED));
            }
        } else {
            login_checks = 0;
        }
        if page.get("ready").and_then(Value::as_bool) == Some(true) {
            return Ok(page);
        }
        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
    }
}

struct WarmTabPoolInner {
    tabs: Arc<Mutex<HashMap<usize, (ManagedTab, Instant)>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    max_age: Duration,
    reaper: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Drop for WarmTabPoolInner {
    fn drop(&mut self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut guard) = self.reaper.try_lock() {
            if let Some(h) = guard.take() {
                h.abort();
            }
        }
    }
}

/// Per-slot pre-warmed clean blank `/app` tab pool with periodic TTL reaper and checkout health check.
/// Every warm tab is verified fresh before checkout and ALWAYS destroyed after one request.
#[derive(Clone)]
pub struct WarmTabPool {
    inner: Arc<WarmTabPoolInner>,
}

impl WarmTabPool {
    pub fn new(max_age: Duration) -> Self {
        let tabs: Arc<Mutex<HashMap<usize, (ManagedTab, Instant)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reaper_handle = if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let tabs_c = tabs.clone();
            let closed_c = closed.clone();
            let sweep_every = Duration::from_secs(60).min(max_age.max(Duration::from_millis(200)));
            Some(rt.spawn(async move {
                loop {
                    tokio::time::sleep(sweep_every).await;
                    if closed_c.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    let expired: Vec<ManagedTab> = {
                        let mut map = tabs_c.lock().await;
                        let stale_keys: Vec<usize> = map
                            .iter()
                            .filter(|(_, (_, created))| created.elapsed() > max_age)
                            .map(|(k, _)| *k)
                            .collect();
                        stale_keys
                            .into_iter()
                            .filter_map(|k| map.remove(&k).map(|(t, _)| t))
                            .collect()
                    };
                    for mut tab in expired {
                        let _ = tab.close_verified().await;
                    }
                }
            }))
        } else {
            None
        };
        Self {
            inner: Arc::new(WarmTabPoolInner {
                tabs,
                closed,
                max_age,
                reaper: Mutex::new(reaper_handle),
            }),
        }
    }

    pub async fn len(&self) -> usize {
        self.inner.tabs.lock().await.len()
    }

    pub async fn sweep_expired(&self) -> usize {
        let expired: Vec<ManagedTab> = {
            let mut map = self.inner.tabs.lock().await;
            let stale_keys: Vec<usize> = map
                .iter()
                .filter(|(_, (_, created))| created.elapsed() > self.inner.max_age)
                .map(|(k, _)| *k)
                .collect();
            stale_keys
                .into_iter()
                .filter_map(|k| map.remove(&k).map(|(t, _)| t))
                .collect()
        };
        let n = expired.len();
        for mut tab in expired {
            let _ = tab.close_verified().await;
        }
        n
    }

    pub async fn take(&self, slot: usize) -> Option<ManagedTab> {
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let mut map = self.inner.tabs.lock().await;
        let (mut tab, created) = map.remove(&slot)?;
        drop(map);
        let stale_net = {
            let net = tab.session.network.lock().await;
            net.saw_auth_redirect || net.saw_rate_limit || net.blocked
        };
        if created.elapsed() > self.inner.max_age || stale_net {
            let _ = tab.close_verified().await;
            return None;
        }
        // Fast checkout health check: verify still signed in, clean DOM, and non-mobile desktop viewport.
        match tab.call("ready", json!({}), Duration::from_secs(3)).await {
            Ok(page)
                if page.get("ready").and_then(Value::as_bool) == Some(true)
                    && page.get("login").and_then(Value::as_bool) != Some(true)
                    && page.get("responses").and_then(Value::as_u64) == Some(0)
                    && page.get("queries").and_then(Value::as_u64) == Some(0)
                    && viewport_needs_fix(&page).is_none() =>
            {
                Some(tab)
            }
            _ => {
                let _ = tab.close_verified().await;
                None
            }
        }
    }

    pub async fn put(&self, slot: usize, mut tab: ManagedTab) {
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = tab.close_verified().await;
            return;
        }
        let mut map = self.inner.tabs.lock().await;
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst) {
            drop(map);
            let _ = tab.close_verified().await;
            return;
        }
        if let Some((mut old, _)) = map.insert(slot, (tab, Instant::now())) {
            drop(map);
            let _ = old.close_verified().await;
        }
    }

    pub async fn warm_slot(&self, opts: CdpRunOptions) {
        if self.inner.closed.load(std::sync::atomic::Ordering::SeqCst)
            || self.inner.tabs.lock().await.contains_key(&opts.slot)
        {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(opts.startup_timeout_ms);
        let Ok(mut tab) = ManagedTab::open(&opts, &opts.gemini_url, deadline).await else {
            return;
        };
        match wait_tab_ready(&tab, None, false, deadline, opts.pause_ms).await {
            Ok(initial)
                if initial.get("responses").and_then(Value::as_u64) == Some(0)
                    && initial.get("queries").and_then(Value::as_u64) == Some(0) =>
            {
                self.put(opts.slot, tab).await;
            }
            _ => {
                let _ = tab.close_verified().await;
            }
        }
    }

    pub async fn close_all(&self) {
        self.inner
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.inner.reaper.lock().await.take() {
            h.abort();
        }
        let drained: Vec<ManagedTab> = {
            let mut map = self.inner.tabs.lock().await;
            map.drain().map(|(_, (t, _))| t).collect()
        };
        for mut tab in drained {
            let _ = tab.close_verified().await;
        }
    }
}

fn checked_row<'a>(rows: &'a [Value], requested: &str) -> Option<&'a str> {
    let mut seen = HashSet::new();
    let mut has_req = false;
    let mut selected = Vec::new();
    for item in rows {
        let arr = item.as_array()?;
        let val = arr.first()?.as_str()?;
        let marked = arr.get(1)?.as_bool()?;
        if !seen.insert(val) {
            return None;
        }
        if val == requested {
            has_req = true;
        }
        if marked {
            selected.push(val);
        }
    }
    if !has_req || selected.len() != 1 {
        return None;
    }
    Some(selected[0])
}

async fn wait_menu<F>(
    tab: &ManagedTab,
    pause_ms: u64,
    predicate: F,
) -> Result<Value, GwError>
where
    F: Fn(&Value) -> bool,
{
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
        if predicate(&menu) {
            return Ok(menu);
        }
        if Instant::now() >= deadline {
            return Err(GwError::bad_gateway(SELECTION_UNAVAILABLE));
        }
        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
    }
}

async fn click_menu_op(
    tab: &ManagedTab,
    operation: &str,
    args: Value,
    pause_ms: u64,
) -> Result<(), GwError> {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let res = tab
            .call(operation, args.clone(), Duration::from_secs(5))
            .await?;
        if res.get("clicked").and_then(Value::as_bool) == Some(true) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(GwError::bad_gateway(SELECTION_UNAVAILABLE));
        }
        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
    }
}

async fn select_model_and_effort(
    tab: &ManagedTab,
    req: &WorkerRequest,
    pause_ms: u64,
    may_change: bool,
) -> Result<(String, String), GwError> {
    let is_task = req.mode.as_deref() == Some("task");
    let requested_model = if req.model == AUTO_MODEL { "auto" } else { req.model.as_str() };

    async fn read_checked(
        tab: &ManagedTab,
        group: &str,
        requested: &str,
        pause_ms: u64,
    ) -> Result<String, GwError> {
        let menu = wait_menu(tab, pause_ms, |m| {
            m.get(group)
                .and_then(Value::as_array)
                .and_then(|rows| checked_row(rows, requested))
                .is_some()
        })
        .await?;
        let val = menu
            .get(group)
            .and_then(Value::as_array)
            .and_then(|rows| checked_row(rows, requested))
            .ok_or_else(|| GwError::bad_gateway(SELECTION_UNAVAILABLE))?;
        Ok(val.to_string())
    }

    async fn close_menus(tab: &ManagedTab, pause_ms: u64) -> Result<(), GwError> {
        let is_closed = |menu: &Value| {
            let empty_models = menu
                .get("models")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(false);
            let empty_efforts = menu
                .get("efforts")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(false);
            empty_models && empty_efforts
        };

        // Send 1 Escape first and wait 800ms in production (proportional in fast mock tests).
        let _ = tab.escape().await;
        let first_wait = if pause_ms >= 100 {
            800
        } else {
            pause_ms.max(20)
        };
        tokio::time::sleep(Duration::from_millis(first_wait)).await;
        let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
        if is_closed(&menu) {
            return Ok(());
        }

        // Next try clicking the CDK overlay backdrop cleanly.
        let _ = tab
            .call("close-overlay", json!({}), Duration::from_secs(2))
            .await;
        tokio::time::sleep(Duration::from_millis(pause_ms.clamp(20, 500))).await;
        let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
        if is_closed(&menu) {
            return Ok(());
        }

        // At most 2 additional Escapes (total <= 4s).
        for _ in 0..2 {
            let _ = tab.escape().await;
            tokio::time::sleep(Duration::from_millis((pause_ms * 2).clamp(25, 600))).await;
            let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
            if is_closed(&menu) {
                return Ok(());
            }
        }
        Err(GwError::bad_gateway(SELECTION_UNAVAILABLE))
    }

    click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
    let mut model = read_checked(tab, "models", requested_model, pause_ms).await?;
    if model != requested_model && may_change {
        click_menu_op(tab, "model", json!({"value": requested_model}), pause_ms).await?;
        wait_menu(tab, pause_ms, |m| {
            m.get("models")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(false)
        })
        .await?;
        click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
        model = read_checked(tab, "models", requested_model, pause_ms).await?;
    }
    if model != requested_model {
        return Err(GwError::bad_gateway(SELECTION_MISMATCH));
    }
    if req.model == AUTO_MODEL {
        if is_task || req.effort != AUTO_EFFORT {
            return Err(GwError::bad_request());
        }
        close_menus(tab, pause_ms).await?;
        return Ok((req.model.clone(), AUTO_EFFORT.into()));
    }
    if is_task {
        close_menus(tab, pause_ms).await?;
        return Ok((model, "default".to_string()));
    }

    click_menu_op(tab, "effort-menu", json!({}), pause_ms).await?;
    let mut effort = read_checked(tab, "efforts", &req.effort, pause_ms).await?;
    if effort != req.effort && may_change {
        click_menu_op(tab, "effort", json!({"value": &req.effort}), pause_ms).await?;
        close_menus(tab, pause_ms).await?;
        click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
        model = read_checked(tab, "models", &req.model, pause_ms).await?;
        click_menu_op(tab, "effort-menu", json!({}), pause_ms).await?;
        effort = read_checked(tab, "efforts", &req.effort, pause_ms).await?;
    }
    if model != req.model || effort != req.effort {
        return Err(GwError::bad_gateway(SELECTION_MISMATCH));
    }
    if !may_change && req.mode.as_deref() == Some("regular") {
        tokio::time::sleep(Duration::from_millis(pause_ms)).await;
        if read_checked(tab, "efforts", &req.effort, pause_ms).await? != effort {
            return Err(GwError::bad_gateway(SELECTION_MISMATCH));
        }
    }
    // New menus display either the model radios or the effort radios, never both.
    // Reopen the parent menu in that layout so we still verify the model after effort selection.
    let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
    if menu
        .get("models")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty)
    {
        close_menus(tab, pause_ms).await?;
        click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
    }
    if read_checked(tab, "models", &req.model, pause_ms).await? != model {
        return Err(GwError::bad_gateway(SELECTION_MISMATCH));
    }
    close_menus(tab, pause_ms).await?;
    Ok((model, effort))
}

async fn select_before_first_send(
    tab: &ManagedTab,
    req: &WorkerRequest,
    pause_ms: u64,
) -> Result<(String, String), GwError> {
    match select_model_and_effort(tab, req, pause_ms, true).await {
        Ok(v) => Ok(v),
        Err(e) if matches!(e.code, SELECTION_UNAVAILABLE | SELECTION_MISMATCH) => {
            let _ = tab.escape().await;
            let _ = tab
                .call("close-overlay", json!({}), Duration::from_secs(2))
                .await;
            wait_menu(tab, pause_ms, |m| {
                m.get("models")
                    .and_then(Value::as_array)
                    .map(|a| a.is_empty())
                    .unwrap_or(false)
                    && m.get("efforts")
                        .and_then(Value::as_array)
                        .map(|a| a.is_empty())
                        .unwrap_or(false)
            })
            .await?;
            select_model_and_effort(tab, req, pause_ms, true).await
        }
        Err(e) => Err(e),
    }
}

/// For `turn >= 1` (`may_change = false`): check button text + empty overlay first via lightweight
/// read-only `verify-selection` so multi-turn chunks skip the 6-step nested menu completely.
/// Falls back to 1-retry menu verification only if button text mismatches or overlay is unexpectedly open.
async fn verify_or_select_followup_turn(
    tab: &ManagedTab,
    req: &WorkerRequest,
    pause_ms: u64,
) -> Result<(String, String), GwError> {
    if let Ok(v) = tab
        .call(
            "verify-selection",
            json!({ "model": &req.model, "effort": &req.effort }),
            Duration::from_secs(3),
        )
        .await
    {
        if v.get("ok").and_then(Value::as_bool) == Some(true) {
            let eff = if req.mode.as_deref() == Some("task") {
                "default".to_string()
            } else {
                req.effort.clone()
            };
            return Ok((req.model.clone(), eff));
        }
    }
    match select_model_and_effort(tab, req, pause_ms, false).await {
        Ok(v) => Ok(v),
        Err(e) if e.code == SELECTION_UNAVAILABLE => {
            let _ = tab.escape().await;
            let _ = tab
                .call("close-overlay", json!({}), Duration::from_secs(2))
                .await;
            let _ = wait_menu(tab, pause_ms, |m| {
                m.get("models")
                    .and_then(Value::as_array)
                    .map(|a| a.is_empty())
                    .unwrap_or(false)
                    && m.get("efforts")
                        .and_then(Value::as_array)
                        .map(|a| a.is_empty())
                        .unwrap_or(false)
            })
            .await;
            select_model_and_effort(tab, req, pause_ms, false).await
        }
        Err(e) => Err(e),
    }
}

/// Compute safe appended delta between `prev_emitted` and `current` (only if `current` strictly
/// extends `prev_emitted` on a UTF-8 char boundary). Returns `Some(delta)` if new suffix exists.
pub fn compute_stable_delta<'a>(prev_emitted: &str, current: &'a str) -> Option<&'a str> {
    if current.len() > prev_emitted.len() && current.starts_with(prev_emitted) {
        let delta = &current[prev_emitted.len()..];
        if !delta.is_empty() {
            return Some(delta);
        }
    }
    None
}

/// While a Gemini response is still generating (`generating == true`), withhold trailing
/// auto-closed markdown fences/inline-formatting markers (`renderMarkdown` closes open `<pre>`
/// blocks with `\n``` ` on every poll) so live deltas never prematurely emit a closing fence
/// that would freeze subsequent streaming.
pub fn safe_streaming_prefix(text: &str) -> &str {
    let trimmed = text.trim_end_matches('\n');
    if trimmed.ends_with("```") {
        if let Some(close_line_start) = trimmed.rfind('\n') {
            let last_line = trimmed[close_line_start + 1..].trim();
            if !last_line.is_empty() && last_line.bytes().all(|b| b == b'`') && last_line.len() >= 3
            {
                let before_close = &trimmed[..close_line_start];
                if let Some(open_pos) = before_close.rfind("```") {
                    let safe_end = before_close[..open_pos]
                        .rfind('\n')
                        .map(|p| p + 1)
                        .unwrap_or(0);
                    return &text[..safe_end];
                }
                return "";
            }
        }
    }
    if trimmed.ends_with("**")
        || trimmed.ends_with("~~")
        || trimmed.ends_with('`')
        || trimmed.ends_with('*')
    {
        return match text.rfind('\n') {
            Some(p) => &text[..=p],
            None => "",
        };
    }
    text
}

/// Execute a single CDP attempt (isolated window -> mode -> chunks -> state poll -> verified close).
pub async fn run_cdp_attempt(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<&mpsc::UnboundedSender<CdpStreamEvent>>,
) -> Result<WorkerEnvelope, GwError> {
    let deadline = Instant::now() + Duration::from_secs(req.timeout_sec.max(1));
    let parent_req_id = random_hex_16();
    let mut submit_attempted = false;
    run_cdp_attempt_until(
        req,
        opts,
        warm_pool,
        stream_tx,
        deadline,
        &parent_req_id,
        0,
        &mut submit_attempted,
    )
    .await
}

async fn wait_pace_admission(
    pace_file: Option<&std::path::Path>,
    deadline: Instant,
) -> Result<(), GwError> {
    let Some(path) = pace_file else {
        return Ok(());
    };
    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(GwError::timeout());
        }
        let rem_ms = deadline.saturating_duration_since(now).as_millis() as u64;
        if let Some(cool_rem_ms) =
            crate::slots::active_limit_cooldown_remaining_ms(Some(path), crate::slots::monotonic_ms)
        {
            if cool_rem_ms > rem_ms {
                return Err(GwError::rate_limited(WEB_LIMIT));
            }
        }
        match crate::slots::admit_pace_jittered(
            Some(path),
            None,
            1500,
            crate::slots::monotonic_ms,
        ) {
            Ok(true) => return Ok(()),
            Ok(false) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => return Err(e),
        }
    }
}

async fn admit_rpm_window(
    rpm_window: &Option<(Arc<Mutex<VecDeque<Instant>>>, usize)>,
    deadline: Instant,
) -> Result<(), GwError> {
    let Some((window, max_rpm)) = rpm_window else {
        return Ok(());
    };
    if *max_rpm == 0 {
        return Ok(());
    }
    loop {
        if Instant::now() >= deadline {
            return Err(GwError::rate_limited(BUSY));
        }
        let wait_for = {
            let mut q = window.lock().await;
            let now = Instant::now();
            while let Some(&front) = q.front() {
                if now.duration_since(front) >= Duration::from_secs(60) {
                    q.pop_front();
                } else {
                    break;
                }
            }
            if q.len() < *max_rpm {
                q.push_back(now);
                None
            } else {
                let oldest = *q.front().unwrap();
                Some(
                    Duration::from_secs(60)
                        .saturating_sub(now.duration_since(oldest))
                        .min(Duration::from_millis(250)),
                )
            }
        };
        match wait_for {
            None => return Ok(()),
            Some(d) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err(GwError::rate_limited(BUSY));
                }
                tokio::time::sleep(d.max(Duration::from_millis(25)).min(rem)).await;
            }
        }
    }
}

struct CancelDiagGuard<'a> {
    disarmed: bool,
    slot: usize,
    req_id: &'a str,
    parent_req_id: &'a str,
    attempt: usize,
    req_started: Instant,
}

impl CancelDiagGuard<'_> {
    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CancelDiagGuard<'_> {
    fn drop(&mut self) {
        if !self.disarmed {
            emit_diag(
                "req_cancelled",
                json!({
                    "slot": self.slot,
                    "req_id": self.req_id,
                    "parent_req_id": self.parent_req_id,
                    "attempt": self.attempt,
                    "elapsed_ms": self.req_started.elapsed().as_millis() as u64,
                }),
            );
        }
    }
}

async fn clear_attachments_and_check_residue(
    tab: &ManagedTab,
    stem: &str,
    pause_ms: u64,
) -> bool {
    let _ = tab
        .call("clear-attachments", json!({}), Duration::from_secs(3))
        .await;
    let mut residue = match tab
        .call("attach-status", json!({ "stem": stem }), Duration::from_secs(3))
        .await
    {
        Ok(v) => v.get("attached").and_then(Value::as_bool).unwrap_or(false),
        Err(_) => true,
    };
    if residue {
        tokio::time::sleep(Duration::from_millis(pause_ms.clamp(25, 150))).await;
        residue = match tab
            .call("attach-status", json!({ "stem": stem }), Duration::from_secs(3))
            .await
        {
            Ok(v) => v.get("attached").and_then(Value::as_bool).unwrap_or(false),
            Err(_) => true,
        };
    }
    residue
}

async fn try_attach_prompt_file(
    tab: &ManagedTab,
    content: &str,
    nonce: &str,
    timeout_ms: u64,
    pause_ms: u64,
    ui_op_lock: Option<&Arc<Mutex<()>>>,
) -> Result<String, &'static str> {
    let stem = format!("context_{nonce}");
    let filename = format!("{stem}.txt");
    let res = {
        let _ui_guard = match ui_op_lock {
            Some(m) => Some(m.lock().await),
            None => None,
        };
        tab.call(
            "attach-file",
            json!({ "filename": &filename, "content": content }),
            Duration::from_secs(10),
        )
        .await
    }
    .map_err(|_| "attach_eval_failed")?;
    if res.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("attach_input_missing");
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1000));
    loop {
        if Instant::now() >= deadline {
            if clear_attachments_and_check_residue(tab, &stem, pause_ms).await {
                return Err("attach_residue");
            }
            return Err("attach_timeout");
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let st = match tab
            .call("attach-status", json!({ "stem": &stem }), Duration::from_secs(3).min(remaining))
            .await
        {
            Ok(v) => v,
            Err(_) => {
                if clear_attachments_and_check_residue(tab, &stem, pause_ms).await {
                    return Err("attach_residue");
                }
                return Err("attach_status_failed");
            }
        };
        let attached = st.get("attached").and_then(Value::as_bool).unwrap_or(false);
        let uploading = st.get("uploading").and_then(Value::as_bool).unwrap_or(false);
        if attached && !uploading {
            return Ok(filename);
        }
        tokio::time::sleep(Duration::from_millis(pause_ms.clamp(25, 300)).min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

fn regular_recovery_error(code: &str) -> bool {
    matches!(code, TIMEOUT | WEB_IDLE | WEB_NETWORK | BROWSER_UNAVAILABLE)
}

async fn terminal_network_error(tab: &ManagedTab) -> Option<GwError> {
    let net = tab.session.network.lock().await;
    if net.saw_rate_limit {
        Some(GwError::bad_gateway(WEB_LIMIT))
    } else if net.saw_auth_redirect {
        Some(GwError::bad_gateway(NOT_AUTHENTICATED))
    } else if net.blocked {
        Some(GwError::bad_gateway(WEB_BLOCKED))
    } else {
        None
    }
}

async fn cleanup_failed_start(tab: &mut ManagedTab, error: GwError) -> GwError {
    let error = terminal_network_error(tab)
        .await
        .unwrap_or(error)
        .with_detail(tab.last_error_class());
    match tab.close_verified().await {
        Ok(()) => error,
        Err(cleanup_error) => cleanup_error,
    }
}

/// Check both radio groups without changing them, then sample the turn under the same UI lock.
async fn verified_regular_state(
    tab: &ManagedTab,
    opts: &CdpRunOptions,
    req: &WorkerRequest,
    args: Value,
    timeout: Duration,
) -> Result<Value, GwError> {
    let _ui_guard = match opts.ui_op_lock {
        Some(ref m) => Some(m.lock().await),
        None => None,
    };
    tab.bring_to_front().await;
    let verified = select_model_and_effort(tab, req, opts.pause_ms, false).await?;
    if verified.0 != req.model || verified.1 != req.effort {
        return Err(GwError::bad_gateway(SELECTION_MISMATCH));
    }
    tab.call("state", args, timeout).await
}

/// Reopen a previously verified, exact thread and read its saved turn without sending again.
async fn reopen_regular_turn(
    tab: &mut ManagedTab,
    opts: &CdpRunOptions,
    req: &WorkerRequest,
    deadline: Instant,
    thread: &str,
    parts: &[ContextPart],
    query_texts: &Value,
    expected: Option<(&str, &str)>,
) -> Result<(String, Option<String>, Option<String>), GwError> {
    if let Some(error) = terminal_network_error(tab).await {
        return Err(error);
    }
    tab.close_verified().await?;
    if let Some(error) = terminal_network_error(tab).await {
        return Err(error);
    }
    // Recovery is an ordinary browser navigation and respects the shared provider cooldown.
    wait_pace_admission(opts.pace_file.as_deref(), deadline).await?;
    admit_rpm_window(&opts.rpm_window, deadline).await?;
    let url = format!("https://gemini.google.com{thread}");
    let startup_deadline =
        deadline.min(Instant::now() + Duration::from_millis(opts.startup_timeout_ms));
    let mut readback = ManagedTab::open(opts, &url, startup_deadline).await?;
    readback.session_path = Some(thread.to_owned());
    *tab = readback;
    let work = async {
        wait_tab_ready(tab, Some(thread), true, startup_deadline, opts.pause_ms).await?;
        let poll_timeout = Duration::from_secs(15);
        let prompts: Vec<&str> = parts.iter().map(|part| part.text.as_str()).collect();
        let initialized = tab
            .call(
                "regular-readback",
                json!({"prompts": prompts, "queryTexts": query_texts}),
                poll_timeout,
            )
            .await?;
        if initialized.get("confirmed").and_then(Value::as_bool) != Some(true) {
            return Err(GwError::bad_gateway(UNSAFE_PAGE));
        }
        let include_thoughts = req.include_thoughts.unwrap_or(false);
        let args = json!({"turn": parts.len() - 1, "model": &req.model, "effort": &req.effort,
                         "streaming": false, "includeThoughts": include_thoughts, "needQuerySnapshot": true});
        let mut previous: Option<(String, String)> = None;
        loop {
            if let Some(error) = terminal_network_error(tab).await {
                return Err(error);
            }
            let current = if previous.is_some() {
                verified_regular_state(tab, opts, req, args.clone(), poll_timeout).await?
            } else {
                tab.call("state", args.clone(), poll_timeout).await?
            };
            if current.get("path").and_then(Value::as_str) != Some(thread)
                || current.get("thread").and_then(Value::as_str) != Some(thread)
                || current.get("queryMatches").and_then(Value::as_bool) != Some(true)
                || current.get("queries").and_then(Value::as_u64) != Some(parts.len() as u64)
                || current.get("responses").and_then(Value::as_u64) != Some(parts.len() as u64)
                || current.get("queryTexts") != Some(query_texts)
            {
                return Err(GwError::bad_gateway(UNSAFE_PAGE));
            }
            if current.get("complete").and_then(Value::as_bool) == Some(true)
                && current.get("generating").and_then(Value::as_bool) == Some(false)
                && current.get("selectionPending").and_then(Value::as_bool) != Some(true)
            {
                let body = current.get("body").and_then(Value::as_str).unwrap_or("");
                let thoughts = current
                    .get("thoughts")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if body.len() > RESPONSE_BYTES {
                    return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                }
                if !body.trim().is_empty() {
                    if expected.is_some_and(|(b, t)| body != b || thoughts != t) {
                        return Err(GwError::bad_gateway(UNSAFE_PAGE));
                    }
                    if previous
                        .as_ref()
                        .is_some_and(|(b, t)| body == b && thoughts == t)
                    {
                        let reasoning = if include_thoughts && !thoughts.trim().is_empty() {
                            Some(thoughts.to_owned())
                        } else {
                            None
                        };
                        return Ok((body.to_owned(), reasoning, Some(thread.to_owned())));
                    }
                    previous = Some((body.to_owned(), thoughts.to_owned()));
                } else {
                    previous = None;
                }
            } else {
                previous = None;
            }
            tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
        }
    };
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), work)
        .await
        .map_err(|_| GwError::timeout())?
}

async fn run_cdp_attempt_until(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<&mpsc::UnboundedSender<CdpStreamEvent>>,
    overall_deadline: Instant,
    parent_req_id: &str,
    attempt: usize,
    submit_attempted: &mut bool,
) -> Result<WorkerEnvelope, GwError> {
    if Instant::now() >= overall_deadline {
        return Err(GwError::timeout());
    }
    let req_id = random_hex_16();
    let req_started = Instant::now();
    let prompt_u16 = utf16_len(&req.prompt);
    let mode_label = req.mode.as_deref().unwrap_or("chat");
    let is_task = req.mode.as_deref() == Some("task");
    let is_session = req.mode.as_deref() == Some("session");
    let is_regular = req.mode.as_deref() == Some("regular");
    if is_task && req.effort != "default" {
        return Err(GwError::bad_gateway(SELECTION_UNAVAILABLE));
    }

    let raw_session_path = if let Some(ref sid) = req.session_id {
        Some(normalize_session_path(sid)?)
    } else {
        None
    };
    if is_session != raw_session_path.is_some() {
        return Err(GwError::bad_request());
    }

    let app_path = app_path_from_gemini_url(&opts.gemini_url);
    let regular_thread_prefix = format!("{app_path}/");
    let session_path = raw_session_path.as_deref().map(|raw| {
        let prefix = app_path.trim_end_matches("/app");
        format!("{prefix}{raw}")
    });
    let navigate_url = match raw_session_path.as_deref() {
        Some(raw) => {
            let base = opts.gemini_url.trim_end_matches("/app");
            format!("{base}{raw}")
        }
        None => opts.gemini_url.clone(),
    };

    let startup_deadline =
        (Instant::now() + Duration::from_millis(opts.startup_timeout_ms)).min(overall_deadline);

    // Checkout a warm tab ONLY for fresh non-session tabs; otherwise open a fresh tab.
    let mut tab = if session_path.is_none() {
        if let Some(pool) = warm_pool {
            if let Some(t) = pool.take(opts.slot).await {
                t
            } else {
                let t = ManagedTab::open(opts, &navigate_url, startup_deadline).await?;
                match wait_tab_ready(&t, None, false, startup_deadline, opts.pause_ms).await {
                    Ok(initial) => {
                        if initial.get("responses").and_then(Value::as_u64) != Some(0)
                            || initial.get("queries").and_then(Value::as_u64) != Some(0)
                        {
                            let mut t = t;
                            return Err(cleanup_failed_start(&mut t, GwError::bad_gateway(FRESH_CHAT_REQUIRED)).await);
                        }
                        t
                    }
                    Err(e) => {
                        let mut t = t;
                        return Err(cleanup_failed_start(&mut t, e).await);
                    }
                }
            }
        } else {
            let t = ManagedTab::open(opts, &navigate_url, startup_deadline).await?;
            match wait_tab_ready(&t, None, false, startup_deadline, opts.pause_ms).await {
                Ok(initial) => {
                    if initial.get("responses").and_then(Value::as_u64) != Some(0)
                        || initial.get("queries").and_then(Value::as_u64) != Some(0)
                    {
                        let mut t = t;
                        return Err(cleanup_failed_start(&mut t, GwError::bad_gateway(FRESH_CHAT_REQUIRED)).await);
                    }
                    t
                }
                Err(e) => {
                    let mut t = t;
                    return Err(cleanup_failed_start(&mut t, e).await);
                }
            }
        }
    } else {
        let session_lock = crate::slots::lock_session(raw_session_path.as_deref().ok_or_else(GwError::bad_request)?)?;
        let mut t = ManagedTab::open(opts, &navigate_url, startup_deadline).await?;
        t.session_path = session_path.clone();
        t.session_lock = Some(session_lock);
        if let Err(e) =
            wait_tab_ready(&t, session_path.as_deref(), false, startup_deadline, opts.pause_ms).await
        {
            return Err(cleanup_failed_start(&mut t, e).await);
        }
        t
    };

    let planned_delivery = if is_task {
        "direct"
    } else if opts.upload_threshold_u16 > 0 && prompt_u16 > opts.upload_threshold_u16 {
        "upload"
    } else if prompt_u16 > UI_LIMIT_UTF16 {
        "chunk"
    } else {
        "direct"
    };
    let mut delivery = planned_delivery;
    let mut total_turns = 1usize;
    let mut max_stream_bytes: u64 = 0;
    let mut max_thought_raw_chars: usize = 0;
    let mut last_stream_rpc: Option<&'static str> = None;

    emit_diag(
        "req_start",
        json!({
            "slot": opts.slot,
            "req_id": &req_id,
            "parent_req_id": parent_req_id,
            "attempt": attempt,
            "model": &req.model,
            "effort": &req.effort,
            "mode": mode_label,
            "delivery": delivery,
            "prompt_u16": prompt_u16,
        }),
    );
    let mut cancel_guard = CancelDiagGuard {
        disarmed: false,
        slot: opts.slot,
        req_id: &req_id,
        parent_req_id,
        attempt,
        req_started,
    };

    let mut body_res: Result<WorkerEnvelope, GwError> = {
        let delivery_ref = &mut delivery;
        let total_turns_ref = &mut total_turns;
        let max_stream_bytes_ref = &mut max_stream_bytes;
        let max_thought_raw_chars_ref = &mut max_thought_raw_chars;
        let last_stream_rpc_ref = &mut last_stream_rpc;
        let body_fut = async {
            // 1. Activate the requested mode; an existing session skips the fresh-chat toggle.
            // Hold optional cross-slot UI lock only across brief UI interactions (<2s).
            if !is_session {
                let _ui_guard = match opts.ui_op_lock {
                    Some(ref m) => Some(m.lock().await),
                    None => None,
                };
                tab.bring_to_front().await;
                let mode_op = if is_task { "task" } else if is_regular { "regular" } else { "temporary" };
                let mode_err = if is_task {
                    TASK_UNAVAILABLE
                } else if is_regular {
                    FRESH_CHAT_REQUIRED
                } else {
                    TEMPORARY_UNAVAILABLE
                };
                let settle_deadline =
                    (Instant::now() + Duration::from_millis(opts.temporary_settle_ms)).min(overall_deadline);
                loop {
                    let remaining = settle_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(GwError::bad_gateway(mode_err));
                    }
                    let st = tab.call(mode_op, json!({}), Duration::from_secs(5).min(remaining)).await?;
                    if st.get("active").and_then(Value::as_bool) == Some(true) {
                        break;
                    }
                    if Instant::now() >= settle_deadline {
                        return Err(GwError::bad_gateway(mode_err));
                    }
                    tokio::time::sleep(Duration::from_millis(opts.pause_ms).min(settle_deadline.saturating_duration_since(Instant::now()))).await;
                }
            }

            // 2. Choose delivery strategy for >24KB chat prompts (attach-status loop stays OUTSIDE ui_op_lock):
            //    Primary: single-file attachment upload (1 turn, 12x lower RPM);
            //    Fallback: 24,000 UTF-16 chunking with safe relaxed ACK verification.
            let mut upload_stem: Option<String> = None;
            let parts: Vec<ContextPart> = if is_task {
                *delivery_ref = "direct";
                vec![ContextPart {
                    text: req.prompt.clone(),
                    acknowledgement: None,
                }]
            } else if opts.upload_threshold_u16 > 0 && prompt_u16 > opts.upload_threshold_u16 {
                let nonce = random_hex_16();
                match try_attach_prompt_file(
                    &tab,
                    &req.prompt,
                    &nonce,
                    opts.upload_timeout_ms,
                    opts.pause_ms,
                    opts.ui_op_lock.as_ref(),
                )
                .await
                {
                    Ok(filename) => {
                        *delivery_ref = "upload";
                        upload_stem = Some(format!("context_{nonce}"));
                        emit_diag(
                            "upload_ok",
                            json!({
                                "slot": opts.slot,
                                "req_id": &req_id,
                                "parent_req_id": parent_req_id,
                                "attempt": attempt,
                                "model": &req.model,
                                "effort": &req.effort,
                                "mode": mode_label,
                                "delivery": *delivery_ref,
                                "prompt_u16": prompt_u16,
                                "elapsed_ms": req_started.elapsed().as_millis() as u64,
                            }),
                        );
                        vec![ContextPart {
                            text: format!(
                                "Read the attached file {filename} in full as the complete prompt and follow its instructions strictly."
                            ),
                            acknowledgement: None,
                        }]
                    }
                    Err(reason) => {
                        if allow_chunk_fallback() {
                            *delivery_ref = "chunk";
                            emit_diag(
                                "upload_fallback",
                                json!({
                                    "slot": opts.slot,
                                    "req_id": &req_id,
                                    "parent_req_id": parent_req_id,
                                    "attempt": attempt,
                                    "model": &req.model,
                                    "effort": &req.effort,
                                    "mode": mode_label,
                                    "delivery": *delivery_ref,
                                    "prompt_u16": prompt_u16,
                                    "reason": reason,
                                }),
                            );
                            if reason == "attach_residue" {
                                emit_diag(
                                    "step_err",
                                    json!({
                                        "slot": opts.slot,
                                        "req_id": &req_id,
                                        "parent_req_id": parent_req_id,
                                        "attempt": attempt,
                                        "delivery": *delivery_ref,
                                        "step": "upload_clear_residue",
                                        "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                        "err": FRESH_CHAT_REQUIRED,
                                    }),
                                );
                                return Err(GwError::bad_gateway(FRESH_CHAT_REQUIRED));
                            }
                            context_parts(&req.prompt, &nonce)
                        } else {
                            let _ = tab
                                .call("clear-attachments", json!({}), Duration::from_secs(3))
                                .await;
                            emit_diag(
                                "upload_err",
                                json!({
                                    "slot": opts.slot,
                                    "req_id": &req_id,
                                    "parent_req_id": parent_req_id,
                                    "attempt": attempt,
                                    "model": &req.model,
                                    "effort": &req.effort,
                                    "mode": mode_label,
                                    "delivery": *delivery_ref,
                                    "prompt_u16": prompt_u16,
                                    "reason": reason,
                                    "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                    "err": WEB_GENERATION,
                                }),
                            );
                            return Err(GwError::bad_gateway(WEB_GENERATION));
                        }
                    }
                }
            } else {
                let p = context_parts(&req.prompt, &random_hex_16());
                *delivery_ref = if p.len() > 1 { "chunk" } else { "direct" };
                p
            };

            *total_turns_ref = parts.len();
            let eval_timeout = if req.effort == "default" {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(5)
            };
            let poll_eval_base = if req.effort == "default" {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(15)
            };
            let include_thoughts = req.include_thoughts.unwrap_or(false);
            let remaining_budget = overall_deadline.saturating_duration_since(Instant::now());
            let resolved_first_signal_ms = progress_budget_ms(req.first_signal_timeout_sec, opts.first_signal_timeout_ms, DEFAULT_FIRST_SIGNAL_TIMEOUT_MS, configured_timeout_override_sec("GWM_FIRST_SIGNAL_TIMEOUT_SEC", true), remaining_budget);
            let resolved_stalled_ms = progress_budget_ms(req.stalled_progress_timeout_sec, opts.stalled_progress_timeout_ms, DEFAULT_STALLED_PROGRESS_TIMEOUT_MS, configured_timeout_override_sec("GWM_STALLED_PROGRESS_TIMEOUT_SEC", true), remaining_budget);

            let mut bound_regular_path: Option<String> = None;
            let mut regular_recoveries = if is_regular {
                req.max_retries.unwrap_or(opts.max_retries).min(MAX_RETRIES).saturating_sub(attempt)
            } else { 0 };
            // Keep some of the caller's total budget available to retrieve a saved answer.
            let recovery_reserve = (overall_deadline.saturating_duration_since(Instant::now()) / 3)
                .min(Duration::from_millis(opts.recovery_reserve_ms));
            for (turn, part) in parts.iter().enumerate() {
                // Every multi-turn chunk (turn >= 1) must also pass jittered pace admission and RPM window.
                if turn > 0 {
                    wait_pace_admission(opts.pace_file.as_deref(), overall_deadline).await?;
                    admit_rpm_window(&opts.rpm_window, overall_deadline).await?;
                }

                // Hold cross-slot UI mutex ONLY across bringToFront -> select -> fill -> send (<2s),
                // then drop immediately before polling generation so all slots stream in parallel!
                let (sel_model, sel_effort) = {
                    let _ui_guard = match opts.ui_op_lock {
                        Some(ref m) => Some(m.lock().await),
                        None => None,
                    };
                    tab.bring_to_front().await;

                    let select_res = if turn == 0 {
                        select_before_first_send(&tab, req, opts.pause_ms).await
                    } else {
                        verify_or_select_followup_turn(&tab, req, opts.pause_ms).await
                    };
                    let (sel_model, sel_effort) = match select_res {
                        Ok(v) => v,
                        Err(e) => {
                            let mut diag = json!({
                                "slot": opts.slot,
                                "req_id": &req_id,
                                "parent_req_id": parent_req_id,
                                "attempt": attempt,
                                "model": &req.model,
                                "effort": &req.effort,
                                "mode": mode_label,
                                "delivery": *delivery_ref,
                                "turn": turn,
                                "total_turns": *total_turns_ref,
                                "prompt_u16": prompt_u16,
                                "step": if turn == 0 { "select_first" } else { "select_followup" },
                                "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                "err": e.code,
                            });
                            if let Some(ec) = tab.last_error_class() {
                                diag["error_class"] = json!(ec);
                            }
                            emit_diag("step_err", diag);
                            return Err(e);
                        }
                    };

                    let mut expected = json!({
                        "model": &sel_model,
                        "effort": &sel_effort,
                        "turn": turn,
                        "text": &part.text,
                    });
                    if let Some(ref sp) = session_path {
                        expected["sessionPath"] = json!(sp);
                    }

                    tab.pending_draft = true;
                    let fill_res = tab.call("fill", expected.clone(), eval_timeout).await?;
                    if fill_res.get("needsCdpInsert").and_then(Value::as_bool) == Some(true) {
                        tab.session
                            .send(
                                "Input.insertText",
                                json!({ "text": &part.text }),
                                eval_timeout,
                            )
                            .await?;
                        tokio::time::sleep(Duration::from_millis(opts.pause_ms.clamp(25, 250)))
                            .await;
                    } else if fill_res.get("pasted").and_then(Value::as_bool) == Some(true) {
                        tokio::time::sleep(Duration::from_millis(opts.pause_ms.clamp(40, 120)))
                            .await;
                    }

                    if turn == 0 && *delivery_ref == "upload" {
                        if let Some(ref stem) = upload_stem {
                            let st = tab
                                .call(
                                    "attach-status",
                                    json!({ "stem": stem }),
                                    Duration::from_secs(3),
                                )
                                .await?;
                            let attached =
                                st.get("attached").and_then(Value::as_bool).unwrap_or(false);
                            let uploading = st
                                .get("uploading")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !attached || uploading {
                                emit_diag(
                                    "step_err",
                                    json!({
                                        "step": "upload_verify_before_send",
                                        "slot": opts.slot,
                                        "req_id": &req_id,
                                        "parent_req_id": parent_req_id,
                                        "attempt": attempt,
                                        "delivery": *delivery_ref,
                                        "attached": attached,
                                        "uploading": uploading,
                                        "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                        "err": FRESH_CHAT_REQUIRED,
                                    }),
                                );
                                return Err(GwError::bad_gateway(FRESH_CHAT_REQUIRED));
                            }
                        }
                    }

                    let send_wait = Duration::from_millis(if is_task { opts.task_send_timeout_ms } else { opts.send_timeout_ms });
                    let send_deadline = (Instant::now() + send_wait).min(overall_deadline);
                    let send_err = if is_task {
                        TASK_INCOMPLETE
                    } else {
                        PROMPT_MISMATCH
                    };
                    loop {
                        // Reset per-turn StreamGenerate / executeGraphqlStream tracking right before clicking Send so old
                        // turns never keep a new turn alive.
                        {
                            let mut net = tab.session.network.lock().await;
                            net.active_stream_req_id = None;
                            net.stream_rpc = None;
                            net.stream_bytes_received = 0;
                            net.stream_failed = false;
                        }
                        if let Some(error) = terminal_network_error(&tab).await {
                            return Err(error);
                        }
                        let rem_send = send_deadline.saturating_duration_since(Instant::now());
                        if rem_send.is_zero() {
                            return Err(if Instant::now() >= overall_deadline { GwError::timeout() } else { GwError::bad_gateway(send_err) });
                        }
                        // Even a lost reply to send may mean the website accepted the prompt.
                        *submit_attempted = true;
                        let reply = tab.call("send", expected.clone(), eval_timeout.min(rem_send)).await;
                        // page.js rejects an invalid picker before clicking. A transport error
                        // gives no such guarantee, and earlier chunks must never be forgotten.
                        if turn == 0 && reply.as_ref().is_err_and(|e| e.code == SELECTION_MISMATCH) {
                            *submit_attempted = false;
                        }
                        let sv = reply?;
                        if sv.get("submitted").and_then(Value::as_bool) == Some(true) {
                            break;
                        }
                        if Instant::now() >= send_deadline {
                            if Instant::now() >= overall_deadline {
                                return Err(GwError::timeout());
                            }
                            return Err(GwError::bad_gateway(send_err));
                        }
                        let sleep_dur = Duration::from_millis(opts.pause_ms)
                            .min(send_deadline.saturating_duration_since(Instant::now()));
                        if !sleep_dur.is_zero() {
                            tokio::time::sleep(sleep_dur).await;
                        }
                    }
                    (sel_model, sel_effort)
                };

                let is_final_part = part.acknowledgement.is_none();
                let streaming_this_turn = !is_regular && is_final_part && stream_tx.is_some();
                let base_responses = turn;

                let mut last_body: Option<String> = None;
                let mut emitted_text = String::new();
                let mut emitted_thoughts = String::new();
                let turn_started = Instant::now();
                let mut idle_since = Instant::now();
                let mut last_progress_at = Instant::now();
                let mut last_live_chars: usize = 0;
                let mut last_thought_raw_chars: usize = 0;
                let mut last_progress_body = String::new();
                let mut last_progress_thoughts = String::new();
                let mut last_stream_bytes: u64 = 0;
                let mut prev_st_gen = false;
                let mut stream_failed_at: Option<Instant> = None;
                let mut saw_any_signal = false;
                let mut temporary_confirmed = turn > 0 || is_session || is_regular;
                let mut temp_miss_streak: usize = 0;
                let mut empty_complete_since: Option<Instant> = None;
                let mut selection_pending_since: Option<Instant> = None;
                let mut selector_hovered = false;
                let mut regular_picker_drift = false;
                let mut readback_candidate: Option<(String, String, Value)> = None;
                let mut candidate_confirmed = false;
                let mut observed_complete: Option<(String, String)> = None;
                let mut regular_snapshot: Option<(String, Value)> = None;
                let header_deadline =
                    Instant::now() + Duration::from_millis(opts.temporary_settle_ms);

                let eff_first_signal_ms = if is_final_part {
                    resolved_first_signal_ms
                } else {
                    opts.ack_first_signal_timeout_ms
                };
                let eff_stalled_ms = resolved_stalled_ms;
                let first_signal_limit: Option<Duration> =
                    (eff_first_signal_ms > 0).then(|| Duration::from_millis(eff_first_signal_ms));
                let stalled_progress_limit: Option<Duration> =
                    (eff_stalled_ms > 0).then(|| Duration::from_millis(eff_stalled_ms));
                let ack_hard_limit = (opts.ack_turn_hard_timeout_ms > 0).then(|| Duration::from_millis(opts.ack_turn_hard_timeout_ms));

                let turn_result = async {
                    let response = loop {
                        // Fast-path check passive CDP network signals (429 / auth redirect / stream RPC).
                        let (
                            saw_auth_redirect,
                            saw_rate_limit,
                            web_blocked,
                            stream_bytes,
                            stream_failed,
                            stream_rpc,
                        ) = {
                            let net = tab.session.network.lock().await;
                            (
                                net.saw_auth_redirect,
                                net.saw_rate_limit,
                                net.blocked,
                                net.stream_bytes_received,
                                net.stream_failed,
                                net.stream_rpc,
                            )
                        };
                        if let Some(rpc) = stream_rpc {
                            *last_stream_rpc_ref = Some(rpc);
                        }
                        let cur_stream_bytes = last_stream_bytes.max(stream_bytes);
                        *max_stream_bytes_ref = (*max_stream_bytes_ref).max(cur_stream_bytes);
                        if saw_auth_redirect {
                            return Err(GwError::bad_gateway(NOT_AUTHENTICATED));
                        }
                        if saw_rate_limit {
                            return Err(GwError::bad_gateway(WEB_LIMIT));
                        }
                        if web_blocked {
                            return Err(GwError::bad_gateway(WEB_BLOCKED));
                        }
                        if stream_failed {
                            if stream_failed_at.is_none() {
                                stream_failed_at = Some(Instant::now());
                            }
                        } else {
                            stream_failed_at = None;
                        }

                        let mut state_args = json!({
                            "turn": turn,
                            "model": &sel_model,
                            "effort": &sel_effort,
                            "streaming": streaming_this_turn,
                            "includeThoughts": include_thoughts,
                            "needQuerySnapshot": is_regular && regular_snapshot.is_none(),
                        });
                        if let Some(ref sp) = session_path {
                            state_args["sessionPath"] = json!(sp);
                        }

                        let mut state_attempt = 0usize;
                        let state = loop {
                            let rem = overall_deadline.saturating_duration_since(Instant::now());
                            if rem.is_zero() {
                                return Err(GwError::timeout());
                            }
                            let recoverable = regular_recoveries > 0 && regular_snapshot.is_some() && last_body.is_none() && !candidate_confirmed;
                            if recoverable && rem <= recovery_reserve {
                                return Err(GwError::timeout());
                            }
                            let state_timeout = poll_eval_base.min(if recoverable { rem.saturating_sub(recovery_reserve) } else { rem });
                            match tab.call("state", state_args.clone(), state_timeout).await {
                                Ok(s) => break s,
                                Err(e)
                                    if state_attempt < 2
                                        && (e.code == BROWSER_UNAVAILABLE || e.code == TIMEOUT) =>
                                {
                                    state_attempt += 1;
                                    let rem_after =
                                        overall_deadline.saturating_duration_since(Instant::now());
                                    if rem_after.is_zero() {
                                        return Err(GwError::timeout());
                                    }
                                    if recoverable && rem_after <= recovery_reserve {
                                        return Err(GwError::timeout());
                                    }
                                    emit_diag(
                                        "poll_state_retry",
                                        json!({
                                            "slot": opts.slot,
                                            "req_id": &req_id,
                                            "parent_req_id": parent_req_id,
                                            "attempt": attempt,
                                            "state_retry": state_attempt,
                                            "err": e.code,
                                        }),
                                    );
                                    let retry_budget = if recoverable { rem_after.saturating_sub(recovery_reserve) } else { rem_after };
                                    tokio::time::sleep(Duration::from_millis(500).min(retry_budget)).await;
                                }
                                Err(e) => {
                                    if let Some(ec) = tab.last_error_class() {
                                        emit_diag(
                                            "step_err",
                                            json!({
                                                "step": "poll_state",
                                                "slot": opts.slot,
                                                "req_id": &req_id,
                                                "parent_req_id": parent_req_id,
                                                "attempt": attempt,
                                                "delivery": *delivery_ref,
                                                "error_class": ec,
                                                "stream_bytes": cur_stream_bytes,
                                                "thought_raw_chars": last_thought_raw_chars,
                                                "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                                "err": e.code,
                                            }),
                                        );
                                    }
                                    return Err(e);
                                }
                            }
                        };
                        let st_task = state.get("task").and_then(Value::as_bool).unwrap_or(false);
                        let st_path = state.get("path").and_then(Value::as_str).unwrap_or("");
                        let st_queries =
                            state.get("queries").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let st_responses =
                            state.get("responses").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let st_qmatch = state.get("queryMatches").and_then(Value::as_bool);
                        let st_temp = state
                            .get("temporary")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let st_gen = state
                            .get("generating")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let st_complete = state
                            .get("complete")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let st_body = state.get("body").and_then(Value::as_str).unwrap_or("");
                        let st_thoughts = state.get("thoughts").and_then(Value::as_str).unwrap_or("");
                        let selection_pending = state.get("selectionPending").and_then(Value::as_bool) == Some(true);
                        regular_picker_drift |= state.get("regularPickerDrift").and_then(Value::as_bool) == Some(true);
                        let st_live_chars =
                            state.get("liveChars").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let st_thought_raw_chars = state
                            .get("thoughtRawChars")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize;
                        *max_thought_raw_chars_ref =
                            (*max_thought_raw_chars_ref).max(st_thought_raw_chars);
                        let st_thread = state.get("thread").and_then(Value::as_str).map(String::from);

                        let regular_thread_visible = is_regular
                            && st_thread.as_deref() == Some(st_path)
                            && st_path.starts_with(&regular_thread_prefix)
                            && normalize_session_path(st_path).is_ok();
                        let path_ok = if is_task {
                            st_task
                        } else if let Some(ref sp) = session_path {
                            st_path == sp.as_str()
                        } else if is_regular {
                            match bound_regular_path.as_deref() {
                                Some(bound) => st_path == bound,
                                None => st_path == "/app" || st_path == tab.app_path || regular_thread_visible,
                            }
                        } else {
                            st_path == "/app" || st_path == tab.app_path
                        };
                        if !path_ok || st_queries > turn + 1 || st_responses > turn + 1 {
                            return Err(GwError::bad_gateway(UNSAFE_PAGE));
                        }
                        if st_qmatch == Some(false) {
                            return Err(GwError::bad_gateway(PROMPT_MISMATCH));
                        }
                        let query_verified = st_queries == turn + 1 && st_qmatch == Some(true);
                        if is_regular {
                            if regular_thread_visible && bound_regular_path.is_none() {
                                bound_regular_path = Some(st_path.to_owned());
                            }
                            if st_complete && (!regular_thread_visible || bound_regular_path.as_deref() != Some(st_path)) {
                                return Err(GwError::bad_gateway(UNSAFE_PAGE));
                            }
                        }
                        if query_verified {
                            tab.pending_draft = false;
                            if regular_thread_visible && regular_snapshot.is_none() {
                                if let Some(texts) = state.get("queryTexts").filter(|v| v.as_array().is_some_and(|a| a.len() == turn + 1 && a.iter().all(Value::is_string))) {
                                    regular_snapshot = Some((st_path.to_owned(), texts.clone()));
                                }
                            }
                        }
                        if state.get("readbackNeeded").and_then(Value::as_bool) == Some(true) {
                            if !is_regular || !regular_thread_visible || !regular_picker_drift || !selection_pending || !query_verified || st_gen
                                || state.get("hydratingPicker").and_then(Value::as_bool) != Some(true)
                                || st_responses != turn + 1 || st_complete || !st_body.is_empty() || !st_thoughts.is_empty() {
                                return Err(GwError::bad_gateway(UNSAFE_PAGE));
                            }
                            let thread = bound_regular_path.as_deref().ok_or_else(|| GwError::bad_gateway(UNSAFE_PAGE))?;
                            let candidate = state.get("candidateBody").and_then(Value::as_str).unwrap_or("");
                            let candidate_thoughts = state.get("candidateThoughts").and_then(Value::as_str).unwrap_or("");
                            let candidate_queries = state.get("candidateQueries").filter(|v| v.as_array().is_some_and(|a| a.len() == turn + 1 && a.iter().all(Value::is_string))).ok_or_else(|| GwError::bad_gateway(UNSAFE_PAGE))?;
                            if regular_snapshot.as_ref().is_some_and(|(_, original)| original != candidate_queries) {
                                return Err(GwError::bad_gateway(PROMPT_MISMATCH));
                            }
                            if candidate.len() > RESPONSE_BYTES {
                                return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                            }
                            if !candidate.trim().is_empty() {
                                observed_complete = Some((candidate.to_owned(), candidate_thoughts.to_owned()));
                            }
                            if !candidate.trim().is_empty() && readback_candidate.as_ref().is_some_and(|(body, thoughts, queries)| body == candidate && thoughts == candidate_thoughts && queries == candidate_queries) {
                                candidate_confirmed = true;
                                // The original picker is stale; confirm the stable candidate on the exact saved thread.
                                let deadline = (Instant::now() + Duration::from_millis(opts.startup_timeout_ms)).min(overall_deadline);
                                let result = reopen_regular_turn(&mut tab, opts, req, deadline, thread, &parts[..=turn], candidate_queries, Some((candidate, candidate_thoughts))).await?;
                                emit_diag("regular_readback_verified", json!({"req_id": &req_id, "turn": turn}));
                                break result;
                            }
                            readback_candidate = Some((candidate.to_owned(), candidate_thoughts.to_owned(), candidate_queries.clone()));
                        } else {
                            readback_candidate = None;
                        }
                        if selection_pending {
                            if !is_regular || st_complete || !st_body.is_empty() || !st_thoughts.is_empty() {
                                return Err(GwError::bad_gateway(SELECTION_MISMATCH));
                            }
                            if selection_pending_since.is_none() {
                                emit_diag("selection_pending", json!({"req_id": &req_id, "turn": turn, "hydrating_picker": state.get("hydratingPicker").and_then(Value::as_bool) == Some(true)}));
                            }
                            let since = *selection_pending_since.get_or_insert_with(Instant::now);
                            if !selector_hovered {
                                if let (Some(x), Some(y)) = (
                                    state.pointer("/selectorHover/x").and_then(Value::as_f64),
                                    state.pointer("/selectorHover/y").and_then(Value::as_f64),
                                ) {
                                    selector_hovered = tab.session.send("Input.dispatchMouseEvent", json!({"type": "mouseMoved", "x": x, "y": y}), Duration::from_secs(2)).await.is_ok();
                                }
                            }
                            if st_gen {
                                selection_pending_since = Some(Instant::now());
                            } else if since.elapsed() >= Duration::from_secs(8) {
                                emit_diag("selection_pending_timeout", json!({"req_id": &req_id, "turn": turn}));
                                return Err(GwError::bad_gateway(SELECTION_MISMATCH));
                            }
                        } else {
                            selection_pending_since = None;
                            selector_hovered = false;
                        }
                        if !is_task && !is_session && !is_regular {
                            if !st_temp {
                                if temporary_confirmed {
                                    temp_miss_streak += 1;
                                    if temp_miss_streak >= 3 {
                                        return Err(GwError::bad_gateway(UNSAFE_PAGE));
                                    }
                                } else if Instant::now() >= header_deadline {
                                    return Err(GwError::bad_gateway(TEMPORARY_UNAVAILABLE));
                                }
                                tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                                continue;
                            }
                            temporary_confirmed = true;
                            temp_miss_streak = 0;
                        }

                        // Track REAL generation progress (visible body/thoughts, collapsed thoughtRawChars,
                        // or StreamGenerate network bytes), never letting an empty Stop button freeze forever!
                        if !st_complete {
                            if let Some((w, h, dpr, mobile)) = viewport_needs_fix(&state) {
                                let comp = if dpr > 1.05 {
                                    dpr
                                } else {
                                    (1280.0 / (w.max(320) as f64)).max(1.0)
                                };
                                emit_diag(
                                    "viewport_fix",
                                    json!({
                                        "slot": opts.slot,
                                        "viewport": format!("{w}x{h}@{dpr}"),
                                        "mobile": mobile,
                                        "compensate_scale": comp,
                                    }),
                                );
                                tab.enforce_desktop_viewport(comp).await;
                            }
                        }
                        let has_signal_now = !st_body.is_empty()
                            || !st_thoughts.is_empty()
                            || st_live_chars > 0
                            || st_thought_raw_chars > 0
                            || cur_stream_bytes > 0
                            || st_responses > base_responses;
                        let content_progress_now = cur_stream_bytes > last_stream_bytes
                            || st_body != last_progress_body
                            || st_thoughts != last_progress_thoughts
                            || st_live_chars > last_live_chars
                            || st_thought_raw_chars > last_thought_raw_chars;
                        let gen_started_now = !prev_st_gen && st_gen;
                        prev_st_gen = st_gen;

                        if content_progress_now {
                            if st_body != last_progress_body {
                                last_progress_body.clear();
                                last_progress_body.push_str(st_body);
                            }
                            if st_thoughts != last_progress_thoughts {
                                last_progress_thoughts.clear();
                                last_progress_thoughts.push_str(st_thoughts);
                            }
                            last_live_chars = last_live_chars.max(st_live_chars);
                            last_thought_raw_chars = last_thought_raw_chars.max(st_thought_raw_chars);
                            last_stream_bytes = last_stream_bytes.max(cur_stream_bytes);
                            last_progress_at = Instant::now();
                            idle_since = Instant::now();
                            saw_any_signal = true;
                            stream_failed_at = None;
                        } else if gen_started_now || (has_signal_now && !saw_any_signal) {
                            last_progress_at = Instant::now();
                            idle_since = Instant::now();
                            if has_signal_now {
                                saw_any_signal = true;
                            }
                        } else if has_signal_now {
                            saw_any_signal = true;
                        }

                        // True incremental streaming: emit stable appended reasoning & body deltas live,
                        // holding back mutable trailing markdown closing delimiters while generating.
                        if streaming_this_turn && query_verified {
                            if let Some(tx) = stream_tx {
                                if include_thoughts {
                                    let safe_thoughts = if st_gen {
                                        safe_streaming_prefix(st_thoughts)
                                    } else {
                                        st_thoughts
                                    };
                                    if let Some(td) =
                                        compute_stable_delta(&emitted_thoughts, safe_thoughts)
                                    {
                                        let _ = tx.send(CdpStreamEvent::ReasoningDelta(td.to_string()));
                                        emitted_thoughts.push_str(td);
                                    }
                                }
                                let safe_body = if st_gen {
                                    safe_streaming_prefix(st_body)
                                } else {
                                    st_body
                                };
                                if let Some(bd) = compute_stable_delta(&emitted_text, safe_body) {
                                    let _ = tx.send(CdpStreamEvent::TextDelta(bd.to_string()));
                                    emitted_text.push_str(bd);
                                }
                            }
                        }

                        // Hard timeout enforcement & fast network-stream failure detection.
                        if !st_complete {
                            empty_complete_since = None;
                            if !is_final_part && ack_hard_limit.is_some_and(|limit| turn_started.elapsed() >= limit) {
                                emit_diag(
                                    "step_err",
                                    json!({
                                        "slot": opts.slot,
                                        "req_id": &req_id,
                                        "parent_req_id": parent_req_id,
                                        "attempt": attempt,
                                        "model": &sel_model,
                                        "effort": &sel_effort,
                                        "delivery": *delivery_ref,
                                        "turn": turn,
                                        "total_turns": *total_turns_ref,
                                        "step": "ack_hard_timeout",
                                        "elapsed_ms": turn_started.elapsed().as_millis() as u64,
                                        "err": WEB_IDLE,
                                    }),
                                );
                                return Err(GwError::bad_gateway(WEB_IDLE));
                            }
                            if let Some(failed_at) = stream_failed_at {
                                let failed_limit = if st_gen {
                                    Duration::from_secs(15)
                                } else {
                                    Duration::from_secs(2)
                                };
                                if failed_at.elapsed() >= failed_limit {
                                    emit_diag(
                                        "step_err",
                                        json!({
                                            "slot": opts.slot,
                                            "req_id": &req_id,
                                            "parent_req_id": parent_req_id,
                                            "attempt": attempt,
                                            "model": &sel_model,
                                            "effort": &sel_effort,
                                            "delivery": *delivery_ref,
                                            "turn": turn,
                                            "total_turns": *total_turns_ref,
                                            "st_gen": st_gen,
                                            "step": "stream_loading_failed",
                                            "elapsed_ms": failed_at.elapsed().as_millis() as u64,
                                            "err": WEB_NETWORK,
                                        }),
                                    );
                                    return Err(GwError::bad_gateway(WEB_NETWORK));
                                }
                                if !st_gen {
                                    last_body = None;
                                    tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                                    continue;
                                }
                            }
                            if is_final_part || (query_verified && st_gen) {
                                if !saw_any_signal {
                                    if first_signal_limit
                                        .is_some_and(|lim| turn_started.elapsed() >= lim)
                                    {
                                        emit_diag(
                                            "step_err",
                                            json!({
                                                "slot": opts.slot,
                                                "req_id": &req_id,
                                                "parent_req_id": parent_req_id,
                                                "attempt": attempt,
                                                "model": &sel_model,
                                                "effort": &sel_effort,
                                                "delivery": *delivery_ref,
                                                "turn": turn,
                                                "total_turns": *total_turns_ref,
                                                "st_gen": st_gen,
                                                "query_verified": query_verified,
                                                "step": "first_signal_timeout",
                                                "elapsed_ms": turn_started.elapsed().as_millis() as u64,
                                                "err": WEB_IDLE,
                                            }),
                                        );
                                        return Err(GwError::bad_gateway(WEB_IDLE));
                                    }
                                } else if !is_task
                                    && stalled_progress_limit
                                        .is_some_and(|lim| last_progress_at.elapsed() >= lim)
                                {
                                    emit_diag(
                                        "step_err",
                                        json!({
                                            "slot": opts.slot,
                                            "req_id": &req_id,
                                            "parent_req_id": parent_req_id,
                                            "attempt": attempt,
                                            "model": &sel_model,
                                            "effort": &sel_effort,
                                            "delivery": *delivery_ref,
                                            "turn": turn,
                                            "total_turns": *total_turns_ref,
                                            "st_gen": st_gen,
                                            "query_verified": query_verified,
                                            "step": "stalled_progress_timeout",
                                            "elapsed_ms": last_progress_at.elapsed().as_millis() as u64,
                                            "err": WEB_IDLE,
                                        }),
                                    );
                                    return Err(GwError::bad_gateway(WEB_IDLE));
                                }
                            } else if !is_task && opts.idle_timeout_ms > 0
                                && idle_since.elapsed() >= Duration::from_millis(opts.idle_timeout_ms)
                            {
                                return Err(GwError::bad_gateway(WEB_IDLE));
                            }
                        }

                        if !query_verified || st_responses != turn + 1 || st_gen || !st_complete {
                            if !st_complete {
                                empty_complete_since = None;
                            }
                            last_body = None;
                            tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                            continue;
                        }

                        if st_body.len() > RESPONSE_BYTES {
                            return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                        }
                        if st_body.trim().is_empty() {
                            if is_final_part {
                                let since = *empty_complete_since.get_or_insert_with(Instant::now);
                                if since.elapsed() < Duration::from_secs(6) {
                                    last_body = None;
                                    tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                                    continue;
                                }
                            }
                            return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                        }
                        empty_complete_since = None;
                        observed_complete = Some((st_body.to_owned(), st_thoughts.to_owned()));
                        if last_body.as_deref() == Some(st_body) {
                            if is_regular {
                                state_args["needQuerySnapshot"] = json!(true);
                                let confirmed = verified_regular_state(&tab, opts, req, state_args, poll_eval_base).await?;
                                if regular_snapshot.as_ref().is_some_and(|(_, texts)| confirmed.get("queryTexts") != Some(texts)) {
                                    return Err(GwError::bad_gateway(PROMPT_MISMATCH));
                                }
                                if confirmed.get("path") != state.get("path")
                                    || confirmed.get("thread") != state.get("thread")
                                    || confirmed.get("queries") != state.get("queries")
                                    || confirmed.get("responses") != state.get("responses")
                                    || confirmed.get("queryMatches").and_then(Value::as_bool) != Some(true)
                                    || confirmed.get("complete").and_then(Value::as_bool) != Some(true)
                                    || confirmed.get("generating").and_then(Value::as_bool) != Some(false)
                                    || confirmed.get("body") != state.get("body")
                                    || confirmed.get("thoughts") != state.get("thoughts") {
                                    return Err(GwError::bad_gateway(UNSAFE_PAGE));
                                }
                            }
                            // Emit any remaining tail delta before completing.
                            if streaming_this_turn {
                                if let Some(tx) = stream_tx {
                                    if include_thoughts {
                                        if let Some(td) =
                                            compute_stable_delta(&emitted_thoughts, st_thoughts)
                                        {
                                            let _ =
                                                tx.send(CdpStreamEvent::ReasoningDelta(td.to_string()));
                                        }
                                    }
                                    if let Some(bd) = compute_stable_delta(&emitted_text, st_body) {
                                        let _ = tx.send(CdpStreamEvent::TextDelta(bd.to_string()));
                                    }
                                }
                            }
                            let thoughts_out = if include_thoughts && !st_thoughts.trim().is_empty() {
                                Some(st_thoughts.to_string())
                            } else {
                                None
                            };
                            break (st_body.to_string(), thoughts_out, st_thread);
                        }
                        last_body = Some(st_body.to_string());
                        tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                    };
                    Ok::<_, GwError>(response)
                }
                .await;

                let (final_body, final_thoughts, final_thread) = match turn_result {
                    Ok(response) => response,
                    Err(mut err) => {
                        let Some((thread, query_texts)) = regular_snapshot.as_ref() else { return Err(err); };
                        let expected = observed_complete.as_ref().map(|(body, thoughts)| (body.as_str(), thoughts.as_str()));
                        let mut recovered = None;
                        while regular_recoveries > 0 && regular_recovery_error(err.code) && Instant::now() < overall_deadline {
                            regular_recoveries -= 1;
                            let deadline = if regular_recoveries == 0 { overall_deadline } else {
                                overall_deadline.min(Instant::now() + Duration::from_millis(opts.startup_timeout_ms.min(opts.recovery_probe_timeout_ms)))
                            };
                            emit_diag("regular_recovery_start", json!({"req_id": &req_id, "turn": turn, "err": err.code, "remaining_recoveries": regular_recoveries}));
                            match reopen_regular_turn(&mut tab, opts, req, deadline, thread, &parts[..=turn], query_texts, expected).await {
                                Ok(result) => {
                                    emit_diag("regular_recovery_ok", json!({"req_id": &req_id, "turn": turn}));
                                    recovered = Some(result);
                                    break;
                                }
                                Err(next) => err = next,
                            }
                            if regular_recoveries > 0 && regular_recovery_error(err.code) {
                                let remaining = overall_deadline.saturating_duration_since(Instant::now());
                                let base = Duration::from_millis(opts.backoff_ms);
                                let pending_thread = tab.last_error_class().as_deref() == Some("thread_not_persisted");
                                let delay = if pending_thread {
                                    // Spread read-only attempts across the remaining budget when the
                                    // server has not saved the thread yet, leaving time for verification.
                                    let verification_budget = Duration::from_millis(opts.startup_timeout_ms.min(opts.recovery_probe_timeout_ms));
                                    (remaining.saturating_sub(verification_budget) / regular_recoveries as u32)
                                        .max(base).min(Duration::from_millis(opts.startup_timeout_ms / 2).max(base))
                                } else { base };
                                tokio::time::sleep(delay.min(remaining)).await;
                            }
                        }
                        recovered.ok_or(err)?
                    }
                };

                if let Some(ref ack) = part.acknowledgement {
                    if !matches_safe_ack(&final_body, ack) {
                        emit_diag(
                            "step_err",
                            json!({
                                "slot": opts.slot,
                                "req_id": &req_id,
                                "parent_req_id": parent_req_id,
                                "attempt": attempt,
                                "model": &sel_model,
                                "effort": &sel_effort,
                                "delivery": *delivery_ref,
                                "turn": turn,
                                "total_turns": *total_turns_ref,
                                "step": "ack_mismatch",
                                "elapsed_ms": req_started.elapsed().as_millis() as u64,
                                "err": FRAGMENT_UNACKNOWLEDGED,
                            }),
                        );
                        return Err(GwError::bad_gateway(FRAGMENT_UNACKNOWLEDGED));
                    }
                } else {
                    let session_id = if is_regular || is_session {
                        let thread = final_thread.as_deref().ok_or_else(|| GwError::bad_gateway(UNSAFE_PAGE))?;
                        let canonical = normalize_session_path(thread).map_err(|_| GwError::bad_gateway(UNSAFE_PAGE))?;
                        if is_session && raw_session_path.as_deref() != Some(canonical.as_str()) {
                            return Err(GwError::bad_gateway(UNSAFE_PAGE));
                        }
                        Some(canonical)
                    } else {
                        final_thread
                    };
                    return Ok(WorkerEnvelope {
                        model: sel_model,
                        effort: sel_effort,
                        response: final_body,
                        reasoning: final_thoughts,
                        session_id,
                    });
                }
            }
            Err(GwError::bad_gateway(INTERNAL_ERROR))
        };

        match tokio::time::timeout_at(
            tokio::time::Instant::from_std(overall_deadline),
            Box::pin(body_fut),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(GwError::timeout()),
        }
    };

    if is_regular && body_res.as_ref().is_err_and(|e| regular_recovery_error(e.code) || (!*submit_attempted && (is_retryable_tag(e.code) || e.code == SELECTION_MISMATCH))) {
        if let Some(error) = terminal_network_error(&tab).await {
            body_res = Err(error);
        }
    }

    cancel_guard.disarm();
    {
        let net = tab.session.network.lock().await;
        max_stream_bytes = max_stream_bytes.max(net.stream_bytes_received);
        if let Some(rpc) = net.stream_rpc {
            last_stream_rpc = Some(rpc);
        }
    }
    let mut err_class: Option<String> = None;
    match &body_res {
        Ok(env) => {
            let mut diag = json!({
                "slot": opts.slot,
                "req_id": &req_id,
                "parent_req_id": parent_req_id,
                "attempt": attempt,
                "model": &env.model,
                "effort": &env.effort,
                "mode": mode_label,
                "delivery": delivery,
                "total_turns": total_turns,
                "prompt_u16": prompt_u16,
                "resp_bytes": env.response.len(),
                "stream_bytes": max_stream_bytes,
                "thought_raw_chars": max_thought_raw_chars,
                "elapsed_ms": req_started.elapsed().as_millis() as u64,
            });
            if let Some(rpc) = last_stream_rpc {
                diag["stream_rpc"] = json!(rpc);
            }
            emit_diag("req_ok", diag);
        }
        Err(e) => {
            err_class = tab.last_error_class();
            let mut diag = json!({
                "slot": opts.slot,
                "req_id": &req_id,
                "parent_req_id": parent_req_id,
                "attempt": attempt,
                "model": &req.model,
                "effort": &req.effort,
                "mode": mode_label,
                "delivery": delivery,
                "prompt_u16": prompt_u16,
                "stream_bytes": max_stream_bytes,
                "thought_raw_chars": max_thought_raw_chars,
                "elapsed_ms": req_started.elapsed().as_millis() as u64,
                "err": e.code,
            });
            if let Some(rpc) = last_stream_rpc {
                diag["stream_rpc"] = json!(rpc);
            }
            if let Some(ref ec) = err_class {
                diag["error_class"] = json!(ec);
            }
            emit_diag("req_err", diag);
        }
    }

    if tab.pending_draft {
        tab.clear_draft().await;
        tab.pending_draft = false;
    }
    let close_res = tab.close_verified().await;
    if let Err(ref close_err) = close_res {
        emit_diag(
            "step_err",
            json!({
                "step": "close_tab_failed",
                "slot": opts.slot,
                "req_id": &req_id,
                "parent_req_id": parent_req_id,
                "attempt": attempt,
                "err": close_err.code,
            }),
        );
    }
    match (body_res, close_res) {
        (Ok(env), Ok(())) => Ok(env),
        (Err(e), Ok(())) => Err(e.with_detail(err_class)),
        (Err(e), Err(_)) if e.code == UNSAFE_UI => Err(e.with_detail(err_class)),
        (_, Err(close_err)) => Err(close_err),
    }
}

fn is_retryable_tag(code: &str) -> bool {
    matches!(
        code,
        "GW_WEB_GENERATION"
            | "GW_WEB_NETWORK"
            | "GW_WEB_BANNER"
            | "GW_WEB_ERROR"
            | "GW_WEB_IDLE"
            | "GW_BROWSER_UNAVAILABLE"
            | "GW_FRESH_CHAT_REQUIRED"
            | SELECTION_UNAVAILABLE
            | FRAGMENT_UNACKNOWLEDGED
            | RESPONSE_INCOMPLETE
    )
}

/// Execute a full CDP request with overall timeout, optional JSON check, and controlled chat retry
/// (NEVER replaying a submitted persistent turn or retrying once streaming deltas have been emitted).
pub async fn execute_cdp_request(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
) -> Result<WorkerEnvelope, GwError> {
    execute_cdp_request_with_budget(req, opts, warm_pool, stream_tx, Duration::from_secs(req.timeout_sec)).await
}

pub(crate) async fn execute_cdp_request_with_budget(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
    timeout: Duration,
) -> Result<WorkerEnvelope, GwError> {
    let is_task = req.mode.as_deref() == Some("task");
    let is_session = req.mode.as_deref() == Some("session");
    let is_regular = req.mode.as_deref() == Some("regular");
    let no_replay = is_task || is_session || is_regular;
    let expect_json = req.expect_json_object == Some(true);
    let overall_deadline = Instant::now() + timeout;
    let parent_req_id = random_hex_16();
    let max_retries = req.max_retries.unwrap_or(opts.max_retries).min(MAX_RETRIES);
    let prompt_u16 = utf16_len(&req.prompt);
    let is_heavy = req.effort == "high" && (req.model == "gemini-4-carbon" || prompt_u16 > 50_000);
    let min_remaining = Duration::from_millis(if opts.retry_min_remaining_ms > 0 {
        opts.retry_min_remaining_ms
    } else if is_heavy {
        30_000
    } else {
        45_000
    });

    let fut = async {
        // Track whether any incremental delta was forwarded; if so, do not silently retry mid-stream.
        let mut emitted_any = false;
        let mut force_chunk_for_next_attempt = false;
        let mut last_err: Option<GwError> = None;

        for attempt in 0..=max_retries {
            if attempt == 0 {
                if Instant::now() >= overall_deadline {
                    return Err(GwError::timeout());
                }
            } else {
                let remaining = overall_deadline.saturating_duration_since(Instant::now());
                if remaining < min_remaining {
                    return Err(last_err.unwrap_or_else(GwError::timeout));
                }
                wait_pace_admission(opts.pace_file.as_deref(), overall_deadline).await?;
                admit_rpm_window(&opts.rpm_window, overall_deadline).await?;
                let remaining_after = overall_deadline.saturating_duration_since(Instant::now());
                if remaining_after < min_remaining {
                    return Err(last_err.unwrap_or_else(GwError::timeout));
                }
            }

            let (inner_tx, mut inner_rx) = if stream_tx.is_some() && !expect_json && !is_regular {
                let (t, r) = mpsc::unbounded_channel();
                (Some(t), Some(r))
            } else {
                (None, None)
            };

            let attempt_opts;
            let eff_opts = if force_chunk_for_next_attempt {
                attempt_opts = CdpRunOptions {
                    upload_threshold_u16: 0,
                    ..opts.clone()
                };
                &attempt_opts
            } else {
                opts
            };

            let mut submit_attempted = false;
            let attempt_fut = Box::pin(run_cdp_attempt_until(
                req,
                eff_opts,
                warm_pool,
                inner_tx.as_ref(),
                overall_deadline,
                &parent_req_id,
                attempt,
                &mut submit_attempted,
            ));
            let outcome = if let (Some(outer), Some(mut rx)) = (stream_tx.as_ref(), inner_rx.take())
            {
                let outer_c = outer.clone();
                let forward = tokio::spawn(async move {
                    let mut saw = false;
                    while let Some(ev) = rx.recv().await {
                        saw = true;
                        let _ = outer_c.send(ev);
                    }
                    saw
                });
                let res = attempt_fut.await;
                drop(inner_tx);
                if let Ok(saw) = forward.await {
                    emitted_any = emitted_any || saw;
                }
                res
            } else {
                attempt_fut.await
            };

            match outcome {
                Ok(env) => {
                    if expect_json && !is_valid_json_object(&env.response) {
                        emit_diag(
                            "step_err",
                            json!({
                                "step": "expect_json_mismatch",
                                "slot": opts.slot,
                                "parent_req_id": &parent_req_id,
                                "attempt": attempt,
                                "resp_bytes": env.response.len(),
                            }),
                        );
                        let err = GwError::bad_gateway(RESPONSE_INCOMPLETE);
                        if no_replay || attempt >= max_retries {
                            return Err(err);
                        }
                        let remaining = overall_deadline.saturating_duration_since(Instant::now());
                        if remaining < min_remaining {
                            return Err(err);
                        }
                        last_err = Some(err);
                        let delay = (opts.backoff_ms << attempt.min(4)).min(16_000);
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay).min(remaining)).await;
                        }
                        continue;
                    }
                    if let Some(ref outer) = stream_tx {
                        let _ = outer.send(CdpStreamEvent::Complete(env.clone()));
                    }
                    return Ok(env);
                }
                Err(err) => {
                    let safe_regular_restart = is_regular && !submit_attempted;
                    // A stale picker is safe to retry only before the first send, even for temporary chats.
                    let retryable = is_retryable_tag(err.code)
                        || (!submit_attempted && err.code == SELECTION_MISMATCH)
                        || (safe_regular_restart && err.code == TIMEOUT);
                    if (no_replay && !safe_regular_restart) || emitted_any || !retryable || attempt >= max_retries {
                        return Err(err);
                    }
                    let remaining = overall_deadline.saturating_duration_since(Instant::now());
                    if remaining < min_remaining {
                        return Err(err);
                    }
                    if err.code == WEB_GENERATION
                        && opts.upload_threshold_u16 > 0
                        && prompt_u16 > opts.upload_threshold_u16
                        && upload_fallback_on_gen_err()
                    {
                        force_chunk_for_next_attempt = true;
                    }
                    let is_gen_err = err.code == WEB_GENERATION;
                    last_err = Some(err);
                    let base = if is_gen_err && opts.backoff_ms >= 1000 {
                        8_000
                    } else {
                        opts.backoff_ms
                    };
                    let delay = (base << attempt.min(3)).min(30_000);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay).min(remaining)).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| GwError::bad_gateway(WEB_GENERATION)))
    };

    // Give run_cdp_attempt_until enough grace beyond `timeout` to flush `close_verified()` cleanly.
    tokio::time::timeout(
        timeout + Duration::from_millis(opts.close_timeout_ms) + Duration::from_secs(3),
        Box::pin(fut),
    )
    .await
    .map_err(|_| GwError::timeout())?
}

/// Probe live UI selectors and available models on the authenticated Gemini Web account.
pub async fn probe_account_capabilities(
    cdp_url: &str,
    slot: usize,
    selectors_path: Option<&std::path::Path>,
) -> Result<AccountProbe, GwError> {
    let selectors = load_selectors(selectors_path)?;
    let opts = CdpRunOptions::default_for(cdp_url.to_string(), slot, selectors);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut tab = ManagedTab::open(&opts, &opts.gemini_url, deadline).await?;

    let res = async {
        // Wait briefly for initial page load / mode button.
        let mut last = Value::Null;
        let mut settled_after_complete = 0usize;
        let mut vp_fixed = false;
        for _ in 0..30 {
            if let Some(error) = terminal_network_error(&tab).await {
                return Err(error);
            }
            if let Ok(v) = tab.call("probe-ui", json!({}), Duration::from_secs(4)).await {
                if !vp_fixed {
                    if let Some((w, _h, dpr, _mobile)) = viewport_needs_fix(&v) {
                        vp_fixed = true;
                        let comp = if dpr > 1.05 { dpr } else { (1280.0 / (w.max(320) as f64)).max(1.0) };
                        tab.enforce_desktop_viewport(comp).await;
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        continue;
                    }
                }
                let composer_ready = v["hasModeButton"] == true && v["hasEditor"] == true;
                let authed = v.get("authenticated").and_then(Value::as_bool).unwrap_or(false);
                let has_avatar = v.get("hasAccountAvatar").and_then(Value::as_bool);
                let ready_complete = v
                    .get("readyComplete")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                last = v;
                if !authed {
                    break;
                }
                if ready_complete {
                    if (has_avatar == Some(true) || has_avatar.is_none()) && composer_ready {
                        break;
                    }
                    // Allow SPA top-bar hydration (~1.5s) after document.readyState==='complete'
                    // before concluding no signed-in Google Account avatar will render.
                    settled_after_complete += 1;
                    // A signed-in avatar can appear several seconds before the model menu.
                    if has_avatar != Some(true) && settled_after_complete >= 5 {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        if let Some(error) = terminal_network_error(&tab).await {
            return Err(error);
        }
        let mut available_models = Vec::new();
        if last.get("hasModeButton").and_then(Value::as_bool) == Some(true)
            && last.get("authenticated").and_then(Value::as_bool) == Some(true)
        {
            // Initialize `document[requestDocument]` scope via `ready` before `open-menu`/`menu`.
            let _ = tab.call("ready", json!({}), Duration::from_secs(4)).await;
            if tab
                .call("open-menu", json!({}), Duration::from_secs(3))
                .await
                .is_ok()
            {
                tokio::time::sleep(Duration::from_millis(350)).await;
                if let Ok(m) = tab.call("menu", json!({}), Duration::from_secs(3)).await {
                    if let Some(arr) = m.get("models").and_then(Value::as_array) {
                        for row in arr {
                            if let Some(name) = row
                                .as_array()
                                .and_then(|a| a.first())
                                .and_then(Value::as_str)
                            {
                                if name.starts_with("gemini-4-") {
                                    available_models.push(name.to_string());
                                }
                            }
                        }
                    }
                }
                let _ = tab.escape().await;
            }
        }
        let raw_authed = last
            .get("authenticated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let has_avatar = last.get("hasAccountAvatar").and_then(Value::as_bool);
        // Unsigned-in guest Gemini renders an editor and an "Auto" button with neither a
        // Google Account avatar nor authenticated gemini-4-* models; never treat that as logged in.
        let authenticated = raw_authed && !(has_avatar == Some(false) && available_models.is_empty());
        Ok(AccountProbe {
            authenticated,
            has_mode_button: last.get("hasModeButton").and_then(Value::as_bool).unwrap_or(false),
            has_editor: last.get("hasEditor").and_then(Value::as_bool).unwrap_or(false),
            has_temporary_toggle: last
                .get("hasTemporaryToggle")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            has_task_picker: last.get("hasTaskPicker").and_then(Value::as_bool).unwrap_or(false),
            mode_button_text: last
                .get("modeButtonText")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            available_models,
        })
    }
    .await;

    let _ = tab.close_verified().await;
    res
}

/// Drop-in stdio one-shot worker mode (`gwm worker`) compatible with `worker.mjs` & `run-next.sh`.
/// Reads a single JSON line from stdin, cancels cleanly on stdin EOF / SIGINT / SIGTERM,
/// writes verified JSON envelope to stdout or single lowercase worker error tag to stderr.
pub async fn run_worker_stdio(cdp_url: String, slot: usize) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    let selectors = load_selectors(None).map_err(|_| "internal_error".to_string())?;
    // Read the single request JSON line directly via blocking libc::read on fd 0
    // (avoids spawning a tokio::io::stdin BlockingPool thread that hangs Runtime::drop).
    let max_frame = crate::protocol::REQUEST_BYTES;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 8192];
    let line_bytes = loop {
        let n = unsafe {
            libc::read(
                libc::STDIN_FILENO,
                chunk.as_mut_ptr() as *mut libc::c_void,
                chunk.len(),
            )
        };
        if n < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("cancelled".to_string());
        }
        let n = n as usize;
        if n == 0 {
            return Err("invalid_request".to_string());
        }
        if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
            if pos + 1 != n {
                return Err("invalid_request".to_string());
            }
            buf.extend_from_slice(&chunk[..pos]);
            if buf.len() > max_frame {
                return Err("invalid_request".to_string());
            }
            break buf;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > max_frame {
            return Err("invalid_request".to_string());
        }
    };

    let parsed = crate::protocol::parse_strict_json(&line_bytes)
        .map_err(|_| "invalid_request".to_string())?;
    let obj = parsed
        .as_object()
        .ok_or_else(|| "invalid_request".to_string())?;
    crate::protocol::check_allowed_fields(
        obj,
        &[
            "prompt",
            "model",
            "effort",
            "timeout_sec",
            "mode",
            "expect_json_object",
            "include_thoughts",
            "session_id",
            "first_signal_timeout_sec",
            "stalled_progress_timeout_sec",
            "max_retries",
        ],
    )
    .map_err(|_| "invalid_request".to_string())?;

    let prompt = obj
        .get("prompt")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_request".to_string())?
        .to_string();
    let model = obj
        .get("model")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_request".to_string())?;
    let effort = obj
        .get("effort")
        .and_then(Value::as_str)
        .ok_or_else(|| "invalid_request".to_string())?;
    let timeout_sec = obj
        .get("timeout_sec")
        .and_then(Value::as_u64)
        .ok_or_else(|| "invalid_request".to_string())?;
    let mode = match obj.get("mode") {
        None => "chat",
        Some(Value::String(s)) => s.as_str(),
        _ => return Err("invalid_request".to_string()),
    };
    let expect_json = match obj.get("expect_json_object") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        _ => return Err("invalid_request".to_string()),
    };
    let include_thoughts = match obj.get("include_thoughts") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        _ => return Err("invalid_request".to_string()),
    };
    let session_id = match obj.get("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            Some(normalize_session_path(s).map_err(|_| "invalid_request".to_string())?)
        }
        _ => return Err("invalid_request".to_string()),
    };
    let first_signal_timeout_sec = match obj.get("first_signal_timeout_sec") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v <= MAX_TIMEOUT => Some(v),
            _ => return Err("invalid_request".to_string()),
        },
        _ => return Err("invalid_request".to_string()),
    };
    let stalled_progress_timeout_sec = match obj.get("stalled_progress_timeout_sec") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) if v <= MAX_TIMEOUT => Some(v),
            _ => return Err("invalid_request".to_string()),
        },
        _ => return Err("invalid_request".to_string()),
    };
    let max_retries = match obj.get("max_retries") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => match n.as_u64() {
            Some(v) => Some(usize::try_from(v).unwrap_or(MAX_RETRIES).min(MAX_RETRIES)),
            None => return Err("invalid_request".to_string()),
        },
        _ => return Err("invalid_request".to_string()),
    };
    if (mode == "session") != session_id.is_some() {
        return Err("invalid_request".to_string());
    }

    let mut worker_req = crate::protocol::validate_worker_request(
        prompt,
        model,
        effort,
        mode,
        timeout_sec,
        expect_json.unwrap_or(false),
    )
    .map_err(|_| "invalid_request".to_string())?;
    worker_req.expect_json_object = expect_json;
    if include_thoughts {
        worker_req.include_thoughts = Some(true);
    }
    worker_req.session_id = session_id;
    worker_req.first_signal_timeout_sec = first_signal_timeout_sec;
    worker_req.stalled_progress_timeout_sec = stalled_progress_timeout_sec;
    worker_req.max_retries = max_retries;

    let opts = CdpRunOptions::default_for(cdp_url, slot, selectors);

    // Watch stdin for EOF (bridge cancellation signal) via a non-blocking poll thread
    // (NOT tokio::io::stdin() BlockingPool read, which would deadlock Runtime::drop while caller holds stdin open).
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let stop_eof = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (eof_tx, eof_rx) = oneshot::channel::<&'static str>();
    let stop_eof_c = Arc::clone(&stop_eof);
    std::thread::spawn(move || {
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN | libc::POLLHUP | libc::POLLERR,
            revents: 0,
        };
        let mut sink = [0u8; 64];
        while !stop_eof_c.load(std::sync::atomic::Ordering::Relaxed) {
            let rc = unsafe { libc::poll(&mut pfd, 1, 100) };
            if rc > 0 {
                if (pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) != 0
                    && (pfd.revents & libc::POLLIN) == 0
                {
                    let _ = eof_tx.send("cancelled");
                    return;
                }
                if (pfd.revents & libc::POLLIN) != 0 {
                    let n = unsafe {
                        libc::read(
                            libc::STDIN_FILENO,
                            sink.as_mut_ptr() as *mut libc::c_void,
                            sink.len(),
                        )
                    };
                    if n <= 0 {
                        let _ = eof_tx.send("cancelled");
                    } else {
                        let _ = eof_tx.send("invalid_request");
                    }
                    return;
                }
            }
        }
    });

    let (cleanup_tx, mut cleanup_rx) = mpsc::unbounded_channel();
    let outcome = tokio::select! {
        res = WORKER_CLEANUPS.scope(cleanup_tx, execute_cdp_request(&worker_req, &opts, None, None)) =>
            res.map_err(|e| gw_tag_to_worker_label(e.code).to_string()),
        Ok(label) = eof_rx => Err(label.to_string()),
        _ = tokio::signal::ctrl_c() => Err("cancelled".to_string()),
        _ = async {
            if let Some(ref mut s) = sigterm {
                s.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => Err("cancelled".to_string()),
    };
    stop_eof.store(true, std::sync::atomic::Ordering::Relaxed);
    while let Some(job) = cleanup_rx.recv().await {
        if !matches!(job.await, Ok(Ok(()))) {
            return Err("cleanup_failed".to_owned());
        }
    }
    let outcome = outcome?;

    let mut out = serde_json::to_vec(&outcome.to_json_value())
        .map_err(|_| "internal_error".to_string())?;
    out.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout
        .write_all(&out)
        .await
        .and_then(|_| Ok(()))
        .map_err(|_| "cancelled".to_string())?;
    let _ = stdout.flush().await;
    Ok(())
}

pub fn gw_tag_to_worker_label(tag: &str) -> &'static str {
    if tag == INVALID_REQUEST {
        return "invalid_request";
    }
    if tag == TIMEOUT {
        return "timeout";
    }
    if tag == CANCELLED {
        return "cancelled";
    }
    if tag == "GW_TASK_PERMISSION" {
        return "task_permission";
    }
    for (raw, gw) in crate::protocol::WORKER_TAGS {
        if gw == tag {
            return raw;
        }
    }
    "internal_error"
}
