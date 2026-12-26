//! High-performance async Rust loopback HTTP/SSE gateway built on Tokio + Hyper 1.

use std::collections::HashSet;
use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::stream;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, HOST, ORIGIN};
use http::{Method, Request, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::{json, Map, Value};
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch, Notify, Semaphore};
use tokio::task::JoinSet;

use crate::cdp::CdpStreamEvent;
use crate::config::{default_request_timeout, parse_tool_timeout};
use crate::dedup::TaskDedupGuard;
use crate::framing::{frame_messages_with_identity, FramedPrompt, Message};
use crate::prompt_ref::{
    parse_prompt_ref, resolve_prompt_ref_parsed, validate_prompt_ref_dir, PROMPT_REF_PREFIX,
};
use crate::protocol::{
    check_allowed_fields, parse_strict_json, valid_maybe_text, valid_rpc_id, validate_token,
    validate_worker_request, GwError, WorkerEnvelope, WorkerRequest, EFFORTS, EXECUTABLE, INVALID_REQUEST, MODELS,
    LIMIT, MAX_TIMEOUT, MCP_VERSION, MCP_VERSIONS, PROMPT_BYTES, PROTOCOL_ERROR, REQUEST_BYTES,
    WORKER_FAILED,
};
use crate::routing::{advertised_models, route_model, RouteDecision};
use crate::slots::{LocalCdpPool, SlotPool, WorkerBackend};
use crate::sse::{
    encode_sse_blob, encode_sse_error, render_json_with_options, LiveSseEncoder, WireRoute,
};
use crate::tool_bridge::{build_tool_bridge_instruction, normalize_tools};

pub type RespBody = BoxBody<Bytes, Infallible>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Standard,
    Text,
    Raw,
}

#[derive(Debug, Clone)]
enum ParsedEndpoint {
    Healthz,
    Models,
    AnthropicCountTokens,
    Mcp,
    Inference {
        route: WireRoute,
        profile: Profile,
        path_model: Option<(String, bool)>,
    },
}

#[derive(Clone)]
pub struct GatewayConfig {
    pub workers: Vec<PathBuf>,
    pub cdp_url: Option<String>,
    pub slots: usize,
    pub warm_pool: bool,
    pub tool_bridge: bool,
    pub host: String,
    pub port: u16,
    pub timeout_sec: u64,
    pub token: String,
    pub pace_file: Option<PathBuf>,
    pub allow_prompt_ref: Option<PathBuf>,
    pub dedup_window_sec: u64,
}

pub struct GatewayState {
    pub backend: WorkerBackend,
    pub tool_bridge: bool,
    pub token: String,
    pub timeout_sec: u64,
    pub port: u16,
    pub capacity: Arc<Semaphore>,
    pub allow_prompt_ref: Option<PathBuf>,
    pub dedup: TaskDedupGuard,
    pub shutdown_tx: watch::Sender<bool>,
    pub active_streams: Arc<AtomicUsize>,
    pub streams_done: Arc<Notify>,
}

impl GatewayState {
    pub fn build(cfg: GatewayConfig, bound_port: u16) -> Result<Arc<Self>, GwError> {
        if !validate_token(&cfg.token) {
            return Err(GwError::bad_request());
        }
        if !(1..=MAX_TIMEOUT).contains(&cfg.timeout_sec) {
            return Err(GwError::bad_request());
        }
        if let Some(ref dir) = cfg.allow_prompt_ref {
            validate_prompt_ref_dir(dir)?;
        }
        let backend = if !cfg.workers.is_empty() {
            WorkerBackend::ExternalWorkers(SlotPool::new(cfg.workers, cfg.pace_file)?)
        } else if let Some(cdp_url) = cfg.cdp_url {
            WorkerBackend::LocalCdp(LocalCdpPool::new(
                cdp_url,
                cfg.slots.clamp(1, crate::protocol::MAX_WORKERS),
                cfg.pace_file,
                None,
                cfg.warm_pool,
            )?)
        } else {
            return Err(GwError::bad_request());
        };
        // Bound HTTP admission before buffering bodies. LocalCdpPool queues for actual
        // browser slots inside the worker deadline, including explicit MCP timeouts.
        let cap = backend.worker_count().max(8);
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Arc::new(Self {
            backend,
            tool_bridge: cfg.tool_bridge,
            token: cfg.token,
            timeout_sec: cfg.timeout_sec,
            port: bound_port,
            capacity: Arc::new(Semaphore::new(cap)),
            allow_prompt_ref: cfg.allow_prompt_ref,
            dedup: TaskDedupGuard::new(Duration::from_secs(cfg.dedup_window_sec)),
            shutdown_tx,
            active_streams: Arc::new(AtomicUsize::new(0)),
            streams_done: Arc::new(Notify::new()),
        }))
    }

    pub async fn drain_streams(&self) {
        loop {
            let notified = self.streams_done.notified();
            if self.active_streams.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    }
}

pub fn validate_loopback_host(host: &str) -> Result<IpAddr, GwError> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    let ip: IpAddr = unbracketed.parse().map_err(|_| GwError::bad_request())?;
    if !ip.is_loopback() {
        return Err(GwError::bad_request());
    }
    Ok(ip)
}

/// Bind the TCP listener, print `http://<host>:<port>\n` flushed to stdout, and serve until SIGINT/SIGTERM.
pub async fn serve(cfg: GatewayConfig) -> Result<(), GwError> {
    serve_with_config_dir(cfg, None).await
}

pub(crate) async fn serve_with_config_dir(cfg: GatewayConfig, token_dir: Option<PathBuf>) -> Result<(), GwError> {
    if !validate_token(&cfg.token) || !(1..=MAX_TIMEOUT).contains(&cfg.timeout_sec) {
        return Err(GwError::bad_request());
    }
    if let Some(ref dir) = cfg.allow_prompt_ref {
        validate_prompt_ref_dir(dir)?;
    }
    let ip = validate_loopback_host(&cfg.host)?;
    // Validate backend configuration before binding the socket.
    if !cfg.workers.is_empty() {
        let _ = crate::slots::validate_workers(&cfg.workers)?;
        eprintln!("backend=ExternalWorkers");
    } else if let Some(ref url) = cfg.cdp_url {
        let _ = crate::config::parse_cdp_url(url)?;
        eprintln!("backend=LocalCdp");
    } else {
        return Err(GwError::bad_request());
    }

    let listener = TcpListener::bind(SocketAddr::new(ip, cfg.port))
        .await
        .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    let local_addr = listener
        .local_addr()
        .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    let state = GatewayState::build(cfg, local_addr.port())?;

    let host_display = match local_addr.ip() {
        IpAddr::V4(v4) => format!("{v4}"),
        IpAddr::V6(v6) => format!("[{v6}]"),
    };
    println!("http://{host_display}:{}", local_addr.port());
    use std::io::Write;
    let _ = std::io::stdout().flush();

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut conn_tasks: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                let (stream, _peer) = match accept_res {
                    Ok(v) => v,
                    Err(_) => continue,
                };
                // Reap completed connection tasks so JoinSet stays bounded.
                while conn_tasks.try_join_next().is_some() {}
                let _ = stream.set_nodelay(true);
                let st = state.clone();
                let dir = token_dir.clone();
                conn_tasks.spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let st = st.clone();
                        let dir = dir.clone();
                        async move { Ok::<_, Infallible>(handle_request(st, req, dir).await) }
                    });
                    let _ = http1::Builder::new()
                        .keep_alive(true)
                        .timer(TokioTimer::new())
                        .header_read_timeout(Duration::from_secs(10))
                        .serve_connection(io, svc)
                        .await;
                });
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = async {
                if let Some(ref mut s) = sigterm {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                break;
            }
        }
    }

    // Graceful shutdown: stop accepting, cancel active connections, SSE streams, and dedup tasks,
    // then drain all background child reapers BEFORE dropping the Tokio runtime!
    drop(listener);
    let _ = state.shutdown_tx.send(true);
    state.dedup.cancel_all();
    conn_tasks.abort_all();
    while conn_tasks.join_next().await.is_some() {}
    state.drain_streams().await;
    state.backend.drain_and_shutdown().await;
    Ok(())
}

fn match_endpoint(path: &str) -> Option<ParsedEndpoint> {
    match path {
        "/healthz" | "/health" => return Some(ParsedEndpoint::Healthz),
        "/mcp" => return Some(ParsedEndpoint::Mcp),
        _ => {}
    }
    let (mut profile, path) = if let Some(rest) = path.strip_prefix("/raw") {
        (Profile::Raw, rest)
    } else if let Some(rest) = path.strip_prefix("/text") {
        (Profile::Text, rest)
    } else {
        (Profile::Standard, path)
    };
    let (route, path_model) = match path {
        "/v1/models" => return Some(ParsedEndpoint::Models),
        "/v1/messages/count_tokens" => return Some(ParsedEndpoint::AnthropicCountTokens),
        "/v1/chat/completions" => (WireRoute::Chat, None),
        "/v1/responses" => (WireRoute::Responses, None),
        "/v1/messages" => (WireRoute::Anthropic, None),
        _ => {
            if let Some(rest) = path.strip_prefix("/v1beta/models/") {
                let (model, method) = rest.split_once(':')?;
                if model.is_empty() || model.contains('/') {
                    return None;
                }
                let stream = match method {
                    "generateContent" => false,
                    "streamGenerateContent" => true,
                    _ => return None,
                };
                if profile == Profile::Standard {
                    profile = Profile::Text;
                }
                (WireRoute::Gemini, Some((model.to_owned(), stream)))
            } else if profile == Profile::Standard {
                (WireRoute::Vertex, Some((match_vertex_path(path)?, false)))
            } else {
                return None;
            }
        }
    };
    Some(ParsedEndpoint::Inference { route, profile, path_model })
}

fn match_vertex_path(path: &str) -> Option<String> {
    // /v1/projects/{project}/locations/{location}/publishers/google/models/{model}:generateContent
    let rest = path.strip_prefix("/v1/projects/")?;
    let (project, rest) = rest.split_once("/locations/")?;
    if project.is_empty() || project.contains('/') {
        return None;
    }
    let (location, rest) = rest.split_once("/publishers/google/models/")?;
    if location.is_empty() || location.contains('/') {
        return None;
    }
    let model = rest.strip_suffix(":generateContent")?;
    if model.is_empty() || model.contains('/') {
        return None;
    }
    Some(model.to_string())
}

fn json_response(status: StatusCode, body: &Value, extra_headers: &[(&str, &str)]) -> Response<RespBody> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut builder = Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .header(CACHE_CONTROL, "no-store");
    for (k, v) in extra_headers {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v))
        {
            builder = builder.header(name, val);
        }
    }
    builder
        .body(Full::new(Bytes::from(bytes)).boxed())
        .unwrap()
}

fn error_response_with_headers(err: &GwError, extra_headers: &[(&str, &str)]) -> Response<RespBody> {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = json!({
        "error": {
            "message": err.code,
            "code": err.code
        }
    });
    let mut hdrs: Vec<(&str, &str)> = Vec::with_capacity(2 + extra_headers.len());
    hdrs.push(("X-GW-Error-Tag", err.code));
    if let Some(ref detail) = err.detail {
        if !detail.is_empty() && detail.is_ascii() && HeaderValue::from_str(detail).is_ok() {
            hdrs.push(("X-GW-Error-Detail", detail.as_str()));
        }
    }
    hdrs.extend_from_slice(extra_headers);
    json_response(status, &body, &hdrs)
}

fn error_response(err: &GwError) -> Response<RespBody> {
    error_response_with_headers(err, &[])
}

fn empty_response(status: StatusCode, extra_headers: &[(&str, &str)]) -> Response<RespBody> {
    let mut builder = Response::builder().status(status);
    for (k, v) in extra_headers {
        if let (Ok(name), Ok(val)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v))
        {
            builder = builder.header(name, val);
        }
    }
    builder.body(Full::new(Bytes::new()).boxed()).unwrap()
}

fn check_host_and_origin(req: &Request<Incoming>, port: u16) -> Result<(), GwError> {
    if req.headers().contains_key(ORIGIN) {
        return Err(GwError::forbidden());
    }
    let hosts: Vec<_> = req.headers().get_all(HOST).iter().collect();
    if hosts.len() != 1 {
        return Err(GwError::forbidden());
    }
    let host = hosts[0].to_str().map_err(|_| GwError::forbidden())?;
    let ok = host == format!("127.0.0.1:{port}")
        || host == format!("localhost:{port}")
        || host == format!("[::1]:{port}");
    if !ok {
        return Err(GwError::forbidden());
    }
    Ok(())
}

fn check_bearer_auth(
    req: &Request<Incoming>,
    token: &str,
    allow_goog_key: bool,
    allow_anthropic_key: bool,
) -> Result<(), GwError> {
    let expected = format!("Bearer {token}");
    let raw_auth: Vec<_> = req.headers().get_all("authorization").iter().collect();

    let candidate = if !raw_auth.is_empty() {
        if raw_auth.len() != 1 {
            return Err(GwError::unauthorized());
        }
        raw_auth[0]
            .to_str()
            .map_err(|_| GwError::unauthorized())?
            .to_string()
    } else if allow_goog_key {
        let raw_keys: Vec<_> = req.headers().get_all("x-goog-api-key").iter().collect();
        if raw_keys.len() != 1 {
            return Err(GwError::unauthorized());
        }
        let key_str = raw_keys[0]
            .to_str()
            .map_err(|_| GwError::unauthorized())?;
        format!("Bearer {key_str}")
    } else if allow_anthropic_key {
        let raw_keys: Vec<_> = req.headers().get_all("x-api-key").iter().collect();
        if raw_keys.len() != 1 {
            return Err(GwError::unauthorized());
        }
        let key_str = raw_keys[0]
            .to_str()
            .map_err(|_| GwError::unauthorized())?;
        format!("Bearer {key_str}")
    } else {
        return Err(GwError::unauthorized());
    };

    let cand_digest = crate::protocol::sha256_hex(candidate.as_bytes());
    let exp_digest = crate::protocol::sha256_hex(expected.as_bytes());
    let matched: bool = cand_digest.as_bytes().ct_eq(exp_digest.as_bytes()).into();
    if !matched {
        return Err(GwError::unauthorized());
    }
    Ok(())
}

fn parse_content_type_is_json(req: &Request<Incoming>) -> bool {
    let Some(ct) = req.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let media_type = ct.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

async fn read_body_bounded(body: Incoming, limit: usize, hint: usize) -> Result<Vec<u8>, GwError> {
    let fut = async {
        let mut collected = Vec::with_capacity(hint.min(limit));
        let mut body = body;
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res.map_err(|_| GwError::bad_request())?;
            if let Ok(data) = frame.into_data() {
                if collected.len().saturating_add(data.len()) > limit {
                    return Err(GwError::payload_too_large());
                }
                collected.extend_from_slice(&data);
            }
        }
        Ok(collected)
    };
    tokio::time::timeout(Duration::from_secs(10), fut)
        .await
        .map_err(|_| GwError::timeout())?
}

fn parse_header_timeout(req: &Request<Incoming>, max_timeout: u64) -> Result<Option<u64>, GwError> {
    let vals: Vec<_> = req.headers().get_all("x-gw-timeout-sec").iter().collect();
    if vals.is_empty() {
        return Ok(None);
    }
    if vals.len() != 1 {
        return Err(GwError::bad_request());
    }
    let s = vals[0].to_str().map_err(|_| GwError::bad_request())?.trim();
    let parsed: u64 = s.parse().map_err(|_| GwError::bad_request())?;
    if parsed == 0 {
        return Err(GwError::bad_request());
    }
    Ok(Some(parsed.min(max_timeout)))
}

fn parse_header_single_trimmed<'a>(
    req: &'a Request<Incoming>,
    name: &str,
) -> Result<Option<&'a str>, GwError> {
    let vals: Vec<_> = req.headers().get_all(name).iter().collect();
    if vals.is_empty() {
        return Ok(None);
    }
    if vals.len() != 1 {
        return Err(GwError::bad_request());
    }
    Ok(Some(vals[0].to_str().map_err(|_| GwError::bad_request())?.trim()))
}

fn parse_header_opt_bool(req: &Request<Incoming>, name: &str) -> Result<Option<bool>, GwError> {
    let Some(s) = parse_header_single_trimmed(req, name)? else {
        return Ok(None);
    };
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(Some(true)),
        "0" | "false" => Ok(Some(false)),
        _ => Err(GwError::bad_request()),
    }
}

fn parse_header_bool(req: &Request<Incoming>, name: &str, default: bool) -> Result<bool, GwError> {
    Ok(parse_header_opt_bool(req, name)?.unwrap_or(default))
}

fn parse_header_expect_json(req: &Request<Incoming>) -> Result<Option<bool>, GwError> {
    parse_header_opt_bool(req, "x-gw-expect-json")
}

fn parse_header_verified_stream(req: &Request<Incoming>) -> Result<Option<bool>, GwError> {
    let Some(s) = parse_header_single_trimmed(req, "x-gw-verified-stream")? else {
        return Ok(None);
    };
    if s.is_empty() {
        return Ok(None);
    }
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(Some(true)),
        "0" | "false" | "no" => Ok(Some(false)),
        _ => Err(GwError::bad_request()),
    }
}

fn parse_header_opt_u64_range(
    req: &Request<Incoming>,
    name: &str,
    max_val: u64,
) -> Result<Option<u64>, GwError> {
    let vals: Vec<_> = req.headers().get_all(name).iter().collect();
    if vals.is_empty() {
        return Ok(None);
    }
    if vals.len() != 1 {
        return Err(GwError::bad_request());
    }
    let s = vals[0].to_str().map_err(|_| GwError::bad_request())?.trim();
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(GwError::bad_request());
    }
    let parsed: u64 = s.parse().map_err(|_| GwError::bad_request())?;
    if parsed > max_val {
        return Err(GwError::bad_request());
    }
    Ok(Some(parsed))
}

#[derive(Debug, Clone, Copy, Default)]
struct RequestOverrides {
    expect_json_object: Option<bool>,
    first_signal_timeout_sec: Option<u64>,
    stalled_progress_timeout_sec: Option<u64>,
    max_retries: Option<usize>,
}

async fn handle_request(state: Arc<GatewayState>, req: Request<Incoming>, token_dir: Option<PathBuf>) -> Response<RespBody> {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let method = req.method().clone();

    let Some(endpoint) = match_endpoint(&path) else {
        return error_response(&GwError::new(404, INVALID_REQUEST));
    };

    // Method check before body read (matches gateway.py 405 behavior).
    match (&endpoint, &method) {
        (ParsedEndpoint::Healthz | ParsedEndpoint::Models, &Method::GET) => {}
        (
            ParsedEndpoint::Mcp
            | ParsedEndpoint::AnthropicCountTokens
            | ParsedEndpoint::Inference { .. },
            &Method::POST,
        ) => {}
        _ => return empty_response(StatusCode::METHOD_NOT_ALLOWED, &[("X-GW-Error-Tag", INVALID_REQUEST)]),
    }

    let allow_goog = matches!(
        endpoint,
        ParsedEndpoint::Inference {
            route: WireRoute::Gemini,
            ..
        }
    );
    let allow_anthropic = matches!(
        endpoint,
        ParsedEndpoint::AnthropicCountTokens
            | ParsedEndpoint::Inference {
                route: WireRoute::Anthropic,
                ..
            }
    );

    // Reopen the private file for every authenticated request, including keep-alive
    // requests. A missing or unsafe file must never reactivate the startup key.
    if !matches!(endpoint, ParsedEndpoint::Healthz) {
        let rotated;
        let token = if let Some(dir) = token_dir {
            let Some(key) = crate::config::file_token(&dir) else {
                return error_response(&GwError::unauthorized());
            };
            rotated = key;
            &rotated
        } else {
            &state.token
        };
        if let Err(err) = check_bearer_auth(&req, token, allow_goog, allow_anthropic) {
            return error_response(&err);
        }
    }
    if let Err(err) = check_host_and_origin(&req, state.port) {
        return error_response(&err);
    }

    // GET /healthz & /health (loopback-only GW-MCP-03 read-only status check).
    if matches!(endpoint, ParsedEndpoint::Healthz) {
        if !query.is_empty() {
            return error_response(&GwError::bad_request());
        }
        let mut body = json!({
            "ok": true,
            "status": "ok",
            "service": "gwm",
            "workers": state.backend.worker_count(),
            "slots_total": state.backend.worker_count(),
            "slots_busy": state.backend.busy_count(),
            "streaming_native": state.backend.supports_live_streaming(),
            "executable": EXECUTABLE,
            "version": env!("CARGO_PKG_VERSION"),
        });
        if let Some(cdp_health) = state.backend.probe_health().await {
            if let (Some(dst), Some(src)) = (body.as_object_mut(), cdp_health.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
        }
        return json_response(StatusCode::OK, &body, &[]);
    }

    // GET /v1/models, /text/v1/models, /raw/v1/models
    if matches!(endpoint, ParsedEndpoint::Models) {
        if !query.is_empty() {
            return error_response(&GwError::bad_request());
        }
        let data: Vec<Value> = advertised_models()
            .into_iter()
            .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "gemini-web-mcp"}))
            .collect();
        return json_response(StatusCode::OK, &json!({"object": "list", "data": data}), &[]);
    }

    // POST /v1/messages/count_tokens (honest accounting: never fabricate token counts).
    if matches!(endpoint, ParsedEndpoint::AnthropicCountTokens) {
        return json_response(StatusCode::OK, &json!({"input_tokens": Value::Null}), &[]);
    }

    // POST checks: Content-Length pre-check, query string, Content-Type, Content-Encoding.
    let mut content_len_hint = 0usize;
    if let Some(cl_val) = req.headers().get(CONTENT_LENGTH) {
        if let Ok(s) = cl_val.to_str() {
            if let Ok(len) = s.trim().parse::<usize>() {
                if len > REQUEST_BYTES {
                    return error_response(&GwError::payload_too_large());
                }
                content_len_hint = len;
            }
        }
    }

    let query_ok = query.is_empty()
        || (query == "beta=true" && matches!(endpoint, ParsedEndpoint::Inference { route: WireRoute::Anthropic, .. }))
        || (query == "alt=sse" && matches!(endpoint, ParsedEndpoint::Inference {
            route: WireRoute::Gemini, path_model: Some((_, true)), ..
        }));
    if !query_ok
        || !parse_content_type_is_json(&req)
        || req.headers().contains_key(CONTENT_ENCODING)
    {
        return error_response(&GwError::bad_request());
    }

    let header_timeout = match parse_header_timeout(&req, state.timeout_sec) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let req_timeout_sec = header_timeout.unwrap_or_else(|| default_request_timeout(state.timeout_sec));
    let mcp_timeout_cap = header_timeout.unwrap_or(state.timeout_sec);
    let expect_json = match parse_header_expect_json(&req) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let first_signal_timeout_sec = match parse_header_opt_u64_range(
        &req,
        "x-gw-first-signal-timeout-sec",
        MAX_TIMEOUT,
    ) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let stalled_progress_timeout_sec = match parse_header_opt_u64_range(
        &req,
        "x-gw-stalled-timeout-sec",
        MAX_TIMEOUT,
    ) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let max_retries = match parse_header_opt_u64_range(&req, "x-gw-max-retries", 5) {
        Ok(v) => v.map(|n| n as usize),
        Err(e) => return error_response(&e),
    };
    let overrides = RequestOverrides {
        expect_json_object: expect_json,
        first_signal_timeout_sec,
        stalled_progress_timeout_sec,
        max_retries,
    };
    let include_thoughts = match parse_header_bool(&req, "x-gw-include-thoughts", false) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let verified_stream_opt = match parse_header_verified_stream(&req) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let header_session_id = match parse_header_single_trimmed(&req, "x-gw-session-id") {
        Ok(None) => None,
        Ok(Some(s)) if matches!(endpoint, ParsedEndpoint::Inference { .. }) => {
            match crate::cdp::normalize_session_path(s) {
                Ok(sid) => Some(sid),
                Err(e) => return error_response(&e),
            }
        }
        _ => return error_response(&GwError::bad_request()),
    };
    let session_receipt = match parse_header_opt_bool(&req, "x-gw-session-receipt") {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };

    // MCP protocol headers checked before body read.
    if matches!(endpoint, ParsedEndpoint::Mcp) {
        if req.headers().contains_key("mcp-session-id") {
            return error_response(&GwError::bad_request());
        }
        if let Some(ver) = req.headers().get("mcp-protocol-version") {
            let ok = ver
                .to_str()
                .map(|v| MCP_VERSIONS.contains(&v))
                .unwrap_or(false);
            if !ok {
                return error_response(&GwError::bad_request());
            }
        }
    }

    let permit = match state.capacity.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => return error_response(&GwError::rate_limited(LIMIT)),
    };

    let raw_body = match read_body_bounded(req.into_body(), REQUEST_BYTES, content_len_hint).await {
        Ok(b) => b,
        Err(e) => return error_response(&e),
    };
    let parsed_json = match parse_strict_json(&raw_body) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    // Release raw HTTP bytes immediately before framing/serialization to minimize peak RSS.
    drop(raw_body);

    match endpoint {
        ParsedEndpoint::Mcp => handle_mcp(state, parsed_json, req_timeout_sec, mcp_timeout_cap, overrides, permit).await,
        ParsedEndpoint::Inference {
            route,
            profile,
            path_model,
        } => {
            handle_inference(
                state,
                route,
                profile,
                path_model,
                parsed_json,
                req_timeout_sec,
                overrides,
                include_thoughts,
                verified_stream_opt,
                header_session_id,
                session_receipt.unwrap_or(route != WireRoute::Gemini),
                permit,
            )
            .await
        }
        ParsedEndpoint::Healthz
        | ParsedEndpoint::Models
        | ParsedEndpoint::AnthropicCountTokens => unreachable!(),
    }
}

fn extract_text_parts_owned(
    val: Value,
    expected_type: Option<&str>,
    allow_blank: bool,
) -> Result<String, GwError> {
    if expected_type.is_some() {
        if let Value::String(s) = val {
            if !valid_maybe_text(&s, PROMPT_BYTES, allow_blank) {
                return Err(GwError::bad_request());
            }
            return Ok(s);
        }
    }
    let arr = match val {
        Value::Array(a) if !a.is_empty() || allow_blank => a,
        _ => return Err(GwError::bad_request()),
    };
    let mut joined = String::new();
    for part in arr {
        let mut obj = match part {
            Value::Object(m) => m,
            _ => return Err(GwError::bad_request()),
        };
        if let Some(kind) = expected_type {
            if kind == "output_text" {
                if let Some(annotations) = obj.remove("annotations") {
                    if !matches!(annotations, Value::Array(a) if a.is_empty()) {
                        return Err(GwError::bad_request());
                    }
                }
            }
            check_allowed_fields(&obj, &["type", "text"])?;
            if obj.get("type").and_then(Value::as_str) != Some(kind) {
                return Err(GwError::bad_request());
            }
        } else {
            check_allowed_fields(&obj, &["text"])?;
        }
        let t = match obj.remove("text") {
            Some(Value::String(s)) => s,
            _ => return Err(GwError::bad_request()),
        };
        if joined.is_empty() {
            joined = t;
        } else {
            joined.push_str(&t);
        }
    }
    if !valid_maybe_text(&joined, PROMPT_BYTES, allow_blank) {
        return Err(GwError::bad_request());
    }
    Ok(joined)
}

fn strip_profile_fields(
    route: WireRoute,
    profile: Profile,
    tool_bridge: bool,
    obj: &mut Map<String, Value>,
) -> Result<Option<String>, GwError> {
    if profile == Profile::Standard {
        return Ok(None);
    }
    // Strip tools array (never emit tool calls in /text or /raw profiles).
    if let Some(tools) = obj.remove("tools") {
        if !tools.is_array() {
            return Err(GwError::bad_request());
        }
    }

    if route == WireRoute::Gemini {
        let mut effort_out: Option<String> = None;
        if let Some(gen_cfg) = obj.remove("generationConfig") {
            let gc_obj = gen_cfg.as_object().ok_or_else(GwError::bad_request)?;
            if profile == Profile::Text {
                check_allowed_fields(gc_obj, &["maxOutputTokens", "thinkingConfig"])?;
            }
            if let Some(tc) = gc_obj.get("thinkingConfig") {
                let tc_obj = tc.as_object().ok_or_else(GwError::bad_request)?;
                check_allowed_fields(
                    tc_obj,
                    &["includeThoughts", "thinkingLevel", "thinkingBudget"],
                )?;
                if let Some(budget) = tc_obj.get("thinkingBudget") {
                    if budget.as_i64() != Some(-1) || tc_obj.contains_key("thinkingLevel") {
                        return Err(GwError::bad_request());
                    }
                }
                if let Some(level_val) = tc_obj.get("thinkingLevel") {
                    let level = level_val.as_str().ok_or_else(GwError::bad_request)?;
                    effort_out = Some(level.to_ascii_lowercase());
                }
            }
        }
        if profile == Profile::Raw {
            obj.remove("safetySettings");
            obj.remove("toolConfig");
        }
        if let Some(si) = obj.get_mut("systemInstruction") {
            let si_obj = si.as_object_mut().ok_or_else(GwError::bad_request)?;
            if let Some(role_val) = si_obj.remove("role") {
                let role = role_val.as_str().ok_or_else(GwError::bad_request)?;
                if !matches!(role, "system" | "user" | "") {
                    return Err(GwError::bad_request());
                }
            }
        }
        return Ok(effort_out);
    }

    // Chat / Responses /text and /raw profile cleanup.
    if let Some(tc) = obj.remove("tool_choice") {
        if !matches!(tc.as_str(), Some("auto") | Some("none")) {
            return Err(GwError::bad_request());
        }
    }
    if let Some(store) = obj.remove("store") {
        if store != Value::Bool(false) {
            return Err(GwError::bad_request());
        }
    }
    obj.remove("parallel_tool_calls");

    if route == WireRoute::Responses {
        for key in ["prompt_cache_key", "client_metadata", "include"] {
            obj.remove(key);
        }
        if profile == Profile::Raw || tool_bridge {
            for key in ["max_output_tokens", "temperature", "top_p", "metadata", "truncation", "user"] {
                obj.remove(key);
            }
        }
        if let Some(r) = obj.get_mut("reasoning") {
            let r_obj = r.as_object_mut().ok_or_else(GwError::bad_request)?;
            r_obj.remove("summary");
        }
    } else {
        if let Some(so) = obj.remove("stream_options") {
            let so_obj = so.as_object().ok_or_else(GwError::bad_request)?;
            check_allowed_fields(so_obj, &["include_usage"])?;
        }
        obj.remove("max_completion_tokens");
        obj.remove("max_tokens");
        if profile == Profile::Raw || tool_bridge {
            for key in ["temperature", "top_p", "metadata", "user", "n", "presence_penalty", "frequency_penalty"] {
                obj.remove(key);
            }
        }
    }
    Ok(None)
}

// Only reconstruct client-supplied history. Calls never execute in the gateway.
fn openai_tool_message(
    item: &mut Map<String, Value>,
    responses: bool,
    pending: &mut HashSet<String>,
) -> Result<Option<Message>, GwError> {
    fn identifier(value: Option<&Value>) -> Result<&str, GwError> {
        value.and_then(Value::as_str).filter(|s| {
            !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
        }).ok_or_else(GwError::bad_request)
    }
    let kind = item.get(if responses { "type" } else { "role" }).and_then(Value::as_str);
    let result = match (responses, kind) {
        (true, Some("function_call_output")) => Some(("type", "call_id", "output", "input_text")),
        (false, Some("tool")) => Some(("role", "tool_call_id", "content", "text")),
        _ => None,
    };
    if let Some((tag, key, field, part)) = result {
        check_allowed_fields(item, &[tag, key, field])?;
        let content = item.remove(field).ok_or_else(GwError::bad_request)?;
        let id = identifier(item.get(key))?;
        if !pending.remove(id) {
            return Err(GwError::bad_request());
        }
        let body = extract_text_parts_owned(content, Some(part), true)?;
        return Ok(Some(Message {
            role: "tool".into(),
            text: format!("<client_tool_result id=\"{id}\">{body}</client_tool_result>"),
        }));
    }
    let mut call = |id: &str, function: &Map<String, Value>| -> Result<String, GwError> {
        let name = identifier(function.get("name"))?;
        let args = function.get("arguments").and_then(Value::as_str).ok_or_else(GwError::bad_request)?;
        if !matches!(parse_strict_json(args.as_bytes()), Ok(Value::Object(_))) || !pending.insert(id.to_owned()) {
            return Err(GwError::bad_request());
        }
        Ok(format!("<client_tool_call id=\"{id}\" name=\"{name}\">{args}</client_tool_call>"))
    };
    let text = match (responses, kind) {
        (true, Some("function_call")) => {
            check_allowed_fields(item, &["type", "call_id", "name", "arguments"])?;
            call(identifier(item.get("call_id"))?, item)?
        }
        (false, Some("assistant")) if item.contains_key("tool_calls") => {
            check_allowed_fields(item, &["role", "content", "tool_calls"])?;
            let mut text = match item.remove("content") {
                None | Some(Value::Null) => String::new(),
                Some(val) => extract_text_parts_owned(val, Some("text"), true)?,
            };
            let calls = item["tool_calls"].as_array().filter(|arr| !arr.is_empty()).ok_or_else(GwError::bad_request)?;
            for c in calls {
                let obj = c.as_object().ok_or_else(GwError::bad_request)?;
                check_allowed_fields(obj, &["type", "id", "function"])?;
                if c["type"] != "function" {
                    return Err(GwError::bad_request());
                }
                let function = c["function"].as_object().ok_or_else(GwError::bad_request)?;
                check_allowed_fields(function, &["name", "arguments"])?;
                text.push_str(&call(identifier(obj.get("id"))?, function)?);
            }
            text
        }
        _ => return Ok(None),
    };
    Ok(Some(Message { role: "assistant".into(), text }))
}

fn parse_openai_request(
    obj: &mut Map<String, Value>,
    responses: bool,
    profile: Profile,
    tool_bridge: bool,
) -> Result<(String, Option<String>, FramedPrompt, bool), GwError> {
    let raw_profile = profile == Profile::Raw;
    let allow_blank_system = profile != Profile::Standard;
    let route = if responses {
        WireRoute::Responses
    } else {
        WireRoute::Chat
    };
    let (allowed, effort, source, kind): (&[&str], Option<String>, Value, &str) = if responses {
        check_allowed_fields(
            obj,
            &["model", "input", "instructions", "stream", "store", "reasoning"],
        )?;
        if let Some(store) = obj.get("store") {
            if store != &Value::Bool(false) {
                return Err(GwError::bad_request());
            }
        }
        let eff = if let Some(r) = obj.remove("reasoning") {
            let mut r_obj = match r {
                Value::Object(m) => m,
                _ => return Err(GwError::bad_request()),
            };
            check_allowed_fields(&r_obj, &["effort"])?;
            match r_obj.remove("effort") {
                None => None,
                Some(Value::String(s)) => Some(s),
                Some(_) => return Err(GwError::bad_request()),
            }
        } else {
            None
        };
        let src = obj.remove("input").ok_or_else(GwError::bad_request)?;
        (&["role", "content", "type"], eff, src, "input_text")
    } else {
        check_allowed_fields(obj, &["model", "messages", "stream", "reasoning_effort"])?;
        let eff = match obj.remove("reasoning_effort") {
            None => None,
            Some(Value::String(s)) => Some(s),
            Some(_) => return Err(GwError::bad_request()),
        };
        let src = obj.remove("messages").ok_or_else(GwError::bad_request)?;
        (&["role", "content"], eff, src, "text")
    };

    let stream = match obj.remove("stream") {
        None => false,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err(GwError::bad_request()),
    };

    let model = match obj.remove("model") {
        Some(Value::String(s)) => s,
        _ => return Err(GwError::bad_request()),
    };

    let mut messages = Vec::new();
    if responses {
        if let Some(inst) = obj.remove("instructions") {
            let s = match inst {
                Value::String(s) if valid_maybe_text(&s, PROMPT_BYTES, allow_blank_system) => s,
                _ => return Err(GwError::bad_request()),
            };
            messages.push(Message {
                role: "system".into(),
                text: s,
            });
        }
        if let Value::String(s) = source {
            if !valid_maybe_text(&s, PROMPT_BYTES, false) {
                return Err(GwError::bad_request());
            }
            messages.push(Message {
                role: "user".into(),
                text: s,
            });
            let framed =
                frame_messages_with_identity(messages, raw_profile, Some(route), allow_blank_system)?;
            return Ok((model, effort, framed, stream));
        }
    }

    let arr = match source {
        Value::Array(a) if !a.is_empty() => a,
        _ => return Err(GwError::bad_request()),
    };
    let mut pending = HashSet::new();
    for item in arr {
        let mut m = match item {
            Value::Object(map) => map,
            _ => return Err(GwError::bad_request()),
        };
        let assistant = m.get("role").and_then(Value::as_str) == Some("assistant");
        let item_type = m.get("type").and_then(Value::as_str);
        // These are output-only fields on a previous turn. Validate them and
        // never forward hidden reasoning to the model on a subsequent turn.
        if responses {
            let reasoning = item_type == Some("reasoning");
            let output = assistant || reasoning || matches!(item_type, Some("function_call" | "function_call_output"));
            if (output && m.remove("status").is_some_and(|v| v != "completed"))
                || ((output || !matches!(profile, Profile::Standard))
                    && m.remove("id").is_some_and(|v| v.as_str().is_none_or(|s| s.trim().is_empty())))
            {
                return Err(GwError::bad_request());
            }
            if reasoning {
                check_allowed_fields(&m, &["type", "summary", "content", "encrypted_content"])?;
                if !pending.is_empty() || ["content", "encrypted_content"].iter().any(|k| m.get(*k).is_some_and(|v| !v.is_null())) {
                    return Err(GwError::bad_request());
                }
                let summary = m.remove("summary").filter(Value::is_array).ok_or_else(GwError::bad_request)?;
                extract_text_parts_owned(summary, Some("summary_text"), false)?;
                continue;
            }
        } else if assistant && m.remove("reasoning_content").is_some_and(|v| !v.is_string()) {
            return Err(GwError::bad_request());
        }
        if tool_bridge {
            if let Some(msg) = openai_tool_message(&mut m, responses, &mut pending)? {
                messages.push(msg);
                continue;
            }
        }
        if !pending.is_empty() {
            return Err(GwError::bad_request());
        }
        check_allowed_fields(&m, allowed)?;
        if let Some(t) = m.get("type") {
            if t.as_str() != Some("message") {
                return Err(GwError::bad_request());
            }
        }
        let role = match m.remove("role") {
            Some(Value::String(r)) if matches!(r.as_str(), "user" | "assistant" | "system" | "developer") => r,
            _ => return Err(GwError::bad_request()),
        };
        let blank_ok = allow_blank_system && matches!(role.as_str(), "system" | "developer");
        let content = m.remove("content").ok_or_else(GwError::bad_request)?;
        let kind = if responses && assistant && content[0]["type"] == "output_text" {
            "output_text"
        } else {
            kind
        };
        let text = extract_text_parts_owned(content, Some(kind), blank_ok)?;
        messages.push(Message { role, text });
    }
    if !pending.is_empty() {
        return Err(GwError::bad_request());
    }

    let framed =
        frame_messages_with_identity(messages, raw_profile, Some(route), allow_blank_system)?;
    Ok((model, effort, framed, stream))
}

fn parse_vertex_request(
    obj: &mut Map<String, Value>,
    model: String,
    profile: Profile,
) -> Result<(String, FramedPrompt), GwError> {
    let raw_profile = profile == Profile::Raw;
    let allow_blank_system = profile != Profile::Standard;
    check_allowed_fields(obj, &["contents", "systemInstruction"])?;
    let contents = match obj.remove("contents") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return Err(GwError::bad_request()),
    };
    let mut messages = Vec::new();
    if let Some(inst) = obj.remove("systemInstruction") {
        let mut i_obj = match inst {
            Value::Object(m) => m,
            _ => return Err(GwError::bad_request()),
        };
        check_allowed_fields(&i_obj, &["parts"])?;
        let parts = i_obj.remove("parts").ok_or_else(GwError::bad_request)?;
        messages.push(Message {
            role: "system".into(),
            text: extract_text_parts_owned(parts, None, allow_blank_system)?,
        });
    }
    for item in contents {
        let mut m = match item {
            Value::Object(map) => map,
            _ => return Err(GwError::bad_request()),
        };
        check_allowed_fields(&m, &["role", "parts"])?;
        let role = match m.remove("role") {
            None => "user".to_string(),
            Some(Value::String(r)) if r == "user" => r,
            Some(Value::String(r)) if r == "model" => "assistant".to_string(),
            Some(_) => return Err(GwError::bad_request()),
        };
        let mut parts = m.remove("parts").ok_or_else(GwError::bad_request)?;
        if role == "assistant" {
            if let Some(items) = parts.as_array_mut() {
                items.retain(|p| !(p["thought"] == true && p["text"].is_string()
                    && p.as_object().is_some_and(|obj| obj.len() == 2)));
            }
        }
        messages.push(Message {
            role,
            text: extract_text_parts_owned(parts, None, false)?,
        });
    }
    let framed = frame_messages_with_identity(
        messages,
        raw_profile,
        Some(WireRoute::Gemini),
        allow_blank_system,
    )?;
    Ok((model, framed))
}

fn flatten_anthropic_content(val: Value, allow_blank: bool) -> Result<String, GwError> {
    if let Value::String(s) = val {
        if !valid_maybe_text(&s, PROMPT_BYTES, allow_blank) {
            return Err(GwError::bad_request());
        }
        return Ok(s);
    }
    let arr = match val {
        Value::Array(a) if !a.is_empty() || allow_blank => a,
        _ => return Err(GwError::bad_request()),
    };
    let mut parts = Vec::new();
    for item in arr {
        let obj = match item {
            Value::Object(m) => m,
            _ => return Err(GwError::bad_request()),
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "text" => {
                if let Some(t) = obj.get("text").and_then(Value::as_str) {
                    parts.push(t.to_string());
                } else {
                    return Err(GwError::bad_request());
                }
            }
            "thinking" => {
                // Accept client-replayed Anthropic thinking blocks cleanly (omit internal thoughts from user prompt).
                if obj.get("thinking").and_then(Value::as_str).is_none() {
                    return Err(GwError::bad_request());
                }
            }
            "redacted_thinking" => {}
            "tool_use" => {
                let id = obj.get("id").and_then(Value::as_str).unwrap_or("call_1");
                let name = obj.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = obj
                    .get("input")
                    .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                    .unwrap_or_else(|| "{}".into());
                parts.push(format!("<client_tool_call id=\"{id}\" name=\"{name}\">{input}</client_tool_call>"));
            }
            "tool_result" => {
                let id = obj
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_1");
                let body = match obj.get("content") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(_)) => {
                        flatten_anthropic_content(obj.get("content").cloned().unwrap(), true)?
                    }
                    Some(_) => return Err(GwError::bad_request()),
                };
                let err_attr = if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
                    " is_error=\"true\""
                } else {
                    ""
                };
                parts.push(format!("<client_tool_result id=\"{id}\"{err_attr}>{body}</client_tool_result>"));
            }
            _ => return Err(GwError::bad_request()),
        }
    }
    let joined = parts.join("");
    if !valid_maybe_text(&joined, PROMPT_BYTES, allow_blank) {
        return Err(GwError::bad_request());
    }
    Ok(joined)
}

fn parse_anthropic_request(
    obj: &mut Map<String, Value>,
    profile: Profile,
    tool_instruction: Option<String>,
) -> Result<(String, Option<String>, FramedPrompt, bool, bool), GwError> {
    let raw_profile = profile == Profile::Raw;
    let allow_blank_system = profile != Profile::Standard;
    let model = match obj.remove("model") {
        Some(Value::String(s)) => s,
        _ => return Err(GwError::bad_request()),
    };
    let stream = match obj.remove("stream") {
        None => false,
        Some(Value::Bool(b)) => b,
        Some(_) => return Err(GwError::bad_request()),
    };
    let effort = match obj.remove("reasoning_effort") {
        None => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => return Err(GwError::bad_request()),
    };
    let want_thoughts = obj
        .remove("thinking")
        .and_then(|v| v.as_object().cloned())
        .and_then(|o| o.get("type").and_then(Value::as_str).map(|t| t == "enabled"))
        .unwrap_or(false);
    // Discard benign Anthropic sampling / token fields without fabricating usage.
    for benign in [
        "max_tokens",
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
        "metadata",
        "tools",
        "tool_choice",
        "service_tier",
    ] {
        obj.remove(benign);
    }

    let mut messages = Vec::new();
    if let Some(sys) = obj.remove("system") {
        let s = flatten_anthropic_content(sys, allow_blank_system)?;
        if !s.trim().is_empty() || !allow_blank_system {
            messages.push(Message {
                role: "system".into(),
                text: s,
            });
        }
    }
    if let Some(ti) = tool_instruction {
        if !ti.is_empty() {
            messages.push(Message {
                role: "system".into(),
                text: ti,
            });
        }
    }
    let arr = match obj.remove("messages") {
        Some(Value::Array(a)) if !a.is_empty() => a,
        _ => return Err(GwError::bad_request()),
    };
    for item in arr {
        let mut m = match item {
            Value::Object(map) => map,
            _ => return Err(GwError::bad_request()),
        };
        let role = match m.remove("role") {
            Some(Value::String(r)) if matches!(r.as_str(), "user" | "assistant")
                || (raw_profile && r == "system") => r,
            _ => return Err(GwError::bad_request()),
        };
        let content = m.remove("content").ok_or_else(GwError::bad_request)?;
        let text = flatten_anthropic_content(content, false)?;
        messages.push(Message { role, text });
    }
    let framed = frame_messages_with_identity(
        messages,
        raw_profile,
        Some(WireRoute::Anthropic),
        allow_blank_system,
    )?;
    Ok((model, effort, framed, stream, want_thoughts))
}

#[allow(clippy::too_many_arguments)]
async fn handle_inference(
    state: Arc<GatewayState>,
    route: WireRoute,
    profile: Profile,
    path_model: Option<(String, bool)>,
    body: Value,
    req_timeout_sec: u64,
    overrides: RequestOverrides,
    header_include_thoughts: bool,
    verified_stream_opt: Option<bool>,
    header_session_id: Option<String>,
    include_session_receipt: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response<RespBody> {
    let mut obj = match body {
        Value::Object(m) => m,
        _ => return error_response(&GwError::bad_request()),
    };

    let explicit_mode: Option<String> = match obj.remove("mode") {
        None => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => return error_response(&GwError::bad_request()),
    };
    let raw_sid = obj.remove("session_id");
    let raw_cid = obj.remove("conversation_id");
    let session_sources = usize::from(raw_sid.is_some())
        + usize::from(raw_cid.is_some()) + usize::from(header_session_id.is_some());
    if session_sources > 1 {
        return error_response(&GwError::bad_request());
    }
    let session_id: Option<String> = match raw_sid.or(raw_cid).or(header_session_id.map(Value::String)) {
        None => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s),
        Some(_) => return error_response(&GwError::bad_request()),
    };

    // Opt-in `--tool-bridge` (non-raw routes only, strictly client-approval synthesis).
    let raw_profile = profile == Profile::Raw;
    let mut parse_tools_output = false;
    let mut tool_instruction: Option<String> = None;
    let mut tool_instruction_digest: Option<String> = None;
    let tool_bridge = state.tool_bridge && !raw_profile;
    if tool_bridge {
        let normalized = normalize_tools(obj.get("tools"));
        let choice_is_none = match obj.get("tool_choice") {
            Some(Value::String(s)) => s == "none",
            Some(Value::Object(m)) => m.get("type").and_then(Value::as_str) == Some("none"),
            _ => false,
        };
        if !normalized.is_empty() && !choice_is_none {
            let doc = build_tool_bridge_instruction(&normalized, obj.get("tool_choice"));
            if !doc.is_empty() {
                tool_instruction_digest = Some(crate::protocol::sha256_hex(doc.as_bytes()));
                tool_instruction = Some(doc);
                parse_tools_output = true;
            }
        }
        // Always strip handled tool fields under --tool-bridge (even for tools: [] or tool_choice: none).
        obj.remove("tools");
        obj.remove("tool_choice");
        obj.remove("parallel_tool_calls");
    }

    // Check Gemini `generationConfig.thinkingConfig.includeThoughts` before stripping profile fields.
    let gemini_want_thoughts = if matches!(route, WireRoute::Gemini | WireRoute::Vertex) {
        match obj
            .get("generationConfig")
            .and_then(Value::as_object)
            .and_then(|g| g.get("thinkingConfig"))
            .and_then(Value::as_object)
            .and_then(|tc| tc.get("includeThoughts"))
        {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return error_response(&GwError::bad_request()),
        }
    } else {
        false
    };

    let gemini_effort = if route == WireRoute::Anthropic {
        None
    } else {
        match strip_profile_fields(route, profile, tool_bridge, &mut obj) {
            Ok(e) => e,
            Err(e) => return error_response(&e),
        }
    };

    let mut include_thoughts = header_include_thoughts || gemini_want_thoughts;
    let (raw_model, effort, mut framed, is_stream) = match route {
        WireRoute::Anthropic => {
            match parse_anthropic_request(&mut obj, profile, tool_instruction.take()) {
                Ok((m, e, f, s, want_t)) => {
                    include_thoughts = include_thoughts || want_t;
                    (m, e, f, s)
                }
                Err(e) => return error_response(&e),
            }
        }
        WireRoute::Vertex | WireRoute::Gemini => {
            let (m, stream) = match path_model {
                Some(m) => m,
                None => return error_response(&GwError::bad_request()),
            };
            let (model, mut content) = match parse_vertex_request(&mut obj, m, profile) {
                Ok(v) => v,
                Err(e) => return error_response(&e),
            };
            if let Some(ti) = tool_instruction.take() {
                content.prompt = format!("{ti}\n\n{}", content.prompt);
            }
            (model, gemini_effort, content, stream)
        }
        WireRoute::Chat | WireRoute::Responses => {
            match parse_openai_request(&mut obj, route == WireRoute::Responses, profile, tool_bridge) {
                Ok((m, e, mut f, s)) => {
                    if let Some(ti) = tool_instruction.take() {
                        f.prompt = format!("{ti}\n\n{}", f.prompt);
                    }
                    (m, e, f, s)
                }
                Err(e) => return error_response(&e),
            }
        }
    };

    // Route model & validate session_id BEFORE resolving/unlinking sidecar prompt-ref files
    // so bad models, mode/session mismatches, or invalid session paths fail closed without deleting sidecars.
    let normalized_session_id = match session_id {
        Some(sid) => match crate::cdp::normalize_session_path(&sid) {
            Ok(norm) => Some(norm),
            Err(e) => return error_response(&e),
        },
        None => None,
    };
    let effective_explicit_mode = match explicit_mode.as_deref() {
        None if normalized_session_id.is_some() => Some("session"),
        other => other,
    };
    let decision: RouteDecision = match route_model(
        &raw_model,
        effective_explicit_mode,
        effort.as_deref(),
    ) {
        Ok(d) => d,
        Err(e) => return error_response(&e),
    };
    if (decision.mode == "session") != normalized_session_id.is_some() {
        return error_response(&GwError::bad_request());
    }

    // Opt-in `--allow-prompt-ref <dir>` sidecar resolution (ONLY on /raw/ routes).
    let mut task_ref = None;
    if raw_profile && !framed.is_multi_turn() {
        if let Some(ref allowed_dir) = state.allow_prompt_ref {
            let parsed_ref = match parse_prompt_ref(&framed.prompt) {
                Ok(p) => p.map(|r| (r.id.to_string(), r.sha256.to_string())),
                Err(e) => return error_response(&e),
            };
            if let Some((ref_id, ref_sha)) = parsed_ref {
                if decision.mode == "task" && state.dedup.is_enabled() {
                    // A retry must never see an unlinked file before the owner is registered.
                    // SSE registers in a separate task, so carry admission across that handoff.
                    let admission = state.dedup.ref_admission.clone().lock_owned().await;
                    let digest = decorate_dedup_hash(&ref_sha, include_thoughts, None);
                    if state.dedup.has_consumed_ref(&decision.model, &ref_id, &digest) {
                        task_ref = Some(TaskRef::Retry(digest));
                    } else {
                        framed.prompt = match resolve_prompt_ref_parsed(&ref_id, &ref_sha, allowed_dir) {
                            Ok(prompt) => prompt,
                            Err(e) => return error_response(&e),
                        };
                        state.dedup.remember_ref(&decision.model, &ref_id, &digest);
                        task_ref = Some(TaskRef::New { digest, admission });
                    }
                } else {
                    framed.prompt = match resolve_prompt_ref_parsed(&ref_id, &ref_sha, allowed_dir) {
                        Ok(prompt) => prompt,
                        Err(e) => return error_response(&e),
                    };
                }
            }
        } else if framed.prompt.trim().starts_with(PROMPT_REF_PREFIX) {
            return error_response(&GwError::bad_request());
        }
    }

    let canonical_transcript = framed.canonical_transcript.map(|ct| {
        if let Some(ref td) = tool_instruction_digest {
            format!("{ct}|tools:{td}")
        } else {
            ct
        }
    });
    let expect_json_opt = overrides.expect_json_object;
    let expect_json = expect_json_opt == Some(true);
    let mut worker_req = match validate_worker_request(
        framed.prompt,
        &decision.model,
        decision.effort,
        decision.mode,
        req_timeout_sec,
        expect_json,
    ) {
        Ok(r) => r,
        Err(e) => return error_response(&e),
    };
    if include_thoughts {
        worker_req.include_thoughts = Some(true);
    }
    worker_req.session_id = normalized_session_id;
    worker_req.expect_json_object = expect_json_opt;
    worker_req.first_signal_timeout_sec = overrides.first_signal_timeout_sec;
    worker_req.stalled_progress_timeout_sec = overrides.stalled_progress_timeout_sec;
    worker_req.max_retries = overrides.max_retries;

    let timeout = Duration::from_secs(req_timeout_sec);
    if is_stream {
        // Default to verified-stream (10s SSE keepalive + full multi-attempt retries + zero transient
        // "正在思考…" placeholder / Markdown prefix-divergence failures); callers can explicitly opt
        // into raw live incremental deltas with `X-GW-Verified-Stream: 0`.
        let verified_stream = verified_stream_opt.unwrap_or(true);
        let use_live_stream = state.backend.supports_live_streaming()
            && !expect_json
            && !verified_stream
            && !parse_tools_output
            && !matches!(decision.mode, "task" | "regular");
        return stream_inference(
            state,
            route,
            decision,
            worker_req,
            canonical_transcript,
            task_ref,
            timeout,
            expect_json,
            parse_tools_output,
            use_live_stream,
            include_session_receipt,
            permit,
        );
    }

    let (outcome, dedup_hit) = execute_with_dedup(
        &state,
        &decision,
        &worker_req,
        canonical_transcript.as_deref(),
        task_ref,
        timeout,
        expect_json,
        None,
    )
    .await;
    drop(permit);
    let route_hdrs = [
        ("X-GW-Model", decision.model.as_str()),
        ("X-GW-Mode", decision.mode),
        ("X-GW-Effort", decision.effort),
    ];
    match outcome {
        Ok(env) => {
            let rendered = render_json_with_options(route, &env, parse_tools_output);
            let mut hdrs = Vec::with_capacity(4);
            hdrs.extend_from_slice(&route_hdrs);
            if dedup_hit {
                hdrs.push(("X-GW-Dedup", "hit"));
            }
            if let Some(sid) = verified_session_id(&decision, &env) {
                hdrs.push(("X-GW-Session-Id", sid));
            }
            json_response(StatusCode::OK, &rendered, &hdrs)
        }
        Err(err) => error_response_with_headers(&err, &route_hdrs),
    }
}

fn verified_session_id<'a>(decision: &RouteDecision, env: &'a WorkerEnvelope) -> Option<&'a str> {
    if matches!(decision.mode, "regular" | "session") {
        env.session_id.as_deref()
    } else {
        None
    }
}

fn decorate_dedup_hash(base_hash: &str, include_thoughts: bool, session_id: Option<&str>) -> String {
    if include_thoughts || session_id.is_some() {
        let sid = session_id.unwrap_or("");
        let th = if include_thoughts { "1" } else { "0" };
        TaskDedupGuard::transcript_key("", &format!("{base_hash}|t={th}|s={sid}")).1
    } else {
        base_hash.to_string()
    }
}

enum TaskRef {
    Retry(String),
    New { digest: String, admission: tokio::sync::OwnedMutexGuard<()> },
}

#[allow(clippy::too_many_arguments)]
async fn execute_with_dedup(
    state: &GatewayState,
    decision: &RouteDecision,
    worker_req: &WorkerRequest,
    canonical_transcript: Option<&str>,
    task_ref: Option<TaskRef>,
    req_timeout: Duration,
    expect_json: bool,
    stream_tx: Option<mpsc::UnboundedSender<CdpStreamEvent>>,
) -> (Result<WorkerEnvelope, GwError>, bool) {
    if decision.mode == "task" && state.dedup.is_enabled() {
        let (digest, admission) = match task_ref {
            Some(TaskRef::Retry(sha)) => return state.dedup
                .await_existing(&decision.model, &sha, req_timeout, expect_json).await,
            Some(TaskRef::New { digest, admission }) => (digest, Some(admission)),
            None => {
                let base = match canonical_transcript {
                    Some(ct) => TaskDedupGuard::transcript_key(&decision.model, ct),
                    None => TaskDedupGuard::key(&decision.model, &worker_req.prompt),
                };
                (decorate_dedup_hash(&base.1, worker_req.include_thoughts == Some(true), None), None)
            }
        };
        let backend = state.backend.clone();
        let mut shared_req = worker_req.clone();
        shared_req.timeout_sec = state.timeout_sec;
        let worker_budget = Duration::from_secs(state.timeout_sec);
        state
            .dedup
            .execute_with_key(
                (decision.model.clone(), digest),
                req_timeout,
                expect_json,
                move || {
                    // The dedup state lock now protects owner registration.
                    drop(admission);
                    async move { backend.execute(&shared_req, worker_budget, None).await }
                },
            )
            .await
    } else {
        (
            state.backend.execute(worker_req, req_timeout, stream_tx).await,
            false,
        )
    }
}

struct StreamCounterGuard {
    active_streams: Arc<AtomicUsize>,
    streams_done: Arc<Notify>,
}

impl Drop for StreamCounterGuard {
    fn drop(&mut self) {
        if self.active_streams.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.streams_done.notify_waiters();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stream_inference(
    state: Arc<GatewayState>,
    route: WireRoute,
    decision: RouteDecision,
    worker_req: WorkerRequest,
    canonical_transcript: Option<String>,
    task_ref: Option<TaskRef>,
    timeout: Duration,
    expect_json: bool,
    parse_tools_output: bool,
    use_live_stream: bool,
    include_session_receipt: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response<RespBody> {
    let (tx, rx) = mpsc::channel::<Bytes>(64);

    let model_hdr = decision.model.clone();
    let mode_hdr = decision.mode;
    let effort_hdr = decision.effort;

    let mut shutdown_rx = state.shutdown_tx.subscribe();
    state.active_streams.fetch_add(1, Ordering::SeqCst);
    let stream_guard = StreamCounterGuard {
        active_streams: state.active_streams.clone(),
        streams_done: state.streams_done.clone(),
    };

    tokio::spawn(async move {
        let _stream_guard = stream_guard;
        let _permit_hold = permit;
        let (delta_tx, mut delta_rx) = if use_live_stream {
            let (t, r) = mpsc::unbounded_channel::<CdpStreamEvent>();
            (Some(t), Some(r))
        } else {
            (None, None)
        };

        let work_fut = execute_with_dedup(
            &state,
            &decision,
            &worker_req,
            canonical_transcript.as_deref(),
            task_ref,
            timeout,
            expect_json,
            delta_tx,
        );
        tokio::pin!(work_fut);

        let mut encoder = LiveSseEncoder::new(route, decision.model.clone());
        let first_tick = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut heartbeat = tokio::time::interval_at(first_tick, Duration::from_secs(10));

        let outcome = loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    return;
                }
                _ = tx.closed() => {
                    return;
                }
                ev = async {
                    match delta_rx.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    match ev {
                        Some(CdpStreamEvent::ReasoningDelta(d)) => {
                            let chunk = encoder.push_reasoning_delta(&d);
                            if !chunk.is_empty() && tx.send(Bytes::from(chunk)).await.is_err() {
                                return;
                            }
                        }
                        Some(CdpStreamEvent::TextDelta(d)) => {
                            let chunk = encoder.push_text_delta(&d);
                            if !chunk.is_empty() && tx.send(Bytes::from(chunk)).await.is_err() {
                                return;
                            }
                        }
                        Some(CdpStreamEvent::Complete(_)) => {}
                        None => {
                            // Stop polling a closed delta channel so `biased;` select never
                            // spins on `Ready(None)` and starves `work_fut` completion.
                            delta_rx = None;
                        }
                    }
                }
                res = &mut work_fut => {
                    // Drain any buffered deltas queued before completion.
                    if let Some(ref mut r) = delta_rx {
                        while let Ok(ev) = r.try_recv() {
                            match ev {
                                CdpStreamEvent::ReasoningDelta(d) => {
                                    let chunk = encoder.push_reasoning_delta(&d);
                                    if !chunk.is_empty() {
                                        let _ = tx.send(Bytes::from(chunk)).await;
                                    }
                                }
                                CdpStreamEvent::TextDelta(d) => {
                                    let chunk = encoder.push_text_delta(&d);
                                    if !chunk.is_empty() {
                                        let _ = tx.send(Bytes::from(chunk)).await;
                                    }
                                }
                                CdpStreamEvent::Complete(_) => {}
                            }
                        }
                    }
                    break res.0;
                }
                _ = heartbeat.tick() => {
                    if route != WireRoute::Gemini {
                        if tx.send(Bytes::from_static(b": waiting\n\n")).await.is_err() {
                            return;
                        }
                    }
                }
            }
        };

        let blob = match outcome {
            Ok(env) => {
                if let Some(sid) = verified_session_id(&decision, &env).filter(|_| include_session_receipt) {
                    // Headers are already committed. An SSE comment carries the receipt
                    // only after successful verification, without changing protocol JSON.
                    if tx.send(Bytes::from(format!(": gwm-session-id {sid}\n\n"))).await.is_err() {
                        return;
                    }
                }
                if use_live_stream {
                    encoder.finish(&env)
                } else {
                    let rendered = render_json_with_options(route, &env, parse_tools_output);
                    encode_sse_blob(route, &rendered)
                }
            }
            Err(err) => {
                if use_live_stream {
                    encoder.encode_error(err.code)
                } else {
                    encode_sse_error(route, err.code)
                }
            }
        };
        if !blob.is_empty() {
            let _ = tx.send(Bytes::from(blob)).await;
        }
    });

    let body_stream = stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|chunk| (Ok::<Frame<Bytes>, Infallible>(Frame::data(chunk)), rx))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-store")
        .header("X-GW-Model", model_hdr)
        .header("X-GW-Mode", mode_hdr)
        .header("X-GW-Effort", effort_hdr)
        .body(StreamBody::new(body_stream).boxed())
        .unwrap()
}

/// Stateless JSON-RPC 2.0 `/mcp` endpoint matching `gateway.py::mcp`.
async fn handle_mcp(
    state: Arc<GatewayState>,
    body: Value,
    default_timeout: u64,
    server_timeout: u64,
    overrides: RequestOverrides,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response<RespBody> {
    let _permit = permit;
    let obj = match body {
        Value::Object(m) => m,
        _ => return error_response(&GwError::bad_request()),
    };
    if check_allowed_fields(&obj, &["jsonrpc", "method", "params", "id"]).is_err() {
        return error_response(&GwError::bad_request());
    }
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return error_response(&GwError::bad_request());
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return error_response(&GwError::bad_request());
    };
    if !obj.contains_key("id") {
        if method == "notifications/initialized" {
            return empty_response(StatusCode::ACCEPTED, &[]);
        }
        return error_response(&GwError::bad_request());
    }
    let id = obj.get("id").unwrap().clone();
    if !valid_rpc_id(&id) {
        return error_response(&GwError::bad_request());
    }
    let params = match obj.get("params") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
    };
    if let Some(meta) = params.get("_meta") {
        if !meta.is_object() {
            return rpc_error(id, -32602, INVALID_REQUEST);
        }
    }

    match method {
        "ping" => rpc_result(id, json!({})),
        "initialize" => {
            let version = match params.get("protocolVersion").and_then(Value::as_str) {
                Some(v) if !v.is_empty() => v,
                _ => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            if !params.get("capabilities").map(Value::is_object).unwrap_or(false) {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            let client_ok = params
                .get("clientInfo")
                .and_then(Value::as_object)
                .map(|c| {
                    c.get("name").and_then(Value::as_str).is_some()
                        && c.get("version").and_then(Value::as_str).is_some()
                })
                .unwrap_or(false);
            if !client_ok {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            let chosen = if MCP_VERSIONS.contains(&version) {
                version
            } else {
                MCP_VERSION
            };
            rpc_result(
                id,
                json!({
                    "protocolVersion": chosen,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "gemini_web_mcp", "version": "1"}
                }),
            )
        }
        "tools/list" => {
            if params.keys().any(|k| k != "_meta") {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            rpc_result(
                id,
                json!({
                    "tools": [{
                        "name": "gemini_ask",
                        "description": "Ask Gemini in a temporary chat, explicitly create a regular conversation saved in history, resume a session, or run a native task.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "prompt": {"type": "string", "minLength": 1, "maxLength": PROMPT_BYTES},
                                "model": {"type": "string", "enum": MODELS},
                                "effort": {"type": "string", "enum": EFFORTS,
                                           "description": "Fixed chat models support low, medium or high. Tasks use default. For gemini-auto use auto (or omit effort); the website selects the underlying model and thinking level."},
                                "mode": {"type": "string", "enum": ["chat", "regular", "session", "task", "auto"],
                                         "description": "Use chat for temporary conversation, regular to create a saved conversation, or session with session_id to resume one. Fixed models follow the configured default when mode is omitted. Auto mode uses task only when the prompt starts with [task] followed by whitespace and text."},
                                "session_id": {"type": "string", "description": "Existing conversation path for mode=session."},
                                "timeout_sec": {"type": "integer", "minimum": 1, "maximum": server_timeout, "default": default_timeout},
                                "expect_json_object": {"type": "boolean",
                                                       "description": "Require a single JSON object reply and retry malformed chat replies."}
                            },
                            "required": ["prompt", "model"],
                            "additionalProperties": false
                        }
                    }]
                }),
            )
        }
        "tools/call" => {
            if check_allowed_fields(&params, &["name", "arguments", "_meta"]).is_err() {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            if params.get("name").and_then(Value::as_str) != Some("gemini_ask") {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            let Some(args) = params.get("arguments").and_then(Value::as_object) else {
                return rpc_error(id, -32602, INVALID_REQUEST);
            };
            if check_allowed_fields(
                args,
                &["prompt", "model", "effort", "mode", "session_id", "timeout_sec", "expect_json_object"],
            )
            .is_err()
            {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            let Some(prompt) = args.get("prompt").and_then(Value::as_str) else {
                return rpc_error(id, -32602, INVALID_REQUEST);
            };
            let Some(raw_model) = args.get("model").and_then(Value::as_str) else {
                return rpc_error(id, -32602, INVALID_REQUEST);
            };
            if args.get("timeout_sec").and_then(Value::as_u64).is_some_and(|n| n > server_timeout) {
                return error_response(&GwError::bad_request());
            }
            let Ok(budget) = parse_tool_timeout(args.get("timeout_sec"), default_timeout, server_timeout) else {
                return rpc_error(id, -32602, INVALID_REQUEST);
            };
            let raw_mode = match args.get("mode") {
                None => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            let raw_effort = match args.get("effort") {
                None => None,
                Some(Value::String(s)) => Some(s.as_str()),
                Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            let mcp_expect_json = match args.get("expect_json_object") {
                None => None,
                Some(Value::Bool(b)) => Some(*b),
                Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            let normalized_session_id = match args.get("session_id") {
                None => None,
                Some(Value::String(s)) => match crate::cdp::normalize_session_path(s) {
                    Ok(p) => Some(p),
                    Err(_) => return rpc_error(id, -32602, INVALID_REQUEST),
                },
                Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            let expect_json_opt = mcp_expect_json.or(overrides.expect_json_object);
            let expect_json = expect_json_opt == Some(true);

            let resolved_mode_str = raw_mode.map(|mode| crate::protocol::resolve_mode(mode, prompt));
            let decision = match route_model(raw_model, resolved_mode_str, raw_effort) {
                Ok(d) => d,
                Err(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            if (decision.mode == "session") != normalized_session_id.is_some() {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            let mut worker_req = match validate_worker_request(
                prompt.to_string(),
                &decision.model,
                decision.effort,
                decision.mode,
                budget,
                expect_json,
            ) {
                Ok(r) => r,
                Err(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            worker_req.expect_json_object = expect_json_opt;
            worker_req.session_id = normalized_session_id;
            worker_req.first_signal_timeout_sec = overrides.first_signal_timeout_sec;
            worker_req.stalled_progress_timeout_sec = overrides.stalled_progress_timeout_sec;
            worker_req.max_retries = overrides.max_retries;

            let (outcome, _) = execute_with_dedup(
                &state,
                &decision,
                &worker_req,
                None,
                None,
                Duration::from_secs(budget),
                expect_json,
                None,
            )
            .await;
            match outcome {
                Ok(env) => {
                    let text = serde_json::to_string(&env.to_json_value()).unwrap_or_default();
                    rpc_result(
                        id,
                        json!({"content": [{"type": "text", "text": text}], "isError": false}),
                    )
                }
                Err(err) => rpc_result(
                    id,
                    json!({"content": [{"type": "text", "text": err.code}], "isError": true}),
                ),
            }
        }
        _ => rpc_error(id, -32601, PROTOCOL_ERROR),
    }
}

fn rpc_result(id: Value, result: Value) -> Response<RespBody> {
    json_response(
        StatusCode::OK,
        &json!({"jsonrpc": "2.0", "id": id, "result": result}),
        &[],
    )
}

fn rpc_error(id: Value, code: i64, message: &str) -> Response<RespBody> {
    json_response(
        StatusCode::OK,
        &json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}),
        &[("X-GW-Error-Tag", message)],
    )
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn local_memory_admission_matches_pool() {
    let cfg = GatewayConfig {
        workers: vec![],
        cdp_url: Some("http://127.0.0.1:9222".into()),
        slots: 1,
        warm_pool: false,
        tool_bridge: false,
        host: "127.0.0.1".into(),
        port: 0,
        timeout_sec: 30,
        token: "x".repeat(32),
        pace_file: None,
        allow_prompt_ref: None,
        dedup_window_sec: 0,
    };
    let state = GatewayState::build(cfg.clone(), 0).unwrap();
    assert_eq!(state.backend.worker_count(), 1);
    let _clients = state.capacity.clone().try_acquire_many_owned(5).unwrap();
    let WorkerBackend::LocalCdp(mut pool) = state.backend.clone() else {
        panic!("expected local CDP");
    };
    let dir = tempfile::tempdir().unwrap();
    pool.runtime_dir = dir.path().into();
    pool.login_lease_path = dir.path().join("login");
    pool.cdp_url.clear(); // Fail URL validation before any network I/O.
    let held = pool.acquire_slot(Duration::from_secs(1)).await.unwrap();
    assert!(matches!(pool.acquire_slot(Duration::ZERO).await, Err(e) if e == GwError::timeout()));
    let next = pool.acquire_slot(Duration::from_secs(2));
    tokio::pin!(next);
    assert!(futures_util::poll!(&mut next).is_pending());
    assert_eq!(pool.busy_count(), 1);
    drop(held);
    drop(next.await.unwrap());
    assert_eq!(pool.busy_count(), 0);
    let health = pool.probe_health().await;
    assert_eq!(health["totalSlots"], 1);
    assert_eq!(health["slots"].as_array().unwrap().len(), 1);

    let remote = GatewayConfig {
        workers: vec![std::env::current_exe().unwrap()],
        cdp_url: None,
        ..cfg
    };
    let remote = GatewayState::build(remote, 0).unwrap();
    assert_eq!(remote.capacity.available_permits(), 8);
    let _held = remote.capacity.acquire_many(8).await.unwrap();
    assert!(remote.capacity.clone().try_acquire_owned().is_err());
}
