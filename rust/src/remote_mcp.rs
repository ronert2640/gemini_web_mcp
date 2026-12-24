//! Opt-in hardened remote HTTP MCP server (`gwm remote-mcp`) designed for Tailscale Funnel / reverse proxy.
//!
//! Security layers (inspired by zero-trust stealth remote MCP):
//! 1. 192-bit stealth path prefix (`/<48-hex>/mcp`): unmatched paths return empty 404 (no Server header).
//! 2. Stateless HMAC-SHA256 TTL-scoped tokens (`gwm1.<b64url_payload>.<b64url_sig>`) with `exp`, `scope`, `jti`,
//!    optional `cidr` binding, and in-memory revocation list (`revoke <jti>`).
//! 3. Sliding-window IP Fail2Ban (5 failures in 5m -> 15m ban).
//! 4. Strict browser `Origin` rejection (`403`) to prevent CSRF/DNS rebinding.
//! 5. Idle auto-shutdown watchdog (`--idle-timeout`).
//! 6. Zero local shell execution (`EXECUTABLE = false`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use bytes::Bytes;
use hmac::{Hmac, Mac};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::config::{default_request_timeout, is_loopback_host, parse_tool_timeout};
use crate::protocol::{
    check_allowed_fields, parse_strict_json, random_hex_16, random_hex_8, sha256_hex,
    validate_worker_request, GwError, INVALID_REQUEST, MCP_VERSION, MCP_VERSIONS, PROTOCOL_ERROR,
    REQUEST_BYTES, MAX_TIMEOUT,
};
use crate::routing::route_model;
use crate::slots::WorkerBackend;

type HmacSha256 = Hmac<Sha256>;
type RespBody = BoxBody<Bytes, Infallible>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScopedTokenClaims {
    pub jti: String,
    pub exp: u64,
    pub scope: String, // "full" | "readonly"
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Generate a 192-bit (48 lowercase hex char) stealth path secret.
pub fn generate_stealth_secret() -> String {
    let mut raw = [0u8; 24];
    getrandom::getrandom(&mut raw).expect("OS CSPRNG unavailable");
    hex::encode(raw)
}

/// Mint a stateless HMAC-SHA256 TTL-scoped token `gwm1.<payload_b64>.<sig_b64>`.
pub fn mint_scoped_token(
    master_secret: &str,
    ttl_sec: u64,
    scope: &str,
    bind_ip: Option<String>,
) -> Result<(String, ScopedTokenClaims), GwError> {
    if master_secret.len() < 32 || ttl_sec == 0 || ttl_sec > 86_400 {
        return Err(GwError::bad_request());
    }
    if !matches!(scope, "full" | "readonly") {
        return Err(GwError::bad_request());
    }
    let claims = ScopedTokenClaims {
        jti: format!("{}{}", random_hex_8(), random_hex_8()),
        exp: unix_now().saturating_add(ttl_sec),
        scope: scope.to_string(),
        ip: bind_ip,
    };
    let payload_bytes = serde_json::to_vec(&claims).map_err(|_| GwError::bad_request())?;
    let payload_b64 = URL_SAFE_NO_PAD.encode(&payload_bytes);
    let mut mac =
        HmacSha256::new_from_slice(master_secret.as_bytes()).map_err(|_| GwError::bad_request())?;
    mac.update(b"gwm1.");
    mac.update(payload_b64.as_bytes());
    let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok((format!("gwm1.{payload_b64}.{sig_b64}"), claims))
}

/// Verify a `gwm1.<payload_b64>.<sig_b64>` scoped token in constant time.
pub fn verify_scoped_token(
    master_secret: &str,
    token: &str,
    peer_ip: Option<IpAddr>,
    revoked: &HashSet<String>,
) -> Result<ScopedTokenClaims, GwError> {
    let rest = token.strip_prefix("gwm1.").ok_or_else(GwError::unauthorized)?;
    let (payload_b64, sig_b64) = rest.split_once('.').ok_or_else(GwError::unauthorized)?;
    let provided_sig = URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| GwError::unauthorized())?;
    let mut mac = HmacSha256::new_from_slice(master_secret.as_bytes())
        .map_err(|_| GwError::unauthorized())?;
    mac.update(b"gwm1.");
    mac.update(payload_b64.as_bytes());
    let expected_sig = mac.finalize().into_bytes();
    let eq: bool = provided_sig.as_slice().ct_eq(expected_sig.as_slice()).into();
    if !eq {
        return Err(GwError::unauthorized());
    }
    let payload_bytes = URL_SAFE_NO_PAD
        .decode(payload_b64)
        .map_err(|_| GwError::unauthorized())?;
    let claims: ScopedTokenClaims =
        serde_json::from_slice(&payload_bytes).map_err(|_| GwError::unauthorized())?;
    if unix_now() > claims.exp
        || revoked.contains(&claims.jti)
        || !matches!(claims.scope.as_str(), "full" | "readonly")
    {
        return Err(GwError::unauthorized());
    }
    if let Some(ref bound) = claims.ip {
        let bound_ip: IpAddr = bound.parse().map_err(|_| GwError::unauthorized())?;
        if peer_ip != Some(bound_ip) {
            return Err(GwError::unauthorized());
        }
    }
    Ok(claims)
}

pub struct Fail2BanState {
    failures: HashMap<IpAddr, VecDeque<Instant>>,
    banned_until: HashMap<IpAddr, Instant>,
}

impl Fail2BanState {
    pub fn new() -> Self {
        Self {
            failures: HashMap::new(),
            banned_until: HashMap::new(),
        }
    }

    pub fn is_banned(&mut self, ip: IpAddr) -> bool {
        let now = Instant::now();
        if let Some(&until) = self.banned_until.get(&ip) {
            if now < until {
                return true;
            }
            self.banned_until.remove(&ip);
        }
        false
    }

    pub fn record_failure(&mut self, ip: IpAddr) {
        const MAX_TRACKED_IPS: usize = 4096;
        let now = Instant::now();
        let window = Duration::from_secs(300);
        if self.failures.len() >= MAX_TRACKED_IPS && !self.failures.contains_key(&ip) {
            self.failures.retain(|_, q| {
                q.back()
                    .map(|&t| now.duration_since(t) <= window)
                    .unwrap_or(false)
            });
            if self.failures.len() >= MAX_TRACKED_IPS {
                if let Some(evict) = self.failures.keys().next().copied() {
                    self.failures.remove(&evict);
                }
            }
        }
        let q = self.failures.entry(ip).or_default();
        while let Some(&front) = q.front() {
            if now.duration_since(front) > window {
                q.pop_front();
            } else {
                break;
            }
        }
        q.push_back(now);
        if q.len() >= 5 {
            if self.banned_until.len() >= MAX_TRACKED_IPS && !self.banned_until.contains_key(&ip) {
                self.banned_until.retain(|_, &mut until| now < until);
                if self.banned_until.len() >= MAX_TRACKED_IPS {
                    if let Some(evict) = self.banned_until.keys().next().copied() {
                        self.banned_until.remove(&evict);
                    }
                }
            }
            self.banned_until
                .insert(ip, now + Duration::from_secs(900));
            q.clear();
        }
    }
}

pub struct RemoteMcpConfig {
    pub host: String,
    pub port: u16,
    pub stealth_secret: String,
    pub master_secret: String,
    pub idle_timeout_min: u64,
    pub allow_query_token: bool,
    pub max_timeout_sec: u64,
}

struct RemoteState {
    backend: WorkerBackend,
    cfg: RemoteMcpConfig,
    revoked: Mutex<HashSet<String>>,
    f2b: Mutex<Fail2BanState>,
    activity: StdMutex<RemoteActivity>,
}

struct RemoteActivity {
    last_activity: Instant,
    active_calls: usize,
    shutting_down: bool,
}

impl RemoteActivity {
    fn should_shutdown(&mut self, limit: Duration) -> bool {
        if self.active_calls == 0 && self.last_activity.elapsed() >= limit {
            self.shutting_down = true;
        }
        self.shutting_down
    }
}

struct ActiveRemoteCall<'a>(&'a StdMutex<RemoteActivity>);

impl<'a> ActiveRemoteCall<'a> {
    fn begin(activity: &'a StdMutex<RemoteActivity>) -> Option<Self> {
        let mut state = activity.lock().unwrap_or_else(|err| err.into_inner());
        if state.shutting_down { return None; }
        state.active_calls += 1;
        state.last_activity = Instant::now();
        Some(Self(activity))
    }
}

impl Drop for ActiveRemoteCall<'_> {
    fn drop(&mut self) {
        let mut state = self.0.lock().unwrap_or_else(|err| err.into_inner());
        state.active_calls -= 1;
        state.last_activity = Instant::now();
    }
}

fn empty_404() -> Response<RespBody> {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Full::new(Bytes::new()).boxed())
        .unwrap()
}

fn json_resp(status: StatusCode, val: &Value) -> Response<RespBody> {
    let bytes = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(bytes)).boxed())
        .unwrap()
}

pub async fn serve_remote_mcp(backend: WorkerBackend, cfg: RemoteMcpConfig) -> Result<(), GwError> {
    if !is_loopback_host(&cfg.host) || cfg.stealth_secret.len() < 32 || cfg.master_secret.len() < 32
        || !(1..=MAX_TIMEOUT).contains(&cfg.max_timeout_sec)
    {
        return Err(GwError::bad_request());
    }
    let trimmed = cfg.host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let ip: IpAddr = if unbracketed.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
    } else {
        unbracketed.parse().map_err(|_| GwError::bad_request())?
    };
    match &backend {
        WorkerBackend::ExternalWorkers(_) => eprintln!("backend=ExternalWorkers"),
        WorkerBackend::LocalCdp(_) => eprintln!("backend=LocalCdp"),
    }
    let listener = TcpListener::bind(SocketAddr::new(ip, cfg.port))
        .await
        .map_err(|_| GwError::bad_gateway(crate::protocol::WORKER_FAILED))?;
    let local = listener
        .local_addr()
        .map_err(|_| GwError::bad_gateway(crate::protocol::WORKER_FAILED))?;

    let host_disp = match local.ip() {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    println!(
        "http://{}:{}/{}/mcp",
        host_disp,
        local.port(),
        cfg.stealth_secret
    );
    use std::io::Write;
    let _ = std::io::stdout().flush();

    let idle_dur = if cfg.idle_timeout_min > 0 {
        Some(Duration::from_secs(cfg.idle_timeout_min.saturating_mul(60)))
    } else {
        None
    };

    let state = Arc::new(RemoteState {
        backend,
        cfg,
        revoked: Mutex::new(HashSet::new()),
        f2b: Mutex::new(Fail2BanState::new()),
        activity: StdMutex::new(RemoteActivity { last_activity: Instant::now(), active_calls: 0, shutting_down: false }),
    });

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut idle_tick = tokio::time::interval(Duration::from_secs(15));

    loop {
        tokio::select! {
            accept = listener.accept() => {
                let Ok((stream, peer)) = accept else { continue };
                let st = state.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let st = st.clone();
                        async move { Ok::<_, Infallible>(handle_remote_req(st, req, peer.ip()).await) }
                    });
                    let _ = http1::Builder::new()
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(15))
                        .serve_connection(io, svc)
                        .await;
                });
            }
            _ = idle_tick.tick() => {
                if let Some(limit) = idle_dur {
                    if state.activity.lock().unwrap_or_else(|err| err.into_inner()).should_shutdown(limit) {
                        break;
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => break,
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => break,
        }
    }
    state.backend.drain_and_shutdown().await;
    Ok(())
}

async fn handle_remote_req(
    state: Arc<RemoteState>,
    req: Request<Incoming>,
    peer_ip: IpAddr,
) -> Response<RespBody> {
    // Always key Fail2Ban & IP binding on the verified TCP peer IP; never trust
    // attacker-spoofable leftmost X-Forwarded-For headers.
    let client_ip = peer_ip;

    if state.f2b.lock().await.is_banned(client_ip) {
        return empty_404();
    }

    // Check 192-bit stealth path prefix FIRST via fixed-length SHA-256 constant-time
    // compare so unmatched paths always return empty 404 (no 403/401 oracle).
    let expected_path = format!("/{}/mcp", state.cfg.stealth_secret);
    let actual_hash = sha256_hex(req.uri().path().as_bytes());
    let expected_hash = sha256_hex(expected_path.as_bytes());
    let path_eq: bool = actual_hash.as_bytes().ct_eq(expected_hash.as_bytes()).into();
    if !path_eq {
        state.f2b.lock().await.record_failure(client_ip);
        return empty_404();
    }

    // Reject browser Origin headers (CSRF / DNS rebinding defense).
    if req.headers().contains_key(http::header::ORIGIN) {
        state.f2b.lock().await.record_failure(client_ip);
        return json_resp(
            StatusCode::FORBIDDEN,
            &json!({"error": {"code": INVALID_REQUEST, "message": INVALID_REQUEST}}),
        );
    }

    // Authenticate via Bearer scoped token (or query `?token=gwm1...` ONLY if explicitly allowed).
    let mut candidate = req
        .headers()
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim)
        .map(String::from);

    if candidate.is_none() && state.cfg.allow_query_token {
        if let Some(q) = req.uri().query() {
            for pair in q.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k == "token" && v.starts_with("gwm1.") {
                        candidate = Some(v.to_string());
                        break;
                    }
                }
            }
        }
    }

    let Some(token) = candidate else {
        state.f2b.lock().await.record_failure(client_ip);
        return json_resp(
            StatusCode::UNAUTHORIZED,
            &json!({"error": {"code": "GW_UNAUTHORIZED", "message": "GW_UNAUTHORIZED"}}),
        );
    };

    let claims = {
        let revoked = state.revoked.lock().await;
        match verify_scoped_token(&state.cfg.master_secret, &token, Some(client_ip), &revoked) {
            Ok(c) => c,
            Err(_) => {
                drop(revoked);
                state.f2b.lock().await.record_failure(client_ip);
                return json_resp(
                    StatusCode::UNAUTHORIZED,
                    &json!({"error": {"code": "GW_UNAUTHORIZED", "message": "GW_UNAUTHORIZED"}}),
                );
            }
        }
    };

    state.activity.lock().unwrap_or_else(|err| err.into_inner()).last_activity = Instant::now();

    if req.method() != Method::POST {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Full::new(Bytes::new()).boxed())
            .unwrap();
    }

    let max_bytes = REQUEST_BYTES.min(512 * 1024);
    let body_bytes = match req.into_body().collect().await {
        Ok(b) => {
            let bytes = b.to_bytes();
            if bytes.len() > max_bytes {
                return json_resp(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({"error": {"code": "GW_LIMIT", "message": "GW_LIMIT"}}),
                );
            }
            bytes
        }
        Err(_) => {
            return json_resp(
                StatusCode::BAD_REQUEST,
                &json!({"error": {"code": INVALID_REQUEST, "message": INVALID_REQUEST}}),
            );
        }
    };

    let Ok(val) = parse_strict_json(&body_bytes) else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"error": {"code": INVALID_REQUEST, "message": INVALID_REQUEST}}),
        );
    };
    let Some(obj) = val.as_object() else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"error": {"code": INVALID_REQUEST, "message": INVALID_REQUEST}}),
        );
    };
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return json_resp(
            StatusCode::BAD_REQUEST,
            &json!({"error": {"code": INVALID_REQUEST, "message": INVALID_REQUEST}}),
        );
    };
    if !obj.contains_key("id") {
        return Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Full::new(Bytes::new()).boxed())
            .unwrap();
    }
    let id = obj["id"].clone();
    match method {
        "ping" => json_resp(StatusCode::OK, &json!({"jsonrpc":"2.0","id":id,"result":{}})),
        "initialize" => {
            let ver = obj
                .get("params")
                .and_then(|p| p.get("protocolVersion"))
                .and_then(Value::as_str)
                .filter(|v| MCP_VERSIONS.contains(v))
                .unwrap_or(MCP_VERSION);
            json_resp(
                StatusCode::OK,
                &json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": ver,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "gwm-remote-mcp", "version": env!("CARGO_PKG_VERSION")}
                    }
                }),
            )
        }
        "tools/list" => json_resp(
            StatusCode::OK,
            &json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": [{
                        "name": "gemini_ask",
                        "description": "Ask Gemini Web over hardened remote MCP.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "prompt": {"type": "string", "minLength": 1},
                                "model": {"type": "string"},
                                "effort": {"type": "string"},
                                "mode": {"type": "string"},
                                "timeout_sec": {"type": "integer", "minimum": 1, "maximum": state.cfg.max_timeout_sec, "default": default_request_timeout(state.cfg.max_timeout_sec)}
                            },
                            "required": ["prompt", "model"],
                            "additionalProperties": false
                        }
                    }]
                }
            }),
        ),
        "tools/call" => {
            if claims.scope != "full" {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32003,"message":"GW_UNAUTHORIZED"}}),
                );
            }
            let Some(params_obj) = obj.get("params").and_then(Value::as_object) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            if check_allowed_fields(params_obj, &["name", "arguments", "_meta"]).is_err()
                || params_obj.get("name").and_then(Value::as_str) != Some("gemini_ask")
            {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            }
            let Some(args) = params_obj.get("arguments").and_then(Value::as_object) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            if check_allowed_fields(args, &["prompt", "model", "effort", "mode", "timeout_sec"])
                .is_err()
            {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            }
            let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            let Some(raw_model) = args.get("model").and_then(Value::as_str) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            let Ok(budget) = parse_tool_timeout(args.get("timeout_sec"), default_request_timeout(state.cfg.max_timeout_sec), state.cfg.max_timeout_sec) else {
                return json_resp(StatusCode::OK, &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}));
            };
            if ["mode", "effort"].iter().any(|key| args.get(*key).is_some_and(|value| !value.is_string())) {
                return json_resp(StatusCode::OK, &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}));
            }
            let mode = args.get("mode").and_then(Value::as_str);
            let effort = args.get("effort").and_then(Value::as_str);
            let Ok(dec) = route_model(raw_model, mode, effort) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            let Ok(req) = validate_worker_request(
                prompt.to_string(),
                &dec.model,
                dec.effort,
                dec.mode,
                budget,
                false,
            ) else {
                return json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":INVALID_REQUEST}}),
                );
            };
            let Some(_active_call) = ActiveRemoteCall::begin(&state.activity) else {
                return json_resp(StatusCode::SERVICE_UNAVAILABLE, &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":crate::protocol::BUSY}}));
            };
            match state
                .backend
                .execute(&req, Duration::from_secs(budget), None)
                .await
            {
                Ok(env) => {
                    let text = serde_json::to_string(&env.to_json_value()).unwrap_or_default();
                    json_resp(
                        StatusCode::OK,
                        &json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":text}],"isError":false}}),
                    )
                }
                Err(err) => json_resp(
                    StatusCode::OK,
                    &json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":err.code}],"isError":true}}),
                ),
            }
        }
        _ => json_resp(
            StatusCode::OK,
            &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":PROTOCOL_ERROR}}),
        ),
    }
}

pub fn new_random_master_secret() -> String {
    format!("{}{}", random_hex_16(), random_hex_16())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_timeout_ignores_running_tools_and_restarts_after_completion() {
        let activity = StdMutex::new(RemoteActivity { last_activity: Instant::now(), active_calls: 0, shutting_down: false });
        let call = ActiveRemoteCall::begin(&activity).unwrap();
        let limit = Duration::from_secs(3600);
        {
            let mut state = activity.lock().unwrap();
            state.last_activity = Instant::now() - limit - Duration::from_secs(1);
            assert!(!state.should_shutdown(limit));
        }
        drop(call);
        let mut state = activity.lock().unwrap();
        assert_eq!(state.active_calls, 0);
        assert!(!state.should_shutdown(limit));
        state.last_activity = Instant::now() - limit - Duration::from_secs(1);
        assert!(state.should_shutdown(limit));
        drop(state);
        assert!(ActiveRemoteCall::begin(&activity).is_none());
    }
}
