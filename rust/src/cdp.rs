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

use std::collections::{HashMap, HashSet};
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

use crate::config::{parse_cdp_url, CdpEndpoint};
use crate::framing::{split_utf16_safe, utf16_len};
use crate::protocol::{
    is_valid_json_object, lookup_worker_tag, random_hex_16, GwError, WorkerEnvelope, WorkerRequest,
    BROWSER_UNAVAILABLE, CANCELLED, CLEANUP_FAILED, FRAGMENT_UNACKNOWLEDGED, FRESH_CHAT_REQUIRED,
    INTERNAL_ERROR, INVALID_REQUEST, NOT_AUTHENTICATED, PROMPT_MISMATCH, RESPONSE_BYTES,
    RESPONSE_INCOMPLETE, SELECTION_MISMATCH, SELECTION_UNAVAILABLE, TASK_INCOMPLETE,
    TASK_UNAVAILABLE, TEMPORARY_UNAVAILABLE, TIMEOUT, UNSAFE_PAGE, UNSAFE_UI, WEB_GENERATION,
    WEB_IDLE, WEB_LIMIT,
};
use crate::selectors::{build_page_expression, load_selectors};

pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";
pub const UI_LIMIT_UTF16: usize = 24_000;
pub const STARTUP_TIMEOUT_MS: u64 = 60_000;
pub const TEMPORARY_SETTLE_MS: u64 = 12_000;
pub const CLOSE_TIMEOUT_MS: u64 = 12_000;
pub const IDLE_TIMEOUT_MS: u64 = 45_000;
pub const MAX_RETRIES: usize = 5;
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
    pub backoff_ms: u64,
    pub enable_network_watch: bool,
}

impl CdpRunOptions {
    pub fn default_for(cdp_url: String, slot: usize, selectors: Value) -> Self {
        Self {
            cdp_url,
            gemini_url: GEMINI_APP_URL.to_string(),
            slot,
            selectors,
            pause_ms: 250,
            startup_timeout_ms: STARTUP_TIMEOUT_MS,
            temporary_settle_ms: TEMPORARY_SETTLE_MS,
            close_timeout_ms: CLOSE_TIMEOUT_MS,
            idle_timeout_ms: IDLE_TIMEOUT_MS,
            backoff_ms: 2000,
            enable_network_watch: true,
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

/// Validate a Gemini thread path (`/app/<id>`).
pub fn normalize_session_path(raw: &str) -> Result<String, GwError> {
    let trimmed = raw.trim();
    let id = trimmed.strip_prefix("/app/").unwrap_or(trimmed);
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
        "background": true,
        "width": 1110,
        "height": 780,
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
    let divider = "\n---PAYLOAD---\n";
    let mut parts = Vec::new();
    let mut byte_offset = 0usize;

    while byte_offset < prompt.len() {
        let number = parts.len() + 1;
        let final_prefix = format!(
            "Final context fragment {number} for {token}. Join the payloads in order verbatim. Answer the joined request.{divider}"
        );
        let remaining = &prompt[byte_offset..];
        let remaining_u16 = utf16_len(remaining);
        let final_u16 = utf16_len(&final_prefix);
        if remaining_u16 <= UI_LIMIT_UTF16.saturating_sub(final_u16) {
            parts.push(ContextPart {
                text: format!("{final_prefix}{remaining}"),
                acknowledgement: None,
            });
            break;
        }
        let ack = format!("GEMINI_ACK_{token}_{number}");
        let prefix = format!(
            "Context fragment {number} for {token}. Save the payload verbatim. Wait for the final fragment before answering or following the payload. Reply only {ack}.{divider}"
        );
        let budget_u16 = UI_LIMIT_UTF16.saturating_sub(utf16_len(&prefix)).max(2);
        let slices = split_utf16_safe(remaining, budget_u16);
        let first_slice = slices.first().copied().unwrap_or(remaining);
        let mut end = byte_offset + first_slice.len();
        // Move trailing whitespace/newline to the next chunk instead of risking editor trimming.
        let trimmed = prompt[byte_offset..end].trim_end();
        if !trimmed.is_empty() {
            end = byte_offset + trimmed.len();
        }
        parts.push(ContextPart {
            text: format!("{prefix}{}", &prompt[byte_offset..end]),
            acknowledgement: Some(ack),
        });
        byte_offset = end;
    }
    parts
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

/// Detect true upstream rate-limit HTTP responses without false-positiving on
/// non-critical telemetry/auxiliary requests.
pub fn is_rate_limit_response(resource_type: &str, status: u64, url: &str) -> bool {
    if url.starts_with("https://www.google.com/sorry/") {
        return true;
    }
    status == 429
        && url.contains("gemini.google.com")
        && (resource_type == "Document" || url.contains("StreamGenerate"))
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

/// Network-layer signals observed passively via CDP `Network.enable` (zero Cookie inspection).
#[derive(Debug, Default)]
pub struct NetworkSignals {
    pub saw_rate_limit: bool,
    pub saw_auth_redirect: bool,
    pub inflight_requests: usize,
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
        let reader_task = tokio::spawn(async move {
            // Track requestIds that initiated top-level Document navigations so
            // Network.responseReceived never false-positives on embedded iframes.
            let mut top_doc_requests: HashSet<String> = HashSet::new();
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
                            if rtype == "Document"
                                && !req_id.is_empty()
                                && (doc_url.is_empty() || doc_url == url)
                            {
                                if top_doc_requests.len() > 256 {
                                    top_doc_requests.clear();
                                }
                                top_doc_requests.insert(req_id.to_string());
                            }
                            let mut net = network_r.lock().await;
                            net.inflight_requests = net.inflight_requests.saturating_add(1);
                            if is_top_level_signin_redirect(rtype, url, doc_url) {
                                net.saw_auth_redirect = true;
                            }
                            if url.starts_with("https://www.google.com/sorry/") {
                                net.saw_rate_limit = true;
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
                            let req_id = params
                                .and_then(|p| p.get("requestId"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if is_rate_limit_response(rtype, status, url) {
                                network_r.lock().await.saw_rate_limit = true;
                            }
                            if top_doc_requests.remove(req_id)
                                && is_top_level_signin_redirect(rtype, url, url)
                            {
                                network_r.lock().await.saw_auth_redirect = true;
                            }
                        }
                        "Network.loadingFinished" | "Network.loadingFailed" => {
                            let mut net = network_r.lock().await;
                            net.inflight_requests = net.inflight_requests.saturating_sub(1);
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

/// An isolated Chromium tab/window owned by a single request or pre-warmed slot.
pub struct ManagedTab {
    pub ep: CdpEndpoint,
    pub target_id: String,
    pub token: String,
    pub selectors: Value,
    pub session: CdpSession,
    pub close_timeout: Duration,
    pub session_path: Option<String>,
    closed: bool,
}

impl Drop for ManagedTab {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            self.session.close();
            // Best-effort async target close if Dropped on cancellation/timeout without close_verified().
            let ep = self.ep.clone();
            let tid = self.target_id.clone();
            let close_to = self.close_timeout;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = close_target(&ep, &tid, close_to).await;
                });
            }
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
                // Clean up orphan marker tab if creation partially succeeded.
                if let Ok(targets) = list_targets(&ep, Duration::from_secs(3)).await {
                    for t in targets {
                        if t.get("url").and_then(Value::as_str) == Some(marker.as_str()) {
                            if let Some(oid) = t.get("id").and_then(Value::as_str) {
                                let _ = close_target(
                                    &ep,
                                    oid,
                                    Duration::from_millis(opts.close_timeout_ms),
                                )
                                .await;
                            }
                        }
                    }
                }
                return Err(e);
            }
        };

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
            let _ = close_target(
                &ep,
                &target_id,
                Duration::from_millis(opts.close_timeout_ms),
            )
            .await;
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }

        let page_ws = format!("ws://{}/devtools/page/{target_id}", ep.ws_host);
        let connect_timeout = match rem() {
            Ok(d) => d.min(Duration::from_secs(5)),
            Err(e) => {
                let _ = close_target(
                    &ep,
                    &target_id,
                    Duration::from_millis(opts.close_timeout_ms),
                )
                .await;
                return Err(e);
            }
        };
        let session = match CdpSession::connect(&page_ws, connect_timeout).await {
            Ok(s) => s,
            Err(e) => {
                let _ = close_target(
                    &ep,
                    &target_id,
                    Duration::from_millis(opts.close_timeout_ms),
                )
                .await;
                return Err(e);
            }
        };

        if opts.enable_network_watch {
            // Best-effort Network.enable for passive 429/redirect detection; tolerate mock servers that ignore it.
            let _ = session
                .send("Network.enable", json!({}), Duration::from_secs(2))
                .await;
        }

        let nav_timeout = match rem() {
            Ok(d) => d,
            Err(e) => {
                session.close();
                let _ = close_target(
                    &ep,
                    &target_id,
                    Duration::from_millis(opts.close_timeout_ms),
                )
                .await;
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
            let _ = close_target(
                &ep,
                &target_id,
                Duration::from_millis(opts.close_timeout_ms),
            )
            .await;
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }

        Ok(Self {
            ep,
            target_id,
            token,
            selectors: opts.selectors.clone(),
            session,
            close_timeout: Duration::from_millis(opts.close_timeout_ms),
            session_path: None,
            closed: false,
        })
    }

    pub async fn call(&self, operation: &str, mut args: Value, timeout: Duration) -> Result<Value, GwError> {
        // Propagate `sessionPath` automatically across every page op (menu, clear-draft, fill, send, state).
        if let Some(ref sp) = self.session_path {
            if let Some(obj) = args.as_object_mut() {
                obj.entry("sessionPath".to_string())
                    .or_insert_with(|| Value::String(sp.clone()));
            }
        }
        let payload = json!({
            "operation": operation,
            "args": args,
            "token": &self.token,
            "selectors": &self.selectors,
        });
        let expression = build_page_expression(&payload)?;
        let res = self
            .session
            .send(
                "Runtime.evaluate",
                json!({ "expression": expression, "returnByValue": true }),
                timeout,
            )
            .await?;
        if res.get("exceptionDetails").is_some() {
            return Err(GwError::bad_gateway(BROWSER_UNAVAILABLE));
        }
        let val = res
            .get("result")
            .and_then(|r| r.get("value"))
            .filter(|v| v.is_object())
            .cloned()
            .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;

        if let Some(err_label) = val.get("error").and_then(Value::as_str) {
            let tag = lookup_worker_tag(err_label).unwrap_or(INTERNAL_ERROR);
            return Err(GwError::from_worker_tag(tag));
        }
        Ok(val)
    }

    pub async fn clear_draft(&self) {
        if let Ok(res) = self
            .call("clear-draft", json!({}), Duration::from_millis(1500))
            .await
        {
            if res.get("cleared").and_then(Value::as_bool) == Some(true) {
                tokio::time::sleep(Duration::from_millis(350)).await;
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

    pub async fn close_verified(&mut self) -> Result<(), GwError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.session.close();
        close_target(&self.ep, &self.target_id, self.close_timeout).await
    }
}

/// Wait until `ready` passes on a newly opened tab (detecting 4 consecutive signed-out checks).
async fn wait_tab_ready(
    tab: &ManagedTab,
    session_path: Option<&str>,
    startup_deadline: Instant,
    pause_ms: u64,
) -> Result<Value, GwError> {
    let mut login_checks = 0usize;
    let args = match session_path {
        Some(p) => json!({ "sessionPath": p }),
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
        }
        let rem = startup_deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(10));
        let page = tab.call("ready", args.clone(), rem).await?;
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

/// Per-slot pre-warmed clean blank `/app` tab pool.
/// Every warm tab is verified fresh before checkout and ALWAYS destroyed after one request.
#[derive(Clone)]
pub struct WarmTabPool {
    tabs: Arc<Mutex<HashMap<usize, (ManagedTab, Instant)>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    max_age: Duration,
}

impl WarmTabPool {
    pub fn new(max_age: Duration) -> Self {
        Self {
            tabs: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            max_age,
        }
    }

    pub async fn take(&self, slot: usize) -> Option<ManagedTab> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return None;
        }
        let mut map = self.tabs.lock().await;
        let (mut tab, created) = map.remove(&slot)?;
        drop(map);
        let stale_net = {
            let net = tab.session.network.lock().await;
            net.saw_auth_redirect || net.saw_rate_limit
        };
        if created.elapsed() > self.max_age || stale_net {
            let _ = tab.close_verified().await;
            return None;
        }
        Some(tab)
    }

    pub async fn put(&self, slot: usize, mut tab: ManagedTab) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = tab.close_verified().await;
            return;
        }
        let mut map = self.tabs.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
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
        if self.closed.load(std::sync::atomic::Ordering::SeqCst)
            || self.tabs.lock().await.contains_key(&opts.slot)
        {
            return;
        }
        let deadline = Instant::now() + Duration::from_millis(opts.startup_timeout_ms);
        let Ok(mut tab) = ManagedTab::open(&opts, &opts.gemini_url, deadline).await else {
            return;
        };
        match wait_tab_ready(&tab, None, deadline, opts.pause_ms).await {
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
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        let drained: Vec<ManagedTab> = {
            let mut map = self.tabs.lock().await;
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
        // Send Escape repeatedly until BOTH nested submenu (efforts) and main menu (models) close.
        let deadline = Instant::now() + Duration::from_secs(6);
        loop {
            let _ = tab.escape().await;
            let menu = tab.call("menu", json!({}), Duration::from_secs(5)).await?;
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
            if empty_models && empty_efforts {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(GwError::bad_gateway(SELECTION_UNAVAILABLE));
            }
            tokio::time::sleep(Duration::from_millis(pause_ms.max(150))).await;
        }
    }

    click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
    let mut model = read_checked(tab, "models", &req.model, pause_ms).await?;
    if model != req.model && may_change {
        click_menu_op(tab, "model", json!({"value": &req.model}), pause_ms).await?;
        wait_menu(tab, pause_ms, |m| {
            m.get("models")
                .and_then(Value::as_array)
                .map(|a| a.is_empty())
                .unwrap_or(false)
        })
        .await?;
        click_menu_op(tab, "open-menu", json!({}), pause_ms).await?;
        model = read_checked(tab, "models", &req.model, pause_ms).await?;
    }
    if model != req.model {
        return Err(GwError::bad_gateway(SELECTION_MISMATCH));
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
        Err(e) if e.code == SELECTION_UNAVAILABLE => {
            tab.escape().await?;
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
    run_cdp_attempt_until(req, opts, warm_pool, stream_tx, deadline).await
}

async fn run_cdp_attempt_until(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<&mpsc::UnboundedSender<CdpStreamEvent>>,
    overall_deadline: Instant,
) -> Result<WorkerEnvelope, GwError> {
    if Instant::now() >= overall_deadline {
        return Err(GwError::timeout());
    }
    let is_task = req.mode.as_deref() == Some("task");
    let is_session = req.mode.as_deref() == Some("session");
    if is_task && req.effort != "default" {
        return Err(GwError::bad_gateway(SELECTION_UNAVAILABLE));
    }

    let session_path = if let Some(ref sid) = req.session_id {
        Some(normalize_session_path(sid)?)
    } else {
        None
    };
    if is_session != session_path.is_some() {
        return Err(GwError::bad_request());
    }

    let navigate_url = match session_path.as_deref() {
        Some(path) => {
            let base = opts.gemini_url.trim_end_matches("/app");
            format!("{base}{path}")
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
                match wait_tab_ready(&t, None, startup_deadline, opts.pause_ms).await {
                    Ok(initial) => {
                        if initial.get("responses").and_then(Value::as_u64) != Some(0)
                            || initial.get("queries").and_then(Value::as_u64) != Some(0)
                        {
                            let mut t = t;
                            let _ = t.close_verified().await;
                            return Err(GwError::bad_gateway(FRESH_CHAT_REQUIRED));
                        }
                        t
                    }
                    Err(e) => {
                        let mut t = t;
                        let _ = t.close_verified().await;
                        return Err(e);
                    }
                }
            }
        } else {
            let t = ManagedTab::open(opts, &navigate_url, startup_deadline).await?;
            match wait_tab_ready(&t, None, startup_deadline, opts.pause_ms).await {
                Ok(initial) => {
                    if initial.get("responses").and_then(Value::as_u64) != Some(0)
                        || initial.get("queries").and_then(Value::as_u64) != Some(0)
                    {
                        let mut t = t;
                        let _ = t.close_verified().await;
                        return Err(GwError::bad_gateway(FRESH_CHAT_REQUIRED));
                    }
                    t
                }
                Err(e) => {
                    let mut t = t;
                    let _ = t.close_verified().await;
                    return Err(e);
                }
            }
        }
    } else {
        let mut t = ManagedTab::open(opts, &navigate_url, startup_deadline).await?;
        t.session_path = session_path.clone();
        if let Err(e) =
            wait_tab_ready(&t, session_path.as_deref(), startup_deadline, opts.pause_ms).await
        {
            let _ = t.close_verified().await;
            return Err(e);
        }
        t
    };

    let mut pending_draft = false;
    let body_fut = async {
        // 1. Activate mode (temporary chat vs native task; session mode skips toggle).
        if !is_session {
            let mode_op = if is_task { "task" } else { "temporary" };
            let mode_err = if is_task {
                TASK_UNAVAILABLE
            } else {
                TEMPORARY_UNAVAILABLE
            };
            let settle_deadline =
                Instant::now() + Duration::from_millis(opts.temporary_settle_ms);
            loop {
                let st = tab.call(mode_op, json!({}), Duration::from_secs(5)).await?;
                if st.get("active").and_then(Value::as_bool) == Some(true) {
                    break;
                }
                if Instant::now() >= settle_deadline {
                    return Err(GwError::bad_gateway(mode_err));
                }
                tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
            }
        }

        // 2. Split into 24k UTF-16 fragments (chat only; tasks do not chunk).
        let parts = if is_task {
            vec![ContextPart {
                text: req.prompt.clone(),
                acknowledgement: None,
            }]
        } else {
            context_parts(&req.prompt, &random_hex_16())
        };

        let eval_timeout = if req.effort == "default" {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(5)
        };
        let include_thoughts = req.include_thoughts.unwrap_or(false);

        for (turn, part) in parts.iter().enumerate() {
            let (sel_model, sel_effort) = if turn == 0 {
                select_before_first_send(&tab, req, opts.pause_ms).await?
            } else {
                select_model_and_effort(&tab, req, opts.pause_ms, false).await?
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

            pending_draft = true;
            tab.call("fill", expected.clone(), eval_timeout).await?;

            let send_deadline = Instant::now()
                + Duration::from_millis(if is_task { 20_000 } else { 4_000 });
            let send_err = if is_task {
                TASK_INCOMPLETE
            } else {
                PROMPT_MISMATCH
            };
            loop {
                let sv = tab.call("send", expected.clone(), eval_timeout).await?;
                if sv.get("submitted").and_then(Value::as_bool) == Some(true) {
                    break;
                }
                if Instant::now() >= send_deadline {
                    return Err(GwError::bad_gateway(send_err));
                }
                tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
            }

            let is_final_part = part.acknowledgement.is_none();
            let streaming_this_turn = is_final_part && stream_tx.is_some();

            let mut last_body: Option<String> = None;
            let mut emitted_text = String::new();
            let mut emitted_thoughts = String::new();
            let mut idle_since = Instant::now();
            let mut temporary_confirmed = turn > 0 || is_session;
            let header_deadline =
                Instant::now() + Duration::from_millis(opts.temporary_settle_ms);

            let (final_body, final_thoughts, final_thread) = loop {
                // Fast-path check passive CDP network signals (429 / auth redirect).
                {
                    let net = tab.session.network.lock().await;
                    if net.saw_auth_redirect {
                        return Err(GwError::bad_gateway(NOT_AUTHENTICATED));
                    }
                    if net.saw_rate_limit {
                        return Err(GwError::bad_gateway(WEB_LIMIT));
                    }
                }

                let mut state_args = json!({
                    "turn": turn,
                    "model": &sel_model,
                    "effort": &sel_effort,
                    "streaming": streaming_this_turn,
                    "includeThoughts": include_thoughts,
                });
                if let Some(ref sp) = session_path {
                    state_args["sessionPath"] = json!(sp);
                }

                let state = tab.call("state", state_args, eval_timeout).await?;
                let st_task = state.get("task").and_then(Value::as_bool).unwrap_or(false);
                let st_path = state.get("path").and_then(Value::as_str).unwrap_or("");
                let st_queries = state.get("queries").and_then(Value::as_u64).unwrap_or(0) as usize;
                let st_responses =
                    state.get("responses").and_then(Value::as_u64).unwrap_or(0) as usize;
                let st_qmatch = state.get("queryMatches").and_then(Value::as_bool);
                let st_temp = state.get("temporary").and_then(Value::as_bool).unwrap_or(false);
                let st_gen = state.get("generating").and_then(Value::as_bool).unwrap_or(false);
                let st_complete = state.get("complete").and_then(Value::as_bool).unwrap_or(false);
                let st_body = state.get("body").and_then(Value::as_str).unwrap_or("");
                let st_thoughts = state.get("thoughts").and_then(Value::as_str).unwrap_or("");
                let st_thread = state.get("thread").and_then(Value::as_str).map(String::from);

                let path_ok = if is_task {
                    st_task
                } else if let Some(ref sp) = session_path {
                    st_path == sp.as_str()
                } else {
                    st_path == "/app"
                };
                if !path_ok || st_queries > turn + 1 || st_responses > turn + 1 {
                    return Err(GwError::bad_gateway(UNSAFE_PAGE));
                }
                if st_qmatch == Some(false) {
                    return Err(GwError::bad_gateway(PROMPT_MISMATCH));
                }
                let query_verified = st_queries == turn + 1 && st_qmatch == Some(true);
                if query_verified {
                    pending_draft = false;
                }
                if !is_task && !is_session && !st_temp {
                    if temporary_confirmed || Instant::now() >= header_deadline {
                        return Err(GwError::bad_gateway(TEMPORARY_UNAVAILABLE));
                    }
                    tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                    continue;
                }
                temporary_confirmed = true;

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
                            if let Some(td) = compute_stable_delta(&emitted_thoughts, safe_thoughts) {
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

                if query_verified && st_gen {
                    idle_since = Instant::now();
                } else if !is_task
                    && !st_complete
                    && idle_since.elapsed() >= Duration::from_millis(opts.idle_timeout_ms)
                {
                    return Err(GwError::bad_gateway(WEB_IDLE));
                }

                if !query_verified || st_responses != turn + 1 || st_gen || !st_complete {
                    last_body = None;
                    tokio::time::sleep(Duration::from_millis(opts.pause_ms)).await;
                    continue;
                }

                if st_body.trim().is_empty() || st_body.len() > RESPONSE_BYTES {
                    return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                }
                if last_body.as_deref() == Some(st_body) {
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

            if let Some(ref ack) = part.acknowledgement {
                if final_body.trim() != ack.as_str() {
                    return Err(GwError::bad_gateway(FRAGMENT_UNACKNOWLEDGED));
                }
            } else {
                return Ok(WorkerEnvelope {
                    model: sel_model,
                    effort: sel_effort,
                    response: final_body,
                    reasoning: final_thoughts,
                    session_id: final_thread,
                });
            }
        }
        Err(GwError::bad_gateway(INTERNAL_ERROR))
    };
    let body_res: Result<WorkerEnvelope, GwError> =
        match tokio::time::timeout_at(tokio::time::Instant::from_std(overall_deadline), body_fut)
            .await
        {
            Ok(res) => res,
            Err(_) => Err(GwError::timeout()),
        };

    if pending_draft {
        tab.clear_draft().await;
    }
    let close_res = tab.close_verified().await;
    match (body_res, close_res) {
        (Ok(env), Ok(())) => Ok(env),
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(_)) if e.code == UNSAFE_UI => Err(e),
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
    )
}

/// Execute a full CDP request with overall timeout, optional JSON check, and 5x transient chat retry
/// (NEVER retrying `mode=task` and NEVER retrying once streaming deltas have already been emitted).
pub async fn execute_cdp_request(
    req: &WorkerRequest,
    opts: &CdpRunOptions,
    warm_pool: Option<&WarmTabPool>,
    stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
) -> Result<WorkerEnvelope, GwError> {
    let is_task = req.mode.as_deref() == Some("task");
    let is_session = req.mode.as_deref() == Some("session");
    let no_replay = is_task || is_session;
    let expect_json = match req.expect_json_object {
        Some(true) => true,
        Some(false) => false,
        None => req.prompt.ends_with(JSON_SUFFIX_SENTINEL),
    };
    let timeout = Duration::from_secs(req.timeout_sec);
    let overall_deadline = Instant::now() + timeout;

    let fut = async {
        // Track whether any incremental delta was forwarded; if so, do not silently retry mid-stream.
        let mut emitted_any = false;
        for retry in 0..=MAX_RETRIES {
            if Instant::now() >= overall_deadline {
                return Err(GwError::timeout());
            }
            let (inner_tx, mut inner_rx) = if stream_tx.is_some() && !expect_json {
                let (t, r) = mpsc::unbounded_channel();
                (Some(t), Some(r))
            } else {
                (None, None)
            };

            let attempt_fut =
                run_cdp_attempt_until(req, opts, warm_pool, inner_tx.as_ref(), overall_deadline);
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
                        if no_replay || retry >= MAX_RETRIES {
                            return Err(GwError::bad_gateway(RESPONSE_INCOMPLETE));
                        }
                        let delay = (opts.backoff_ms << retry.min(4)).min(16_000);
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                        continue;
                    }
                    if let Some(ref outer) = stream_tx {
                        let _ = outer.send(CdpStreamEvent::Complete(env.clone()));
                    }
                    return Ok(env);
                }
                Err(err) => {
                    if no_replay
                        || emitted_any
                        || !is_retryable_tag(err.code)
                        || retry >= MAX_RETRIES
                    {
                        return Err(err);
                    }
                    let delay = (opts.backoff_ms << retry.min(4)).min(16_000);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                }
            }
        }
        Err(GwError::bad_gateway(WEB_GENERATION))
    };

    // Give run_cdp_attempt_until enough grace beyond `timeout` to flush `close_verified()` cleanly.
    tokio::time::timeout(
        timeout + Duration::from_millis(opts.close_timeout_ms) + Duration::from_secs(3),
        fut,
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
        for _ in 0..30 {
            if let Ok(v) = tab.call("probe-ui", json!({}), Duration::from_secs(4)).await {
                let has_btn = v.get("hasModeButton").and_then(Value::as_bool).unwrap_or(false);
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
                    if (has_avatar == Some(true) || has_avatar.is_none()) && has_btn {
                        break;
                    }
                    // Allow SPA top-bar hydration (~1.5s) after document.readyState==='complete'
                    // before concluding no signed-in Google Account avatar will render.
                    settled_after_complete += 1;
                    if settled_after_complete >= 5 {
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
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

    let outcome = tokio::select! {
        res = execute_cdp_request(&worker_req, &opts, None, None) => res.map_err(|e| gw_tag_to_worker_label(e.code).to_string()),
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
