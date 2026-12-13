//! High-performance async Rust loopback HTTP/SSE gateway built on Tokio + Hyper 1.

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

use crate::dedup::TaskDedupGuard;
use crate::framing::{frame_messages_with_identity, FramedPrompt, Message};
use crate::prompt_ref::{
    parse_prompt_ref, resolve_prompt_ref_parsed, validate_prompt_ref_dir, PROMPT_REF_PREFIX,
};
use crate::protocol::{
    check_allowed_fields, parse_strict_json, valid_maybe_text, valid_rpc_id, validate_token,
    validate_worker_request, GwError, WorkerEnvelope, WorkerRequest, EXECUTABLE, INVALID_REQUEST,
    LIMIT, MAX_TIMEOUT, MCP_VERSION, MCP_VERSIONS, PROMPT_BYTES, PROTOCOL_ERROR, REQUEST_BYTES,
    WORKER_FAILED,
};
use crate::routing::{advertised_models, route_model, RouteDecision};
use crate::slots::{run_worker_call, SlotPool};
use crate::sse::{encode_sse_blob, encode_sse_error, render_json, WireRoute};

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
    Mcp,
    Inference {
        route: WireRoute,
        profile: Profile,
        path_model: Option<String>,
    },
}

#[derive(Clone)]
pub struct GatewayConfig {
    pub workers: Vec<PathBuf>,
    pub host: String,
    pub port: u16,
    pub timeout_sec: u64,
    pub token: String,
    pub pace_file: Option<PathBuf>,
    pub allow_prompt_ref: Option<PathBuf>,
    pub dedup_window_sec: u64,
}

pub struct GatewayState {
    pub pool: SlotPool,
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
        let pool = SlotPool::new(cfg.workers, cfg.pace_file)?;
        let cap = pool.worker_count().max(8);
        let (shutdown_tx, _) = watch::channel(false);
        Ok(Arc::new(Self {
            pool,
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
    if !validate_token(&cfg.token) || !(1..=MAX_TIMEOUT).contains(&cfg.timeout_sec) {
        return Err(GwError::bad_request());
    }
    if let Some(ref dir) = cfg.allow_prompt_ref {
        validate_prompt_ref_dir(dir)?;
    }
    let ip = validate_loopback_host(&cfg.host)?;
    // Validate workers before binding the socket.
    let _ = crate::slots::validate_workers(&cfg.workers)?;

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
                conn_tasks.spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let st = st.clone();
                        async move { Ok::<_, Infallible>(handle_request(st, req).await) }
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
    state.pool.drain_reapers().await;
    state.pool.begin_shutdown();
    Ok(())
}

fn match_endpoint(path: &str) -> Option<ParsedEndpoint> {
    match path {
        "/healthz" => Some(ParsedEndpoint::Healthz),
        "/v1/models" | "/text/v1/models" | "/raw/v1/models" => Some(ParsedEndpoint::Models),
        "/mcp" => Some(ParsedEndpoint::Mcp),
        "/v1/chat/completions" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Chat,
            profile: Profile::Standard,
            path_model: None,
        }),
        "/v1/responses" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Responses,
            profile: Profile::Standard,
            path_model: None,
        }),
        "/text/v1/chat/completions" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Chat,
            profile: Profile::Text,
            path_model: None,
        }),
        "/text/v1/responses" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Responses,
            profile: Profile::Text,
            path_model: None,
        }),
        "/raw/v1/chat/completions" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Chat,
            profile: Profile::Raw,
            path_model: None,
        }),
        "/raw/v1/responses" => Some(ParsedEndpoint::Inference {
            route: WireRoute::Responses,
            profile: Profile::Raw,
            path_model: None,
        }),
        _ => {
            if let Some(model) = match_gemini_stream_path(path, "/v1beta/models/") {
                return Some(ParsedEndpoint::Inference {
                    route: WireRoute::Gemini,
                    profile: Profile::Text,
                    path_model: Some(model),
                });
            }
            if let Some(model) = match_gemini_stream_path(path, "/text/v1beta/models/") {
                return Some(ParsedEndpoint::Inference {
                    route: WireRoute::Gemini,
                    profile: Profile::Text,
                    path_model: Some(model),
                });
            }
            if let Some(model) = match_gemini_stream_path(path, "/raw/v1beta/models/") {
                return Some(ParsedEndpoint::Inference {
                    route: WireRoute::Gemini,
                    profile: Profile::Raw,
                    path_model: Some(model),
                });
            }
            if let Some(model) = match_vertex_path(path) {
                return Some(ParsedEndpoint::Inference {
                    route: WireRoute::Vertex,
                    profile: Profile::Standard,
                    path_model: Some(model),
                });
            }
            None
        }
    }
}

fn match_gemini_stream_path(path: &str, prefix: &str) -> Option<String> {
    let rest = path.strip_prefix(prefix)?;
    let model = rest.strip_suffix(":streamGenerateContent")?;
    if model.is_empty() || model.contains('/') {
        return None;
    }
    Some(model.to_string())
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
    let mut hdrs: Vec<(&str, &str)> = Vec::with_capacity(1 + extra_headers.len());
    hdrs.push(("X-GW-Error-Tag", err.code));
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

fn check_bearer_auth(req: &Request<Incoming>, token: &str, allow_goog_key: bool) -> Result<(), GwError> {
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
    } else {
        return Err(GwError::unauthorized());
    };

    let matched: bool = candidate.as_bytes().ct_eq(expected.as_bytes()).into();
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

fn parse_header_timeout(req: &Request<Incoming>, max_timeout: u64) -> Result<u64, GwError> {
    let vals: Vec<_> = req.headers().get_all("x-gw-timeout-sec").iter().collect();
    if vals.is_empty() {
        return Ok(max_timeout);
    }
    if vals.len() != 1 {
        return Err(GwError::bad_request());
    }
    let s = vals[0].to_str().map_err(|_| GwError::bad_request())?.trim();
    let parsed: u64 = s.parse().map_err(|_| GwError::bad_request())?;
    if parsed == 0 {
        return Err(GwError::bad_request());
    }
    Ok(parsed.min(max_timeout))
}

fn parse_header_expect_json(req: &Request<Incoming>) -> Result<bool, GwError> {
    let vals: Vec<_> = req.headers().get_all("x-gw-expect-json").iter().collect();
    if vals.is_empty() {
        return Ok(false);
    }
    if vals.len() != 1 {
        return Err(GwError::bad_request());
    }
    let s = vals[0].to_str().map_err(|_| GwError::bad_request())?.trim();
    match s.to_ascii_lowercase().as_str() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(GwError::bad_request()),
    }
}

async fn handle_request(state: Arc<GatewayState>, req: Request<Incoming>) -> Response<RespBody> {
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let method = req.method().clone();

    let Some(endpoint) = match_endpoint(&path) else {
        return error_response(&GwError::new(404, INVALID_REQUEST));
    };

    // Method check before body read (matches gateway.py 405 behavior).
    match (&endpoint, &method) {
        (ParsedEndpoint::Healthz | ParsedEndpoint::Models, &Method::GET) => {}
        (ParsedEndpoint::Mcp | ParsedEndpoint::Inference { .. }, &Method::POST) => {}
        _ => return empty_response(StatusCode::METHOD_NOT_ALLOWED, &[("X-GW-Error-Tag", INVALID_REQUEST)]),
    }

    // Loopback Host & Origin enforcement on every route.
    if let Err(err) = check_host_and_origin(&req, state.port) {
        // Keep exact auth-first precedence on inference/MCP routes (test_rejected_requests_do_not_run_worker).
        let allow_goog = matches!(
            endpoint,
            ParsedEndpoint::Inference {
                route: WireRoute::Gemini,
                ..
            }
        );
        if !matches!(endpoint, ParsedEndpoint::Healthz)
            && check_bearer_auth(&req, &state.token, allow_goog).is_err()
        {
            return error_response(&GwError::unauthorized());
        }
        return error_response(&err);
    }

    // GET /healthz (loopback-only status check).
    if matches!(endpoint, ParsedEndpoint::Healthz) {
        if !query.is_empty() {
            return error_response(&GwError::bad_request());
        }
        let body = json!({
            "status": "ok",
            "workers": state.pool.worker_count(),
            "slots_total": state.pool.worker_count(),
            "slots_busy": state.pool.busy_count(),
            "executable": EXECUTABLE,
            "version": env!("CARGO_PKG_VERSION"),
        });
        return json_response(StatusCode::OK, &body, &[]);
    }

    let allow_goog = matches!(
        endpoint,
        ParsedEndpoint::Inference {
            route: WireRoute::Gemini,
            ..
        }
    );
    if let Err(err) = check_bearer_auth(&req, &state.token, allow_goog) {
        return error_response(&err);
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

    let query_ok = query.is_empty() || (allow_goog && query == "alt=sse");
    if !query_ok
        || !parse_content_type_is_json(&req)
        || req.headers().contains_key(CONTENT_ENCODING)
    {
        return error_response(&GwError::bad_request());
    }

    let req_timeout_sec = match parse_header_timeout(&req, state.timeout_sec) {
        Ok(v) => v,
        Err(e) => return error_response(&e),
    };
    let expect_json = match parse_header_expect_json(&req) {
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

    // Concurrency admission semaphore (non-blocking -> 429 GW_LIMIT when saturated).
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
        ParsedEndpoint::Mcp => handle_mcp(state, parsed_json, req_timeout_sec, permit).await,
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
                expect_json,
                permit,
            )
            .await
        }
        ParsedEndpoint::Healthz | ParsedEndpoint::Models => unreachable!(),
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
    if arr.is_empty() {
        return Ok(String::new());
    }
    if arr.len() == 1 {
        let mut iter = arr.into_iter();
        let mut obj = match iter.next().unwrap() {
            Value::Object(m) => m,
            _ => return Err(GwError::bad_request()),
        };
        if let Some(kind) = expected_type {
            check_allowed_fields(&obj, &["type", "text"])?;
            if obj.get("type").and_then(Value::as_str) != Some(kind) {
                return Err(GwError::bad_request());
            }
        } else {
            check_allowed_fields(&obj, &["text"])?;
        }
        let s = match obj.remove("text") {
            Some(Value::String(s)) => s,
            _ => return Err(GwError::bad_request()),
        };
        if !valid_maybe_text(&s, PROMPT_BYTES, allow_blank) {
            return Err(GwError::bad_request());
        }
        return Ok(s);
    }
    let mut joined = String::new();
    for part in arr {
        let mut obj = match part {
            Value::Object(m) => m,
            _ => return Err(GwError::bad_request()),
        };
        if let Some(kind) = expected_type {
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
        joined.push_str(&t);
    }
    if !valid_maybe_text(&joined, PROMPT_BYTES, allow_blank) {
        return Err(GwError::bad_request());
    }
    Ok(joined)
}

fn strip_profile_fields(
    route: WireRoute,
    profile: Profile,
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
        if profile == Profile::Raw {
            for key in ["max_output_tokens", "temperature", "top_p", "metadata", "truncation", "user"] {
                obj.remove(key);
            }
        }
        if let Some(r) = obj.get_mut("reasoning") {
            let r_obj = r.as_object_mut().ok_or_else(GwError::bad_request)?;
            r_obj.remove("summary");
        }
        if let Some(Value::Array(items)) = obj.get_mut("input") {
            for item in items.iter_mut() {
                let m = item.as_object_mut().ok_or_else(GwError::bad_request)?;
                m.remove("id");
            }
        }
    } else {
        if let Some(so) = obj.remove("stream_options") {
            let so_obj = so.as_object().ok_or_else(GwError::bad_request)?;
            check_allowed_fields(so_obj, &["include_usage"])?;
        }
        obj.remove("max_completion_tokens");
        obj.remove("max_tokens");
        if profile == Profile::Raw {
            for key in ["temperature", "top_p", "metadata", "user", "n", "presence_penalty", "frequency_penalty"] {
                obj.remove(key);
            }
        }
    }
    Ok(None)
}

fn parse_openai_request(
    obj: &mut Map<String, Value>,
    responses: bool,
    profile: Profile,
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
    for item in arr {
        let mut m = match item {
            Value::Object(map) => map,
            _ => return Err(GwError::bad_request()),
        };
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
        let text = extract_text_parts_owned(content, Some(kind), blank_ok)?;
        messages.push(Message { role, text });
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
        let parts = m.remove("parts").ok_or_else(GwError::bad_request)?;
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

#[allow(clippy::too_many_arguments)]
async fn handle_inference(
    state: Arc<GatewayState>,
    route: WireRoute,
    profile: Profile,
    path_model: Option<String>,
    body: Value,
    req_timeout_sec: u64,
    expect_json: bool,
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

    let gemini_effort = match strip_profile_fields(route, profile, &mut obj) {
        Ok(e) => e,
        Err(e) => return error_response(&e),
    };

    let raw_profile = profile == Profile::Raw;
    let (raw_model, effort, mut framed, is_stream) = match route {
        WireRoute::Vertex | WireRoute::Gemini => {
            let m = match path_model {
                Some(m) => m,
                None => return error_response(&GwError::bad_request()),
            };
            let (model, content) = match parse_vertex_request(&mut obj, m, profile) {
                Ok(v) => v,
                Err(e) => return error_response(&e),
            };
            (model, gemini_effort, content, route == WireRoute::Gemini)
        }
        WireRoute::Chat | WireRoute::Responses => {
            match parse_openai_request(&mut obj, route == WireRoute::Responses, profile) {
                Ok(v) => v,
                Err(e) => return error_response(&e),
            }
        }
    };

    // Route model BEFORE resolving/unlinking sidecar prompt-ref files so bad models/conflicts
    // fail closed without permanently deleting the caller's sidecar file (P1-1).
    let decision: RouteDecision = match route_model(
        &raw_model,
        explicit_mode.as_deref(),
        effort.as_deref(),
    ) {
        Ok(d) => d,
        Err(e) => return error_response(&e),
    };

    // Opt-in `--allow-prompt-ref <dir>` sidecar resolution (ONLY on /raw/ routes).
    // Fail closed with 400 if a `/raw/` prompt carries `GW_PROMPT_REF:` while `--allow-prompt-ref` is unset.
    let mut existing_ref_sha: Option<String> = None;
    if raw_profile && !framed.is_multi_turn() {
        if let Some(ref allowed_dir) = state.allow_prompt_ref {
            let parsed_ref = match parse_prompt_ref(&framed.prompt) {
                Ok(p) => p.map(|r| (r.id.to_string(), r.sha256.to_string())),
                Err(e) => return error_response(&e),
            };
            if let Some((ref_id, ref_sha)) = parsed_ref {
                if decision.mode == "task"
                    && state.dedup.is_enabled()
                    && state
                        .dedup
                        .has_consumed_ref(&decision.model, &ref_id, &ref_sha)
                {
                    existing_ref_sha = Some(ref_sha);
                } else {
                    match resolve_prompt_ref_parsed(&ref_id, &ref_sha, allowed_dir) {
                        Ok(resolved) => {
                            if decision.mode == "task" && state.dedup.is_enabled() {
                                state
                                    .dedup
                                    .remember_ref(&decision.model, &ref_id, &ref_sha);
                            }
                            framed.prompt = resolved;
                        }
                        Err(e) => return error_response(&e),
                    }
                }
            }
        } else if framed.prompt.trim().starts_with(PROMPT_REF_PREFIX) {
            return error_response(&GwError::bad_request());
        }
    }

    let canonical_transcript = framed.canonical_transcript;
    let worker_req = match validate_worker_request(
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

    let timeout = Duration::from_secs(req_timeout_sec);
    if is_stream {
        return stream_inference(
            state,
            route,
            decision,
            worker_req,
            canonical_transcript,
            existing_ref_sha,
            timeout,
            expect_json,
            permit,
        );
    }

    let (outcome, dedup_hit) = execute_with_dedup(
        &state,
        &decision,
        &worker_req,
        canonical_transcript.as_deref(),
        existing_ref_sha.as_deref(),
        timeout,
        expect_json,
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
            let rendered = render_json(route, &env);
            let mut hdrs = Vec::with_capacity(4);
            hdrs.extend_from_slice(&route_hdrs);
            if dedup_hit {
                hdrs.push(("X-GW-Dedup", "hit"));
            }
            json_response(StatusCode::OK, &rendered, &hdrs)
        }
        Err(err) => error_response_with_headers(&err, &route_hdrs),
    }
}

async fn execute_with_dedup(
    state: &GatewayState,
    decision: &RouteDecision,
    worker_req: &WorkerRequest,
    canonical_transcript: Option<&str>,
    existing_ref_sha: Option<&str>,
    req_timeout: Duration,
    expect_json: bool,
) -> (Result<WorkerEnvelope, GwError>, bool) {
    if let Some(ref_sha) = existing_ref_sha {
        return state
            .dedup
            .await_existing(&decision.model, ref_sha, req_timeout, expect_json)
            .await;
    }
    if decision.mode == "task" && state.dedup.is_enabled() {
        let pool = state.pool.clone();
        // Run the shared detached worker with server max timeout so a short-budget owner
        // timing out never kills or broadcasts 504 to a longer-budget coalesced waiter.
        let mut shared_req = worker_req.clone();
        shared_req.timeout_sec = state.timeout_sec;
        let worker_budget = Duration::from_secs(state.timeout_sec);
        let dedup_key = match canonical_transcript {
            Some(canonical) => TaskDedupGuard::transcript_key(&decision.model, canonical),
            None => TaskDedupGuard::key(&decision.model, &worker_req.prompt),
        };
        state
            .dedup
            .execute_with_key(
                dedup_key,
                req_timeout,
                expect_json,
                move || async move { run_worker_call(&pool, &shared_req, worker_budget).await },
            )
            .await
    } else {
        (
            run_worker_call(&state.pool, worker_req, req_timeout).await,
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
    existing_ref_sha: Option<String>,
    timeout: Duration,
    expect_json: bool,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Response<RespBody> {
    let (tx, rx) = mpsc::channel::<Bytes>(32);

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
        let work_fut = execute_with_dedup(
            &state,
            &decision,
            &worker_req,
            canonical_transcript.as_deref(),
            existing_ref_sha.as_deref(),
            timeout,
            expect_json,
        );
        tokio::pin!(work_fut);

        let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
        // Send initial `: waiting` heartbeat immediately on non-Gemini routes (matches gateway.py).
        let outcome = loop {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    return;
                }
                _ = tx.closed() => {
                    // Client disconnected; dropping `work_fut` triggers ChildCleanupGuard -> kill-on-drop!
                    return;
                }
                res = &mut work_fut => {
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
                let rendered = render_json(route, &env);
                encode_sse_blob(route, &rendered)
            }
            Err(err) => encode_sse_error(route, err.code),
        };
        let _ = tx.send(Bytes::from(blob)).await;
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
    server_timeout: u64,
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
                        "description": "Default HTTP tasks may persist in Gemini history. Use mode=chat for a temporary conversation.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {
                                "prompt": {"type": "string", "minLength": 1, "maxLength": PROMPT_BYTES},
                                "model": {"type": "string", "enum": ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"]},
                                "effort": {"type": "string", "enum": ["low", "medium", "high", "default"],
                                           "description": "Tasks use default. Explicit low, medium or high selects temporary chat when mode is omitted."},
                                "mode": {"type": "string", "enum": ["chat", "task", "auto"], "default": "task",
                                         "description": "Native tasks may persist in Gemini. Auto uses task only when the prompt starts with [task] followed by whitespace and text."},
                                "timeout_sec": {"type": "integer", "minimum": 1, "maximum": server_timeout},
                                "expect_json_object": {"type": "boolean",
                                                       "description": "Require a single JSON object reply and retry malformed chat replies."}
                            },
                            "required": ["prompt", "model", "timeout_sec"],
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
                &["prompt", "model", "effort", "mode", "timeout_sec", "expect_json_object"],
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
            let Some(budget) = args.get("timeout_sec").and_then(Value::as_u64) else {
                return rpc_error(id, -32602, INVALID_REQUEST);
            };
            if budget == 0 {
                return rpc_error(id, -32602, INVALID_REQUEST);
            }
            if budget > server_timeout {
                return error_response(&GwError::bad_request());
            }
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
            let expect_json = match args.get("expect_json_object") {
                None => false,
                Some(Value::Bool(b)) => *b,
                Some(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };

            let resolved_mode_str = if raw_mode == Some("auto") {
                let is_auto_task = prompt.starts_with("[task]")
                    && prompt[6..]
                        .chars()
                        .next()
                        .map(|c| c.is_whitespace())
                        .unwrap_or(false)
                    && !prompt[6..].trim().is_empty();
                Some(if is_auto_task { "task" } else { "chat" })
            } else {
                raw_mode
            };

            let decision = match route_model(raw_model, resolved_mode_str, raw_effort) {
                Ok(d) => d,
                Err(_) => return rpc_error(id, -32602, INVALID_REQUEST),
            };
            let worker_req = match validate_worker_request(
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

            let (outcome, _) = execute_with_dedup(
                &state,
                &decision,
                &worker_req,
                None,
                None,
                Duration::from_secs(budget),
                expect_json,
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
