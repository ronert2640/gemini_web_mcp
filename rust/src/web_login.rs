//! Self-contained, zero-dependency, 15-minute auto-expiring Web Login bridge for `gwm login --web`.
//!
//! Uses Chrome DevTools Protocol (`Page.startScreencast` + `Input.dispatchMouseEvent` +
//! `Input.dispatchKeyEvent` + `Input.insertText`) directly over loopback CDP:
//! - Zero external tools (no x11vnc, no nginx, no noVNC, no X11 forwarding).
//! - Zero device-code copy-paste: protected by a one-time 192-bit cryptographic URL token.
//! - Zero cookie extraction: the human signs in interactively inside real Chrome.
//! - Binds strictly to loopback (`127.0.0.1`/`::1`) by default, or an explicit private LAN /
//!   Tailscale IP (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`); rejects `0.0.0.0` & public IPs.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::cdp::{list_targets, probe_cdp_version, CdpSession, GEMINI_APP_URL};
use crate::config::parse_cdp_url;
use crate::protocol::{GwError, BROWSER_UNAVAILABLE};
use crate::remote_mcp::generate_stealth_secret;

/// Validate web-login bind host: loopback OR RFC1918 private LAN OR RFC6598 CGNAT/Tailscale.
/// Rejects `0.0.0.0`, `::`, and all public internet IPs.
pub fn validate_web_login_host(host: &str) -> Result<IpAddr, GwError> {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    if unbracketed.eq_ignore_ascii_case("localhost") {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    }
    let ip: IpAddr = unbracketed.parse().map_err(|_| GwError::bad_request())?;
    if ip.is_unspecified() {
        return Err(GwError::bad_request());
    }
    if ip.is_loopback() {
        return Ok(ip);
    }
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            let is_private_lan = a == 10
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168);
            let is_cgnat_tailscale = a == 100 && (64..=127).contains(&b);
            if is_private_lan || is_cgnat_tailscale {
                Ok(ip)
            } else {
                Err(GwError::bad_request())
            }
        }
        IpAddr::V6(v6) => {
            // Unique Local IPv6 (fc00::/7)
            if (v6.segments()[0] & 0xfe00) == 0xfc00 {
                Ok(ip)
            } else {
                Err(GwError::bad_request())
            }
        }
    }
}

fn ct_eq_str(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoginShutdown {
    Running,
    Authenticated,
    Stopped,
}

/// Handle to a running temporary Web Login server.
pub struct RunningWebLogin {
    pub url: String,
    pub bind_addr: SocketAddr,
    pub token: String,
    shutdown_tx: watch::Sender<LoginShutdown>,
    active_clients: Arc<AtomicUsize>,
    verify_rx: Option<mpsc::UnboundedReceiver<()>>,
    server_task: tokio::task::JoinHandle<()>,
}

impl RunningWebLogin {
    pub fn take_verify_rx(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.verify_rx.take()
    }

    pub fn notify_authenticated(&self) {
        let _ = self.shutdown_tx.send(LoginShutdown::Authenticated);
    }

    pub async fn stop(self) {
        if *self.shutdown_tx.borrow() == LoginShutdown::Running {
            let _ = self.shutdown_tx.send(LoginShutdown::Stopped);
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
        while self.active_clients.load(Ordering::Acquire) > 0
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.server_task.abort();
    }
}

impl Drop for RunningWebLogin {
    fn drop(&mut self) {
        if *self.shutdown_tx.borrow() == LoginShutdown::Running {
            let _ = self.shutdown_tx.send(LoginShutdown::Stopped);
        }
        self.server_task.abort();
    }
}

/// URL that forces Google's interactive Account Chooser before returning to Gemini Web.
pub const GOOGLE_ACCOUNT_CHOOSER_URL: &str =
    "https://accounts.google.com/AccountChooser?continue=https://gemini.google.com/app";

/// Best-effort navigate the active Chrome login tab to Google's Account Chooser so
/// `gwm login --force` lands directly on account switching instead of closing on the old session.
pub async fn navigate_login_tab_to_account_chooser(cdp_url: &str) {
    let Ok((page_ws_url, _)) = resolve_login_page_ws(cdp_url).await else {
        return;
    };
    let Ok(session) = CdpSession::connect(&page_ws_url, Duration::from_secs(3)).await else {
        return;
    };
    let _ = session
        .send("Page.bringToFront", json!({}), Duration::from_secs(2))
        .await;
    let _ = session
        .send(
            "Page.navigate",
            json!({"url": GOOGLE_ACCOUNT_CHOOSER_URL}),
            Duration::from_secs(3),
        )
        .await;
    session.close();
}

/// Start the temporary one-click Web Login HTTP/WS server bound to `host:port`,
/// streaming a live interactive CDP viewport of Chrome (`cdp_url`).
pub async fn start_web_login_server(
    cdp_url: String,
    host: &str,
    port: u16,
    timeout_sec: u64,
) -> Result<RunningWebLogin, GwError> {
    let ip = validate_web_login_host(host)?;
    let _ = parse_cdp_url(&cdp_url)?;
    let listener = TcpListener::bind(SocketAddr::new(ip, port))
        .await
        .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
    let bind_addr = listener
        .local_addr()
        .map_err(|_| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
    let token = generate_stealth_secret();
    let host_disp = match bind_addr.ip() {
        IpAddr::V6(v6) => format!("[{v6}]"),
        IpAddr::V4(v4) => v4.to_string(),
    };
    let url = format!("http://{host_disp}:{}/login/{token}", bind_addr.port());
    let (shutdown_tx, mut shutdown_rx) = watch::channel(LoginShutdown::Running);
    let (verify_tx, verify_rx) = mpsc::unbounded_channel::<()>();

    let token_arc = Arc::new(token.clone());
    let cdp_arc = Arc::new(cdp_url);
    let sd_rx_clone = shutdown_rx.clone();
    let active_clients = Arc::new(AtomicUsize::new(0));
    let active_clients_srv = Arc::clone(&active_clients);

    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() != LoginShutdown::Running {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let Ok((stream, _)) = accept else { break };
                    let tok = Arc::clone(&token_arc);
                    let cdp = Arc::clone(&cdp_arc);
                    let sd = sd_rx_clone.clone();
                    let vtx = verify_tx.clone();
                    let ac = Arc::clone(&active_clients_srv);
                    tokio::spawn(async move {
                        handle_conn(stream, bind_addr, tok, cdp, timeout_sec, sd, vtx, ac).await;
                    });
                }
            }
        }
    });

    Ok(RunningWebLogin {
        url,
        bind_addr,
        token,
        shutdown_tx,
        active_clients,
        verify_rx: Some(verify_rx),
        server_task,
    })
}

async fn write_404(stream: &mut TcpStream) {
    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn is_allowed_web_login_host(req_host: &str, bind_addr: SocketAddr) -> bool {
    let port = bind_addr.port();
    let expected_bind = match bind_addr.ip() {
        IpAddr::V6(v6) => format!("[{v6}]:{port}"),
        IpAddr::V4(v4) => format!("{v4}:{port}"),
    };
    if req_host.eq_ignore_ascii_case(&expected_bind) {
        return true;
    }
    if bind_addr.ip().is_loopback() {
        let allowed_loopback = [
            format!("127.0.0.1:{port}"),
            format!("localhost:{port}"),
            format!("[::1]:{port}"),
        ];
        return allowed_loopback
            .iter()
            .any(|h| req_host.eq_ignore_ascii_case(h));
    }
    false
}

/// Peek complete HTTP request headers (up to 16 KiB) without consuming bytes from the socket,
/// so WebSocket upgrades can still be handed directly to `tokio_tungstenite::accept_async`.
async fn peek_http_headers(stream: &TcpStream) -> Option<String> {
    let mut buf = vec![0u8; 16_384];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return None;
        }
        let n = match tokio::time::timeout(rem, stream.peek(&mut buf)).await {
            Ok(Ok(0)) => return None,
            Ok(Ok(n)) => n,
            _ => return None,
        };
        if let Some(pos) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
            return std::str::from_utf8(&buf[..pos + 4])
                .ok()
                .map(|s| s.to_string());
        }
        if n >= buf.len() {
            // Headers exceed 16 KiB cap.
            return None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    bind_addr: SocketAddr,
    token: Arc<String>,
    cdp_url: Arc<String>,
    timeout_sec: u64,
    shutdown_rx: watch::Receiver<LoginShutdown>,
    verify_tx: mpsc::UnboundedSender<()>,
    active_clients: Arc<AtomicUsize>,
) {
    let Some(head) = peek_http_headers(&stream).await else {
        write_404(&mut stream).await;
        return;
    };
    let mut lines = head.split("\r\n");
    let first_line = lines.next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_path = parts.next().unwrap_or("");
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut req_host: Option<String> = None;
    let mut req_origin: Option<String> = None;
    let mut has_ws_upgrade = false;
    let mut has_conn_upgrade = false;
    let mut duplicate_hdr = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        let Some((k, v)) = line.split_once(':') else {
            duplicate_hdr = true;
            break;
        };
        let k = k.trim();
        let v = v.trim();
        if k.eq_ignore_ascii_case("host") {
            if req_host.is_some() {
                duplicate_hdr = true;
                break;
            }
            req_host = Some(v.to_ascii_lowercase());
        } else if k.eq_ignore_ascii_case("origin") {
            if req_origin.is_some() {
                duplicate_hdr = true;
                break;
            }
            req_origin = Some(v.to_ascii_lowercase());
        } else if k.eq_ignore_ascii_case("upgrade") {
            if v.split(',').any(|t| t.trim().eq_ignore_ascii_case("websocket")) {
                has_ws_upgrade = true;
            }
        } else if k.eq_ignore_ascii_case("connection") {
            if v.split(',').any(|t| t.trim().eq_ignore_ascii_case("upgrade")) {
                has_conn_upgrade = true;
            }
        }
    }

    let drain_and_404 = |s: TcpStream| async move {
        let mut s = s;
        let mut drain = [0u8; 4096];
        let _ = tokio::time::timeout(Duration::from_millis(50), s.read(&mut drain)).await;
        write_404(&mut s).await;
    };

    if duplicate_hdr || method != "GET" {
        drain_and_404(stream).await;
        return;
    }
    let Some(host_val) = req_host else {
        drain_and_404(stream).await;
        return;
    };
    if !is_allowed_web_login_host(&host_val, bind_addr) {
        drain_and_404(stream).await;
        return;
    }

    let is_ws = has_ws_upgrade && has_conn_upgrade;
    let expected_login = format!("/login/{}", token.as_str());
    let expected_ws = format!("/ws/{}", token.as_str());

    if is_ws && ct_eq_str(path, &expected_ws) {
        // Strict CSWSH defense: require Origin header matching validated Host.
        let origin_ok = req_origin
            .as_deref()
            .and_then(|o| o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")))
            .map(|oh| oh == host_val)
            .unwrap_or(false);
        if !origin_ok {
            drain_and_404(stream).await;
            return;
        }
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        bridge_ws_to_cdp(ws, &cdp_url, shutdown_rx, verify_tx, active_clients).await;
        return;
    }

    let mut drain = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_millis(50), stream.read(&mut drain)).await;

    if !is_ws && ct_eq_str(path, &expected_login) {
        let html = render_login_html(&token, timeout_sec);
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Cache-Control: no-store\r\n\
             X-Frame-Options: DENY\r\n\
             Content-Security-Policy: frame-ancestors 'none'\r\n\
             Referrer-Policy: no-referrer\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{}",
            html.len(),
            html
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    } else {
        write_404(&mut stream).await;
    }
}

/// Resolve or open a Gemini page target WebSocket URL on loopback CDP.
/// Returns `(page_ws_url, needs_navigate_to_gemini)`.
async fn resolve_login_page_ws(cdp_url: &str) -> Result<(String, bool), GwError> {
    let ep = parse_cdp_url(cdp_url)?;
    let ws_prefix = format!("ws://{}/", ep.ws_host);
    if let Ok(targets) = list_targets(&ep, Duration::from_secs(3)).await {
        // Prefer an existing accounts.google.com or gemini.google.com page tab.
        for pref in ["https://accounts.google.com/", "https://gemini.google.com/"] {
            for t in &targets {
                if t.get("type").and_then(Value::as_str) == Some("page")
                    && t.get("url")
                        .and_then(Value::as_str)
                        .map(|u| u.starts_with(pref))
                        .unwrap_or(false)
                {
                    if let Some(ws) = t.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                        if ws.starts_with(&ws_prefix) {
                            return Ok((ws.to_string(), false));
                        }
                    }
                }
            }
        }
        // Otherwise pick the first available page tab and navigate it to Gemini.
        for t in &targets {
            if t.get("type").and_then(Value::as_str) == Some("page") {
                if let Some(ws) = t.get("webSocketDebuggerUrl").and_then(Value::as_str) {
                    if ws.starts_with(&ws_prefix) {
                        return Ok((ws.to_string(), true));
                    }
                }
            }
        }
    }

    // No page target exists yet: create one via browser WebSocket.
    let ver = probe_cdp_version(cdp_url, Duration::from_secs(3)).await?;
    let ws_browser = ver
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .filter(|u| u.starts_with(&ws_prefix))
        .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
    let browser = CdpSession::connect(ws_browser, Duration::from_secs(3)).await?;
    let created = browser
        .send(
            "Target.createTarget",
            json!({"url": GEMINI_APP_URL}),
            Duration::from_secs(4),
        )
        .await?;
    browser.close();
    let tid = created
        .get("targetId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .ok_or_else(|| GwError::bad_gateway(BROWSER_UNAVAILABLE))?;
    Ok((format!("ws://{}/devtools/page/{tid}", ep.ws_host), false))
}

/// Extract the CSS visual viewport size `(css_w, css_h)` from a CDP `Page.getLayoutMetrics`
/// result. On HiDPI / zoomed Chrome instances (e.g. `devicePixelRatio = 2`, `zoom = 2`),
/// `Page.screencastFrame` reports physical pixels (`1280x900`) while `Input.dispatchMouseEvent`
/// expects CSS viewport pixels (`640x450`).
pub fn extract_css_viewport(metrics: &Value) -> Option<(f64, f64)> {
    for (pw, ph) in [
        ("/cssVisualViewport/clientWidth", "/cssVisualViewport/clientHeight"),
        ("/cssLayoutViewport/clientWidth", "/cssLayoutViewport/clientHeight"),
    ] {
        if let (Some(w), Some(h)) = (
            metrics.pointer(pw).and_then(Value::as_f64),
            metrics.pointer(ph).and_then(Value::as_f64),
        ) {
            if w > 0.0 && h > 0.0 {
                return Some((w, h));
            }
        }
    }
    if let (Some(w), Some(h)) = (
        metrics
            .pointer("/visualViewport/clientWidth")
            .and_then(Value::as_f64),
        metrics
            .pointer("/visualViewport/clientHeight")
            .and_then(Value::as_f64),
    ) {
        let zoom = metrics
            .pointer("/visualViewport/zoom")
            .and_then(Value::as_f64)
            .filter(|z| *z > 0.0)
            .unwrap_or(1.0);
        if w > 0.0 && h > 0.0 {
            return Some((w / zoom, h / zoom));
        }
    }
    None
}

struct ActiveClientGuard(Arc<AtomicUsize>);

impl Drop for ActiveClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

async fn bridge_ws_to_cdp(
    ws: tokio_tungstenite::WebSocketStream<TcpStream>,
    cdp_url: &str,
    mut shutdown_rx: watch::Receiver<LoginShutdown>,
    verify_tx: mpsc::UnboundedSender<()>,
    active_clients: Arc<AtomicUsize>,
) {
    active_clients.fetch_add(1, Ordering::AcqRel);
    let client_guard = ActiveClientGuard(active_clients);
    let (mut browser_tx, mut browser_rx) = ws.split();

    let (page_ws_url, needs_nav) = match resolve_login_page_ws(cdp_url).await {
        Ok(u) => u,
        Err(_) => {
            let _ = browser_tx
                .send(WsMsg::Text(
                    json!({"type": "error", "message": "Chrome CDP 不可达，请确认本机浏览器正在运行"}).to_string().into(),
                ))
                .await;
            return;
        }
    };

    let Ok((cdp_ws, _)) =
        tokio::time::timeout(Duration::from_secs(5), tokio_tungstenite::connect_async(&page_ws_url))
            .await
            .unwrap_or_else(|_| Err(tokio_tungstenite::tungstenite::Error::ConnectionClosed))
    else {
        let _ = browser_tx
            .send(WsMsg::Text(
                json!({"type": "error", "message": "无法连接 Chrome 页面 WebSocket"}).to_string().into(),
            ))
            .await;
        return;
    };

    let (mut cdp_tx, mut cdp_rx) = cdp_ws.split();
    let (cdp_cmd_tx, mut cdp_cmd_rx) = mpsc::unbounded_channel::<String>();
    let (to_browser_tx, mut to_browser_rx) = broadcast::channel::<String>(32);

    let mut next_id = 1u64;
    let mut send_cdp = |method: &str, params: Value| {
        let id = next_id;
        next_id += 1;
        let _ = cdp_cmd_tx.send(json!({"id": id, "method": method, "params": params}).to_string());
    };

    send_cdp("Page.enable", json!({}));
    // Focus & foreground the real Chrome tab once on connect so clicks work cleanly.
    send_cdp("Page.bringToFront", json!({}));
    if needs_nav {
        send_cdp("Page.navigate", json!({"url": GEMINI_APP_URL}));
    }
    // Query CSS visual viewport immediately so HiDPI / zoomed Chrome coordinates map 1:1.
    let _ = cdp_cmd_tx.send(
        json!({"id": 2_000_000u64, "method": "Page.getLayoutMetrics", "params": {}}).to_string(),
    );
    send_cdp(
        "Page.startScreencast",
        json!({"format": "jpeg", "quality": 80, "maxWidth": 1440, "maxHeight": 1000, "everyNthFrame": 1}),
    );

    // Writer task to CDP
    let cdp_writer = tokio::spawn(async move {
        while let Some(msg) = cdp_cmd_rx.recv().await {
            if cdp_tx.send(WsMsg::Text(msg.into())).await.is_err() {
                break;
            }
        }
    });

    // Reader task from CDP -> browser frames + immediate screencast ACK + CSS viewport tracking.
    // Moving `to_browser_tx` into `cdp_reader` ensures `to_browser_rx` closes immediately if CDP drops.
    let ack_tx = cdp_cmd_tx.clone();
    let frame_tx = to_browser_tx;
    let cdp_reader = tokio::spawn(async move {
        let mut ack_id = 1_000_000u64;
        let mut metrics_id = 2_000_001u64;
        let mut css_vp: Option<(f64, f64)> = None;
        let mut last_dev_dims: Option<(i64, i64)> = None;
        while let Some(Ok(frame)) = cdp_rx.next().await {
            let WsMsg::Text(txt) = frame else { continue };
            let Ok(val) = serde_json::from_str::<Value>(&txt) else {
                continue;
            };
            // Capture Page.getLayoutMetrics responses (IDs >= 2_000_000).
            if let Some(resp_id) = val.get("id").and_then(Value::as_u64) {
                if resp_id >= 2_000_000 {
                    if let Some(res) = val.get("result") {
                        if let Some((cw, ch)) = extract_css_viewport(res) {
                            css_vp = Some((cw, ch));
                            let _ = frame_tx.send(
                                json!({"type": "metrics", "cssW": cw, "cssH": ch}).to_string(),
                            );
                        }
                    }
                    continue;
                }
            }
            match val.get("method").and_then(Value::as_str) {
                Some("Page.frameNavigated") | Some("Page.frameResized") => {
                    metrics_id += 1;
                    let _ = ack_tx.send(
                        json!({"id": metrics_id, "method": "Page.getLayoutMetrics", "params": {}})
                            .to_string(),
                    );
                }
                Some("Page.screencastFrame") => {
                    if let Some(params) = val.get("params") {
                        if let Some(sid) = params.get("sessionId").and_then(Value::as_i64) {
                            ack_id += 1;
                            let _ = ack_tx.send(
                                json!({
                                    "id": ack_id,
                                    "method": "Page.screencastFrameAck",
                                    "params": {"sessionId": sid}
                                })
                                .to_string(),
                            );
                        }
                        if let Some(data) = params.get("data").and_then(Value::as_str) {
                            let w = params
                                .pointer("/metadata/deviceWidth")
                                .and_then(Value::as_f64)
                                .unwrap_or(1280.0);
                            let h = params
                                .pointer("/metadata/deviceHeight")
                                .and_then(Value::as_f64)
                                .unwrap_or(900.0);
                            let cur_dev = (w.round() as i64, h.round() as i64);
                            if last_dev_dims != Some(cur_dev) || css_vp.is_none() {
                                last_dev_dims = Some(cur_dev);
                                metrics_id += 1;
                                let _ = ack_tx.send(
                                    json!({"id": metrics_id, "method": "Page.getLayoutMetrics", "params": {}})
                                        .to_string(),
                                );
                            }
                            let (cw, ch) = css_vp.unwrap_or((w, h));
                            let _ = frame_tx.send(
                                json!({"type": "frame", "data": data, "w": w, "h": h, "cssW": cw, "cssH": ch})
                                    .to_string(),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    });

    // Main loop: forward browser input -> CDP & frames -> browser
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                let state = *shutdown_rx.borrow();
                match state {
                    LoginShutdown::Authenticated => {
                        let _ = browser_tx.send(WsMsg::Text(
                            json!({"type": "authenticated", "message": "登录成功！临时登录链接已自动关闭。"}).to_string().into()
                        )).await;
                        let _ = browser_tx.flush().await;
                        let _ = browser_tx.close().await;
                        break;
                    }
                    LoginShutdown::Stopped => {
                        let _ = browser_tx.send(WsMsg::Text(
                            json!({"type": "closed", "message": "临时登录链接已超时或手动关闭。"}).to_string().into()
                        )).await;
                        let _ = browser_tx.flush().await;
                        let _ = browser_tx.close().await;
                        break;
                    }
                    LoginShutdown::Running => {}
                }
            }
            frame = to_browser_rx.recv() => {
                match frame {
                    Ok(txt) => {
                        if browser_tx.send(WsMsg::Text(txt.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = browser_rx.next() => {
                let Some(Ok(msg)) = incoming else { break };
                let WsMsg::Text(txt) = msg else { continue };
                let Ok(ev) = serde_json::from_str::<Value>(&txt) else { continue };
                match ev.get("type").and_then(Value::as_str) {
                    Some("mouse") => {
                        let action = ev.get("action").and_then(Value::as_str).unwrap_or("mouseMoved");
                        let x = ev.get("x").and_then(Value::as_f64).unwrap_or(0.0);
                        let y = ev.get("y").and_then(Value::as_f64).unwrap_or(0.0);
                        let button = ev.get("button").and_then(Value::as_str).unwrap_or("none");
                        let buttons = ev.get("buttons").and_then(Value::as_i64).unwrap_or(0);
                        let click_count = ev.get("clickCount").and_then(Value::as_i64).unwrap_or(0);
                        let modifiers = ev.get("modifiers").and_then(Value::as_i64).unwrap_or(0);
                        let dx = ev.get("deltaX").and_then(Value::as_f64).unwrap_or(0.0);
                        let dy = ev.get("deltaY").and_then(Value::as_f64).unwrap_or(0.0);
                        // Move pointer to exact CSS coordinates right before mousePressed
                        // (without calling Page.bringToFront on every click, which can blur popovers).
                        if action == "mousePressed" {
                            send_cdp(
                                "Input.dispatchMouseEvent",
                                json!({
                                    "type": "mouseMoved",
                                    "x": x,
                                    "y": y,
                                    "button": "none",
                                    "buttons": 0,
                                    "modifiers": modifiers,
                                    "pointerType": "mouse",
                                }),
                            );
                        }
                        let mut p = json!({
                            "type": action,
                            "x": x,
                            "y": y,
                            "button": button,
                            "buttons": buttons,
                            "clickCount": click_count,
                            "modifiers": modifiers,
                            "pointerType": "mouse",
                        });
                        if action == "mouseWheel" {
                            p["deltaX"] = json!(dx);
                            p["deltaY"] = json!(dy);
                        }
                        send_cdp("Input.dispatchMouseEvent", p);
                    }
                    Some("key") => {
                        let action = ev.get("action").and_then(Value::as_str).unwrap_or("keyDown");
                        let key = ev.get("key").and_then(Value::as_str).unwrap_or("");
                        let code = ev.get("code").and_then(Value::as_str).unwrap_or("");
                        let vk = ev.get("keyCode").and_then(Value::as_i64).unwrap_or(0);
                        let modifiers = ev.get("modifiers").and_then(Value::as_i64).unwrap_or(0);
                        let mut p = json!({
                            "type": action,
                            "key": key,
                            "code": code,
                            "windowsVirtualKeyCode": vk,
                            "nativeVirtualKeyCode": vk,
                            "modifiers": modifiers,
                        });
                        if let Some(t) = ev.get("text").and_then(Value::as_str) {
                            if !t.is_empty() && action == "keyDown" {
                                p["text"] = json!(t);
                            }
                        }
                        send_cdp("Input.dispatchKeyEvent", p);
                    }
                    Some("insertText") => {
                        if let Some(t) = ev.get("text").and_then(Value::as_str) {
                            if !t.is_empty() && t.len() <= 4096 {
                                send_cdp("Input.insertText", json!({"text": t}));
                            }
                        }
                    }
                    Some("nav") => match ev.get("action").and_then(Value::as_str) {
                        Some("reload") => send_cdp("Page.reload", json!({})),
                        Some("gemini") => send_cdp("Page.navigate", json!({"url": GEMINI_APP_URL})),
                        Some("switchAccount") => send_cdp(
                            "Page.navigate",
                            json!({"url": GOOGLE_ACCOUNT_CHOOSER_URL}),
                        ),
                        Some("back") => send_cdp("Runtime.evaluate", json!({"expression": "history.back()"})),
                        _ => {}
                    },
                    Some("verify") => {
                        let _ = verify_tx.send(());
                    }
                    _ => {}
                }
            }
        }
    }

    drop(browser_tx);
    drop(client_guard);
    send_cdp("Page.stopScreencast", json!({}));
    cdp_reader.abort();
    drop(cdp_cmd_tx);
    let _ = tokio::time::timeout(Duration::from_millis(300), cdp_writer).await;
}

fn render_login_html(token: &str, timeout_sec: u64) -> String {
    format!(
        r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>gwm 临时登录 — Gemini Web</title>
<style>
  * {{ box-sizing: border-box; }}
  body {{ margin: 0; background: #111317; color: #f3f4f6; font: 13px/1.4 system-ui, -apple-system, sans-serif; display: flex; flex-direction: column; height: 100vh; overflow: hidden; }}
  .bar {{ display: flex; align-items: center; gap: 8px; padding: 8px 12px; background: #1c1f26; border-bottom: 1px solid #2e333d; flex-wrap: wrap; }}
  .title {{ font-weight: 600; margin-right: 6px; }}
  .status {{ font-size: 12px; color: #9ca3af; margin-right: auto; }}
  .status.ok {{ color: #34d399; font-weight: 600; }}
  .status.err {{ color: #f87171; }}
  button {{ background: #2b313c; color: #f3f4f6; border: 1px solid #3f4756; border-radius: 6px; padding: 5px 10px; cursor: pointer; font-size: 12px; }}
  button:hover {{ background: #384050; }}
  button.primary {{ background: #2563eb; border-color: #2563eb; }}
  button.okbtn {{ background: #059669; border-color: #059669; }}
  input {{ background: #111317; color: #f3f4f6; border: 1px solid #3f4756; border-radius: 6px; padding: 5px 8px; width: 220px; font-size: 12px; }}
  .stage {{ flex: 1; display: flex; align-items: center; justify-content: center; overflow: hidden; padding: 8px; min-height: 0; }}
  .frame-wrap {{ border: 1px solid #2e333d; border-radius: 6px; overflow: hidden; line-height: 0; background: #000; }}
  canvas {{ display: block; border: 0; padding: 0; margin: 0; outline: none; cursor: default; }}
</style>
</head>
<body>
  <div class="bar">
    <span class="title">gwm 临时登录</span>
    <span id="status" class="status">正在连接 Chrome…</span>
    <button id="backBtn" type="button">后退</button>
    <button id="reloadBtn" type="button">刷新</button>
    <button id="geminiBtn" type="button">Gemini 主页</button>
    <button id="switchBtn" class="primary" type="button">切换 Google 账号</button>
    <button id="doneBtn" class="okbtn" type="button">完成登录并关闭</button>
    <input id="pasteInput" type="text" placeholder="在此粘贴邮箱/密码/验证码后点输入">
    <button id="pasteBtn" type="button">输入到页面</button>
  </div>
  <div class="stage" id="stage">
    <div class="frame-wrap">
      <canvas id="screen" width="1280" height="900" tabindex="0"></canvas>
    </div>
  </div>
  <script>
    const TOKEN = "{token}";
    let rem = {timeout_sec};
    const stage = document.getElementById("stage");
    const canvas = document.getElementById("screen");
    const ctx = canvas.getContext("2d");
    const statusEl = document.getElementById("status");
    const pasteInput = document.getElementById("pasteInput");
    // Exact CSS viewport dimensions expected by CDP Input.dispatchMouseEvent (distinct from HiDPI screenshot pixels).
    let cssW = 1280, cssH = 900;
    let imgW = 1280, imgH = 900;
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = new WebSocket(`${{proto}}//${{location.host}}/ws/${{TOKEN}}`);

    const fitCanvas = () => {{
      const availW = Math.max(100, stage.clientWidth - 20);
      const availH = Math.max(100, stage.clientHeight - 20);
      const scale = Math.min(availW / imgW, availH / imgH, 1);
      canvas.style.width = `${{Math.round(imgW * scale)}}px`;
      canvas.style.height = `${{Math.round(imgH * scale)}}px`;
    }};
    window.addEventListener("resize", fitCanvas);
    fitCanvas();

    const fmt = (s) => `${{Math.floor(s/60)}}:${{String(s%60).padStart(2,"0")}}`;
    const updateStatus = () => {{
      if (!statusEl.classList.contains("ok") && !statusEl.classList.contains("err")) {{
        statusEl.textContent = `已连接 Chrome (${{Math.round(cssW)}}×${{Math.round(cssH)}}) · 剩余 ${{fmt(rem)}}`;
      }}
    }};
    const timer = setInterval(() => {{
      if (rem > 0) rem -= 1;
      updateStatus();
    }}, 1000);

    ws.onopen = () => {{
      updateStatus();
      canvas.focus();
    }};
    ws.onmessage = (e) => {{
      const msg = JSON.parse(e.data);
      if (msg.type === "metrics") {{
        if (msg.cssW > 0 && msg.cssH > 0) {{
          cssW = msg.cssW;
          cssH = msg.cssH;
          updateStatus();
        }}
      }} else if (msg.type === "frame") {{
        let cssChanged = false;
        if (msg.cssW > 0 && msg.cssH > 0) {{
          cssChanged = cssW !== msg.cssW || cssH !== msg.cssH;
          cssW = msg.cssW;
          cssH = msg.cssH;
        }} else if (msg.w > 0 && msg.h > 0) {{
          cssChanged = cssW !== msg.w || cssH !== msg.h;
          cssW = msg.w;
          cssH = msg.h;
        }}
        if (cssChanged) updateStatus();
        const img = new Image();
        img.onload = () => {{
          const nw = img.naturalWidth || Math.round(msg.w || 1280);
          const nh = img.naturalHeight || Math.round(msg.h || 900);
          if (canvas.width !== nw || canvas.height !== nh) {{
            canvas.width = nw;
            canvas.height = nh;
            imgW = nw;
            imgH = nh;
            fitCanvas();
          }}
          ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
        }};
        img.src = "data:image/jpeg;base64," + msg.data;
      }} else if (msg.type === "authenticated") {{
        clearInterval(timer);
        statusEl.className = "status ok";
        statusEl.textContent = msg.message || "登录成功！临时链接已关闭。";
      }} else if (msg.type === "closed") {{
        clearInterval(timer);
        statusEl.className = "status err";
        statusEl.textContent = msg.message || "临时登录链接已超时或关闭。";
      }} else if (msg.type === "error") {{
        statusEl.className = "status err";
        statusEl.textContent = msg.message || "连接错误";
      }}
    }};
    ws.onclose = () => {{
      clearInterval(timer);
      if (!statusEl.classList.contains("ok") && !statusEl.classList.contains("err")) {{
        statusEl.textContent = "连接已关闭（如已登录完成可直接关闭此页面）";
      }}
    }};

    const send = (obj) => {{ if (ws.readyState === 1) ws.send(JSON.stringify(obj)); }};
    const coords = (e) => {{
      const r = canvas.getBoundingClientRect();
      if (!r.width || !r.height) return {{ x: 0, y: 0 }};
      const nx = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
      const ny = Math.max(0, Math.min(1, (e.clientY - r.top) / r.height));
      return {{
        x: Math.round(nx * cssW * 10) / 10,
        y: Math.round(ny * cssH * 10) / 10,
      }};
    }};
    const btnName = (b) => b === 2 ? "right" : b === 1 ? "middle" : "left";
    const mods = (e) => (e.altKey?1:0)|(e.ctrlKey?2:0)|(e.metaKey?4:0)|(e.shiftKey?8:0);
    let lastMove = 0;

    canvas.addEventListener("mousedown", (e) => {{
      e.preventDefault(); canvas.focus();
      const {{x, y}} = coords(e);
      send({{type: "mouse", action: "mousePressed", x, y, button: btnName(e.button), buttons: e.buttons || 1, clickCount: e.detail || 1, modifiers: mods(e)}});
    }});
    canvas.addEventListener("mouseup", (e) => {{
      e.preventDefault();
      const {{x, y}} = coords(e);
      send({{type: "mouse", action: "mouseReleased", x, y, button: btnName(e.button), buttons: 0, clickCount: e.detail || 1, modifiers: mods(e)}});
    }});
    canvas.addEventListener("mousemove", (e) => {{
      const now = Date.now();
      if (now - lastMove < 32 && !e.buttons) return;
      lastMove = now;
      const {{x, y}} = coords(e);
      send({{type: "mouse", action: "mouseMoved", x, y, button: e.buttons ? btnName(e.button) : "none", buttons: e.buttons || 0, clickCount: 0, modifiers: mods(e)}});
    }});
    canvas.addEventListener("wheel", (e) => {{
      e.preventDefault();
      const {{x, y}} = coords(e);
      send({{type: "mouse", action: "mouseWheel", x, y, deltaX: e.deltaX, deltaY: e.deltaY, modifiers: mods(e)}});
    }}, {{passive: false}});
    canvas.addEventListener("contextmenu", (e) => e.preventDefault());

    canvas.addEventListener("keydown", (e) => {{
      e.preventDefault();
      const text = e.key.length === 1 && !e.ctrlKey && !e.metaKey ? e.key : "";
      send({{type: "key", action: "keyDown", key: e.key, code: e.code, keyCode: e.keyCode || 0, modifiers: mods(e), text}});
    }});
    canvas.addEventListener("keyup", (e) => {{
      e.preventDefault();
      send({{type: "key", action: "keyUp", key: e.key, code: e.code, keyCode: e.keyCode || 0, modifiers: mods(e)}});
    }});

    document.getElementById("backBtn").onclick = () => send({{type: "nav", action: "back"}});
    document.getElementById("reloadBtn").onclick = () => send({{type: "nav", action: "reload"}});
    document.getElementById("geminiBtn").onclick = () => send({{type: "nav", action: "gemini"}});
    document.getElementById("switchBtn").onclick = () => send({{type: "nav", action: "switchAccount"}});
    document.getElementById("doneBtn").onclick = () => {{
      statusEl.textContent = "正在验证登录状态…";
      send({{type: "verify"}});
    }};
    document.getElementById("pasteBtn").onclick = () => {{
      const t = pasteInput.value;
      if (t) {{ send({{type: "insertText", text: t}}); pasteInput.value = ""; canvas.focus(); }}
    }};
    pasteInput.addEventListener("keydown", (e) => {{
      if (e.key === "Enter") {{ e.preventDefault(); document.getElementById("pasteBtn").click(); }}
    }});
  </script>
</body>
</html>"#
    )
}
