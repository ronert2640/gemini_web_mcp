//! Self-contained, zero-dependency, 15-minute auto-expiring Web Login bridge for `gwm login --web`.
//!
//! Uses Chrome DevTools Protocol (`Page.startScreencast` + `Input.dispatchMouseEvent` +
//! `Input.dispatchKeyEvent` + `Input.insertText`) directly over loopback CDP:
//! - Zero external tools (no x11vnc, no nginx, no noVNC, no X11 forwarding).
//! - Zero device-code copy-paste: protected by a one-time 192-bit cryptographic URL token.
//! - Zero cookie extraction: the human signs in interactively inside real Chrome.
//! - Binds strictly to loopback (`127.0.0.1`/`::1`) by default, or an explicit private LAN /
//!   Tailscale IP (`10/8`, `172.16/12`, `192.168/16`, `100.64/10`); rejects `0.0.0.0` & public IPs.

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use qrcode::render::unicode::Dense1x2;
use qrcode::QrCode;
use serde_json::{json, Value};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message as WsMsg;

use crate::cdp::{default_gemini_app_url, list_targets, probe_cdp_version, CdpSession};
use crate::config::{ensure_private_dir, parse_cdp_url, which_in_path};
use crate::protocol::{random_hex_8, sha256_hex, GwError, BROWSER_UNAVAILABLE, WORKER_FAILED};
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
    /// Verified login succeeded; counting down to auto-close unless manually closed sooner.
    Closing(Instant),
    Authenticated,
    Stopped,
}

/// Handle to a running temporary Web Login server.
pub struct RunningWebLogin {
    pub url: String,
    pub bind_addr: SocketAddr,
    pub token: String,
    extra_host: Arc<StdRwLock<Option<String>>>,
    shutdown_tx: watch::Sender<LoginShutdown>,
    active_clients: Arc<AtomicUsize>,
    close_rx: Option<mpsc::UnboundedReceiver<()>>,
    server_task: tokio::task::JoinHandle<()>,
}

impl RunningWebLogin {
    /// Receiver notified immediately when the user clicks the "关闭链接" button on the web page.
    pub fn take_close_rx(&mut self) -> Option<mpsc::UnboundedReceiver<()>> {
        self.close_rx.take()
    }

    /// Allow a single exact ephemeral Cloudflare Quick Tunnel hostname (`<sub.trycloudflare.com>`).
    pub fn set_tunnel_host(&self, host: &str) -> Result<(), GwError> {
        let lower = host.trim().to_ascii_lowercase();
        if !is_valid_trycloudflare_host(&lower) {
            return Err(GwError::bad_request());
        }
        self.set_public_origin(&format!("https://{lower}"))?;
        Ok(())
    }

    /// Allow exactly one operator-configured HTTPS reverse-proxy origin.
    pub fn set_public_origin(&self, origin: &str) -> Result<String, GwError> {
        let uri: http::Uri = origin.parse().map_err(|_| GwError::bad_request())?;
        let authority = uri.authority().ok_or_else(GwError::bad_request)?;
        if uri.scheme_str() != Some("https")
            || uri.path_and_query().is_some_and(|p| p.as_str() != "/")
            || origin.contains('#')
            || authority.as_str().contains('@')
            || authority.host().is_empty()
        {
            return Err(GwError::bad_request());
        }
        let hostname = authority.host();
        let suffix = authority
            .as_str()
            .strip_prefix(hostname)
            .ok_or_else(GwError::bad_request)?;
        let port = if suffix.is_empty() {
            443
        } else {
            suffix
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|p| *p != 0)
                .ok_or_else(GwError::bad_request)?
        };
        let host = if port == 443 {
            hostname.to_ascii_lowercase()
        } else {
            format!("{}:{port}", hostname.to_ascii_lowercase())
        };
        let mut allowed = self.extra_host.write().map_err(|_| GwError::bad_request())?;
        *allowed = Some(host.clone());
        Ok(format!("https://{host}/login/{}", self.token))
    }

    /// An allocated hostname may not resolve or route yet. Verify the exact
    /// session's page over HTTPS before returning the link to the operator.
    pub async fn wait_public_ready(&self, url: &str, proxy_url: &str) -> Result<(), GwError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        let marker = format!("const TOKEN = \"{}\";", self.token);
        while tokio::time::Instant::now() < deadline {
            let mut cmd = tokio::process::Command::new("curl");
            cmd.args([
                "--disable", "-fsS", "--proto", "=https", "--connect-timeout", "3",
                "--max-time", "5", "--max-filesize", "131072", "--config", "-",
            ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            if !proxy_url.is_empty()
                && std::env::var_os("HTTPS_PROXY").is_none()
                && std::env::var_os("https_proxy").is_none()
            {
                cmd.arg("--proxy").arg(proxy_url);
            }
            let mut child = cmd
                .spawn()
                .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
            if let Some(mut stdin) = child.stdin.take() {
                // Keep the bearer URL out of the curl process arguments.
                let _ = stdin.write_all(format!("url = \"{url}\"\n").as_bytes()).await;
            }
            if let Ok(out) = child.wait_with_output().await {
                if out.status.success() && String::from_utf8_lossy(&out.stdout).contains(&marker) {
                    return Ok(());
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        eprintln!("gwm login: public HTTPS endpoint is not reachable; retry login or check the reverse proxy");
        Err(GwError::bad_gateway(WORKER_FAILED))
    }

    /// Notify connected browsers that login was verified and auto-close countdown has started.
    pub fn notify_closing_countdown(&self, seconds: u64) {
        let dl = Instant::now() + Duration::from_secs(seconds.max(1));
        let _ = self.shutdown_tx.send(LoginShutdown::Closing(dl));
    }

    pub fn notify_authenticated(&self) {
        let _ = self.shutdown_tx.send(LoginShutdown::Authenticated);
    }

    pub async fn stop(self) {
        if matches!(
            *self.shutdown_tx.borrow(),
            LoginShutdown::Running | LoginShutdown::Closing(_)
        ) {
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
        if matches!(
            *self.shutdown_tx.borrow(),
            LoginShutdown::Running | LoginShutdown::Closing(_)
        ) {
            let _ = self.shutdown_tx.send(LoginShutdown::Stopped);
        }
        self.server_task.abort();
    }
}

/// URL that forces Google's interactive Account Chooser before returning to Gemini Web.
pub const GOOGLE_ACCOUNT_CHOOSER_URL: &str =
    "https://accounts.google.com/AccountChooser?continue=https://gemini.google.com/app";

/// URL that opens Google's AddSession flow directly so a new account can be added without
/// signing out or clearing existing accounts (`/u/0`, `/u/1`, ...).
pub const GOOGLE_ADD_SESSION_URL: &str =
    "https://accounts.google.com/AddSession?continue=https://gemini.google.com/app";

/// Best-effort navigate the active Chrome login tab to an explicit Google login/account URL.
pub async fn navigate_login_tab_to_url(cdp_url: &str, target_url: &str) {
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
            json!({"url": target_url}),
            Duration::from_secs(3),
        )
        .await;
    session.close();
}

/// Best-effort navigate the active Chrome login tab to Google's Account Chooser so
/// `gwm login --force` lands directly on account switching instead of closing on the old session.
pub async fn navigate_login_tab_to_account_chooser(cdp_url: &str) {
    let continue_url = default_gemini_app_url();
    let url = format!("https://accounts.google.com/AccountChooser?continue={continue_url}");
    navigate_login_tab_to_url(cdp_url, &url).await;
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
    let (close_tx, close_rx) = mpsc::unbounded_channel::<()>();

    let token_arc = Arc::new(token.clone());
    let cdp_arc = Arc::new(cdp_url);
    let extra_host = Arc::new(StdRwLock::new(None::<String>));
    let extra_host_srv = Arc::clone(&extra_host);
    let sd_rx_clone = shutdown_rx.clone();
    let active_clients = Arc::new(AtomicUsize::new(0));
    let active_clients_srv = Arc::clone(&active_clients);

    let server_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if matches!(
                        *shutdown_rx.borrow(),
                        LoginShutdown::Authenticated | LoginShutdown::Stopped
                    ) {
                        break;
                    }
                }
                accept = listener.accept() => {
                    let Ok((stream, _)) = accept else { break };
                    let tok = Arc::clone(&token_arc);
                    let cdp = Arc::clone(&cdp_arc);
                    let eh = Arc::clone(&extra_host_srv);
                    let sd = sd_rx_clone.clone();
                    let ctx = close_tx.clone();
                    let ac = Arc::clone(&active_clients_srv);
                    tokio::spawn(async move {
                        handle_conn(stream, bind_addr, eh, tok, cdp, timeout_sec, sd, ctx, ac).await;
                    });
                }
            }
        }
    });

    Ok(RunningWebLogin {
        url,
        bind_addr,
        token,
        extra_host,
        shutdown_tx,
        active_clients,
        close_rx: Some(close_rx),
        server_task,
    })
}

async fn write_404(stream: &mut TcpStream) {
    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nCache-Control: no-store\r\nX-Frame-Options: DENY\r\nConnection: close\r\n\r\n";
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn is_allowed_web_login_host(
    req_host: &str,
    bind_addr: SocketAddr,
    extra_host: Option<&str>,
) -> bool {
    if extra_host.is_some_and(|eh| matches_public_host(req_host, eh)) {
        return true;
    }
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

fn matches_public_host(req_host: &str, authority: &str) -> bool {
    req_host.eq_ignore_ascii_case(authority)
        || (authority.parse::<http::uri::Authority>().is_ok_and(|a| a.port().is_none())
            && req_host.eq_ignore_ascii_case(&format!("{authority}:443")))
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

#[allow(clippy::too_many_arguments)]
async fn handle_conn(
    mut stream: TcpStream,
    bind_addr: SocketAddr,
    extra_host: Arc<StdRwLock<Option<String>>>,
    token: Arc<String>,
    cdp_url: Arc<String>,
    timeout_sec: u64,
    shutdown_rx: watch::Receiver<LoginShutdown>,
    close_tx: mpsc::UnboundedSender<()>,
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

    if duplicate_hdr || !matches!(method, "GET" | "POST") {
        drain_and_404(stream).await;
        return;
    }
    let Some(host_val) = req_host else {
        drain_and_404(stream).await;
        return;
    };
    let extra_host_val = extra_host.read().ok().and_then(|g| g.clone());
    if !is_allowed_web_login_host(&host_val, bind_addr, extra_host_val.as_deref()) {
        drain_and_404(stream).await;
        return;
    }

    // Magpie embeds its service in an opaque, scripts-only sandbox. This mode
    // is enabled only for its dedicated, token-gated loopback login process.
    let magpie_frame = bind_addr.ip().is_loopback()
        && extra_host_val.is_none()
        && std::env::var("GWM_MAGPIE_LOGIN_PORT").ok().as_deref()
            == Some(bind_addr.port().to_string().as_str());
    let is_ws = has_ws_upgrade && has_conn_upgrade;
    let expected_login = format!("/login/{}", token.as_str());
    let expected_ws = format!("/ws/{}", token.as_str());

    // Closing a link must work even when Chrome cannot sustain a screencast.
    let closing = method == "POST" && !is_ws && ct_eq_str(raw_path, &expected_login);
    if closing || (method == "GET" && is_ws && ct_eq_str(path, &expected_ws)) {
        // Both control operations require Origin matching the validated Host.
        let norm_host = host_val.strip_suffix(":443").unwrap_or(&host_val);
        let is_public = extra_host_val
            .as_deref()
            .is_some_and(|h| matches_public_host(&host_val, h));
        let origin_ok = req_origin
            .as_deref()
            .filter(|o| !is_public || o.starts_with("https://"))
            .and_then(|o| o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")))
            .map(|oh| {
                let norm_oh = oh.strip_suffix(":443").unwrap_or(oh);
                oh == host_val || norm_oh == norm_host
            })
            .unwrap_or(false);
        if !(origin_ok || (magpie_frame && req_origin.as_deref() == Some("null"))) {
            drain_and_404(stream).await;
            return;
        }
        if closing {
            let mut drain = vec![0; head.len()];
            if stream.read_exact(&mut drain).await.is_ok() {
                let cors = if magpie_frame && req_origin.as_deref() == Some("null") {
                    "Access-Control-Allow-Origin: null\r\n"
                } else {
                    ""
                };
                let reply = format!("HTTP/1.1 204 No Content\r\n{cors}Cache-Control: no-store\r\nConnection: close\r\n\r\n");
                let _ = stream.write_all(reply.as_bytes()).await;
                let _ = close_tx.send(());
            }
            return;
        }
        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        bridge_ws_to_cdp(ws, &cdp_url, shutdown_rx, close_tx, active_clients).await;
        return;
    }

    let mut drain = [0u8; 4096];
    let _ = tokio::time::timeout(Duration::from_millis(50), stream.read(&mut drain)).await;

    if method == "GET" && !is_ws && ct_eq_str(path, &expected_login) {
        let html = render_login_html(&token, timeout_sec);
        let (frame, ancestors) = if magpie_frame {
            ("SAMEORIGIN", "'self'")
        } else {
            ("DENY", "'none'")
        };
        let resp = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: text/html; charset=utf-8\r\n\
             Cache-Control: no-store\r\n\
             X-Frame-Options: {frame}\r\n\
             Content-Security-Policy: frame-ancestors {ancestors}\r\n\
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
            json!({"url": default_gemini_app_url()}),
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
    close_tx: mpsc::UnboundedSender<()>,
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
        send_cdp("Page.navigate", json!({"url": default_gemini_app_url()}));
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

    // If login was already verified before this WS connected, push the remaining countdown immediately.
    let initial_state = *shutdown_rx.borrow();
    if let LoginShutdown::Closing(dl) = initial_state {
        let rem = dl
            .saturating_duration_since(Instant::now())
            .as_secs()
            .max(1);
        let _ = browser_tx
            .send(WsMsg::Text(
                json!({
                    "type": "countdown",
                    "seconds": rem,
                    "message": format!("已检测到登录成功，将在 {rem}s 后自动关闭")
                })
                .to_string()
                .into(),
            ))
            .await;
    }

    // Main loop: forward browser input -> CDP & frames -> browser
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                let state = *shutdown_rx.borrow();
                match state {
                    LoginShutdown::Closing(dl) => {
                        let rem = dl
                            .saturating_duration_since(Instant::now())
                            .as_secs()
                            .max(1);
                        let _ = browser_tx.send(WsMsg::Text(
                            json!({
                                "type": "countdown",
                                "seconds": rem,
                                "message": format!("已检测到登录成功，将在 {rem}s 后自动关闭")
                            }).to_string().into()
                        )).await;
                    }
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
                            json!({"type": "closed", "message": "临时登录链接已关闭。"}).to_string().into()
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
                    Some("close") => {
                        let _ = close_tx.send(());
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
  body {{ margin: 0; background: #111317; color: #f3f4f6; font: 13px/1.4 system-ui, -apple-system, sans-serif; display: flex; flex-direction: column; height: 100vh; height: 100dvh; overflow: hidden; }}
  .bar {{ display: flex; align-items: center; gap: 8px; padding: 8px 12px; background: #1c1f26; border-bottom: 1px solid #2e333d; flex-wrap: wrap; }}
  .title {{ font-weight: 600; margin-right: 6px; }}
  .status {{ font-size: 12px; color: #9ca3af; margin-right: auto; }}
  .status.ok {{ color: #34d399; font-weight: 600; }}
  .status.err {{ color: #f87171; }}
  button {{ background: #dc2626; color: #f3f4f6; border: 1px solid #ef4444; border-radius: 6px; padding: 6px 14px; cursor: pointer; font-size: 13px; font-weight: 600; }}
  button:hover {{ background: #b91c1c; }}
  button.counting {{ background: #059669; border-color: #10b981; }}
  button.counting:hover {{ background: #047857; }}
  button:disabled {{ opacity: 0.6; cursor: default; }}
  input {{ background: #111317; color: #f3f4f6; border: 1px solid #3f4756; border-radius: 6px; padding: 5px 8px; width: 220px; font-size: 12px; }}
  .stage {{ flex: 1; display: flex; align-items: center; justify-content: center; overflow: hidden; padding: 8px; min-height: 0; }}
  .frame-wrap {{ border: 1px solid #2e333d; border-radius: 6px; overflow: hidden; line-height: 0; background: #000; }}
  canvas {{ display: block; border: 0; padding: 0; margin: 0; outline: none; cursor: default; touch-action: none; user-select: none; -webkit-user-select: none; }}
  @media (max-width: 720px) {{
    .bar {{ gap: 6px; padding: 6px 8px; }}
    button {{ padding: 6px 12px; font-size: 13px; }}
    input {{ width: 100%; min-width: 0; flex: 1 1 160px; font-size: 16px; padding: 6px 8px; }}
    .stage {{ padding: 4px; }}
  }}
</style>
</head>
<body>
  <div class="bar">
    <span id="titleEl" class="title">gwm 临时登录</span>
    <span id="status" class="status">正在连接 Chrome…</span>
    <input id="pasteInput" type="text" autocomplete="off" autocapitalize="none" spellcheck="false" placeholder="输入或粘贴文字后按回车">
    <button id="closeBtn" type="button">关闭链接</button>
  </div>
  <div class="stage" id="stage">
    <div class="frame-wrap">
      <canvas id="screen" width="1280" height="900" tabindex="0"></canvas>
    </div>
  </div>
  <script>
    const TOKEN = "{token}";
    const IS_ZH = /^zh/i.test((navigator.language || "").trim());
    const I18N = IS_ZH ? {{
      docTitle: "gwm 临时登录 — Gemini Web",
      title: "gwm 临时登录",
      connecting: "正在连接 Chrome…",
      placeholder: "输入或粘贴文字后按回车",
      close: "关闭链接",
      closed: "已关闭",
      closing: "正在关闭…",
      closeFailed: "暂时无法关闭，请重试或在控制台取消登录。",
      connected: (w, h, r) => `已连接 Chrome (${{w}}×${{h}}) · 剩余 ${{r}}`,
      countdownBtn: (s) => `关闭链接 (${{s}}s)`,
      countdownMsg: (s) => `已检测到登录成功，将在 ${{s}}s 后自动关闭`,
      authedMsg: "登录成功！临时链接已关闭。",
      closedMsg: "临时登录链接已关闭。",
      connClosed: "连接已关闭",
      connErr: "连接错误",
    }} : {{
      docTitle: "gwm Web Login — Gemini Web",
      title: "gwm Web Login",
      connecting: "Connecting to Chrome…",
      placeholder: "Type or paste text and press Enter",
      close: "Close Link",
      closed: "Closed",
      closing: "Closing…",
      closeFailed: "Could not close the link. Retry or cancel from the console.",
      connected: (w, h, r) => `Connected to Chrome (${{w}}×${{h}}) · ${{r}} left`,
      countdownBtn: (s) => `Close Link (${{s}}s)`,
      countdownMsg: (s) => `Signed in — auto-closing in ${{s}}s`,
      authedMsg: "Signed in! Temporary login link closed.",
      closedMsg: "Temporary login link closed.",
      connClosed: "Connection closed",
      connErr: "Connection error",
    }};
    document.documentElement.lang = IS_ZH ? "zh-CN" : "en";
    document.title = I18N.docTitle;
    let rem = {timeout_sec};
    const stage = document.getElementById("stage");
    const canvas = document.getElementById("screen");
    const ctx = canvas.getContext("2d");
    const titleEl = document.getElementById("titleEl");
    const statusEl = document.getElementById("status");
    const pasteInput = document.getElementById("pasteInput");
    const closeBtn = document.getElementById("closeBtn");
    titleEl.textContent = I18N.title;
    statusEl.textContent = I18N.connecting;
    pasteInput.placeholder = I18N.placeholder;
    closeBtn.textContent = I18N.close;
    // Exact CSS viewport dimensions expected by CDP Input.dispatchMouseEvent (distinct from HiDPI screenshot pixels).
    let cssW = 1280, cssH = 900;
    let imgW = 1280, imgH = 900;
    let closeCountdown = null;
    let closeTimer = null;
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    const wsUrl = `${{proto}}//${{location.host}}${{location.pathname.replace(/\/login\/[^/]+$/, `/ws/${{TOKEN}}`)}}`;
    let ws = null;
    let terminalState = false;
    let reconnectAttempts = 0;
    const MAX_RECONNECT = 10;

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
      if (closeCountdown !== null || terminalState || ws?.readyState !== WebSocket.OPEN) return;
      if (!statusEl.classList.contains("ok") && !statusEl.classList.contains("err")) {{
        statusEl.textContent = I18N.connected(Math.round(cssW), Math.round(cssH), fmt(rem));
      }}
    }};
    const startCloseCountdown = (secs) => {{
      closeCountdown = Math.max(1, Math.round(secs || 10));
      closeBtn.className = "counting";
      closeBtn.textContent = I18N.countdownBtn(closeCountdown);
      statusEl.className = "status ok";
      statusEl.textContent = I18N.countdownMsg(closeCountdown);
      if (closeTimer) clearInterval(closeTimer);
      closeTimer = setInterval(() => {{
        if (closeCountdown > 1) {{
          closeCountdown -= 1;
          closeBtn.textContent = I18N.countdownBtn(closeCountdown);
          statusEl.textContent = I18N.countdownMsg(closeCountdown);
        }} else {{
          clearInterval(closeTimer);
          closeBtn.textContent = I18N.countdownBtn(0);
        }}
      }}, 1000);
    }};
    const timer = setInterval(() => {{
      if (rem > 0) rem -= 1;
      updateStatus();
    }}, 1000);

    const connectWs = () => {{
      if (terminalState) return;
      ws = new WebSocket(wsUrl);
      ws.onopen = () => {{
        statusEl.className = "status";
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
          reconnectAttempts = 0;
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
        }} else if (msg.type === "countdown") {{
          startCloseCountdown(msg.seconds || 10);
        }} else if (msg.type === "authenticated") {{
          terminalState = true;
          clearInterval(timer);
          if (closeTimer) clearInterval(closeTimer);
          closeBtn.disabled = true;
          closeBtn.textContent = I18N.closed;
          statusEl.className = "status ok";
          statusEl.textContent = IS_ZH ? (msg.message || I18N.authedMsg) : I18N.authedMsg;
        }} else if (msg.type === "closed") {{
          terminalState = true;
          clearInterval(timer);
          if (closeTimer) clearInterval(closeTimer);
          closeBtn.disabled = true;
          closeBtn.textContent = I18N.closed;
          statusEl.className = "status err";
          statusEl.textContent = IS_ZH ? (msg.message || I18N.closedMsg) : I18N.closedMsg;
        }} else if (msg.type === "error") {{
          statusEl.className = "status err";
          statusEl.textContent = msg.message || I18N.connErr;
        }}
        // The console severs window.opener. Only a popup it created closes itself.
        if (terminalState && location.hash === '#popup' && window === window.top) window.close();
      }};
      ws.onclose = () => {{
        if (!terminalState && reconnectAttempts < MAX_RECONNECT && rem > 2) {{
          reconnectAttempts += 1;
          statusEl.textContent = I18N.connecting;
          setTimeout(connectWs, 1500);
          return;
        }}
        clearInterval(timer);
        if (closeTimer) clearInterval(closeTimer);
        if (!terminalState) {{
          closeBtn.disabled = false;
          closeBtn.textContent = I18N.close;
        }}
        if (!statusEl.classList.contains("ok") && !statusEl.classList.contains("err")) {{
          statusEl.textContent = I18N.connClosed;
        }}
      }};
    }};
    connectWs();

    const send = (obj) => {{ if (ws && ws.readyState === 1) ws.send(JSON.stringify(obj)); }};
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

    // Mobile phone touchscreen support: single-finger tap -> click, vertical drag -> scroll.
    let touchState = null;
    canvas.addEventListener("touchstart", (e) => {{
      if (e.touches.length !== 1) return;
      e.preventDefault();
      canvas.focus();
      const t = e.touches[0];
      touchState = {{
        startX: t.clientX,
        startY: t.clientY,
        lastX: t.clientX,
        lastY: t.clientY,
        moved: false,
      }};
    }}, {{passive: false}});
    canvas.addEventListener("touchmove", (e) => {{
      if (!touchState || e.touches.length !== 1) return;
      e.preventDefault();
      const t = e.touches[0];
      const totalDx = t.clientX - touchState.startX;
      const totalDy = t.clientY - touchState.startY;
      if (Math.hypot(totalDx, totalDy) > 10) {{
        touchState.moved = true;
      }}
      if (touchState.moved) {{
        const dx = touchState.lastX - t.clientX;
        const dy = touchState.lastY - t.clientY;
        const {{x, y}} = coords(t);
        send({{type: "mouse", action: "mouseWheel", x, y, deltaX: Math.round(dx * 2), deltaY: Math.round(dy * 2), modifiers: 0}});
      }}
      touchState.lastX = t.clientX;
      touchState.lastY = t.clientY;
    }}, {{passive: false}});
    canvas.addEventListener("touchend", (e) => {{
      if (!touchState) return;
      e.preventDefault();
      const st = touchState;
      touchState = null;
      if (!st.moved && e.changedTouches.length > 0) {{
        const t = e.changedTouches[0];
        const {{x, y}} = coords(t);
        send({{type: "mouse", action: "mousePressed", x, y, button: "left", buttons: 1, clickCount: 1, modifiers: 0}});
        send({{type: "mouse", action: "mouseReleased", x, y, button: "left", buttons: 0, clickCount: 1, modifiers: 0}});
      }}
    }}, {{passive: false}});
    canvas.addEventListener("touchcancel", () => {{ touchState = null; }});

    canvas.addEventListener("keydown", (e) => {{
      e.preventDefault();
      const text = e.key.length === 1 && !e.ctrlKey && !e.metaKey ? e.key : "";
      send({{type: "key", action: "keyDown", key: e.key, code: e.code, keyCode: e.keyCode || 0, modifiers: mods(e), text}});
    }});
    canvas.addEventListener("keyup", (e) => {{
      e.preventDefault();
      send({{type: "key", action: "keyUp", key: e.key, code: e.code, keyCode: e.keyCode || 0, modifiers: mods(e)}});
    }});

    closeBtn.onclick = async () => {{
      closeBtn.disabled = true;
      closeBtn.textContent = I18N.closing;
      try {{
        const reply = await fetch(location.pathname, {{
          method: "POST", referrerPolicy: "strict-origin", signal: AbortSignal.timeout(5000),
        }});
        if (reply.status !== 204) throw new Error();
        terminalState = true;
        clearInterval(timer);
        if (closeTimer) clearInterval(closeTimer);
        closeBtn.textContent = I18N.closed;
        statusEl.textContent = I18N.closedMsg;
      }} catch {{
        closeBtn.disabled = false;
        closeBtn.textContent = I18N.close;
        statusEl.className = "status err";
        statusEl.textContent = I18N.closeFailed;
      }}
    }};
    pasteInput.addEventListener("keydown", (e) => {{
      if (e.key === "Enter") {{
        e.preventDefault();
        const t = pasteInput.value;
        if (t) {{ send({{type: "insertText", text: t}}); pasteInput.value = ""; canvas.focus(); }}
      }}
    }});
  </script>
</body>
</html>"#
    )
}

// =============================================================================
// Auto-Managed Cloudflare Quick Tunnel (`gwm login --tunnel`) + Terminal QR Code
// =============================================================================

const CLOUDFLARED_VERSION: &str = "2026.12.0";

struct CloudflaredRelease {
    asset: &'static str,
    sha256: &'static str,
    is_tgz: bool,
}

fn cloudflared_release_for_target() -> Option<CloudflaredRelease> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some(CloudflaredRelease {
            asset: "cloudflared-linux-amd64",
            sha256: "55a73f40dfac9bee4a3bde83d8e8ff9364ba35816c4921adca949dc4fb9ba3ef",
            is_tgz: false,
        }),
        ("linux", "aarch64") => Some(CloudflaredRelease {
            asset: "cloudflared-linux-arm64",
            sha256: "113022beb797eb4bb1fa4a32f451aac7ea013dbfad1a55ee22b59c424bf2d373",
            is_tgz: false,
        }),
        ("macos", "aarch64") => Some(CloudflaredRelease {
            asset: "cloudflared-darwin-arm64.tgz",
            sha256: "898c3fbb9660b56c1badc03e9cb978e9c503c206dc9ce611126da681de726d60",
            is_tgz: true,
        }),
        ("macos", "x86_64") => Some(CloudflaredRelease {
            asset: "cloudflared-darwin-amd64.tgz",
            sha256: "09d1bf18ac1659e14d008e4111be2e312b0227173ace39f96219c8e1fa3bf5a7",
            is_tgz: true,
        }),
        _ => None,
    }
}

/// Validate that `host` is strictly `<sub.trycloudflare.com>` (ASCII lowercase alphanumeric/hyphen).
pub fn is_valid_trycloudflare_host(host: &str) -> bool {
    let Some(sub) = host.strip_suffix(".trycloudflare.com") else {
        return false;
    };
    !sub.is_empty()
        && sub.len() <= 80
        && !sub.starts_with('-')
        && !sub.ends_with('-')
        && !sub.contains('.')
        && sub
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Extract a verified `<sub.trycloudflare.com>` hostname from a `cloudflared` stderr log line.
pub fn extract_trycloudflare_host(line: &str) -> Option<String> {
    let needle = "https://";
    let mut rest = line;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let end = after
            .find(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '.')
            .unwrap_or(after.len());
        let candidate = after[..end].to_ascii_lowercase();
        if is_valid_trycloudflare_host(&candidate) {
            return Some(candidate);
        }
        rest = &after[end..];
    }
    None
}

/// Render a compact, phone-scannable UTF-8 half-block QR code for terminal output.
pub fn render_terminal_qr(url: &str) -> String {
    match QrCode::new(url.as_bytes()) {
        Ok(code) => code
            .render::<Dense1x2>()
            .dark_color(Dense1x2::Dark)
            .light_color(Dense1x2::Light)
            .quiet_zone(true)
            .build(),
        Err(_) => String::new(),
    }
}

/// Locate an existing `cloudflared` binary or auto-download the official SHA-256-verified
/// release binary into `<state_dir>/bin/cloudflared` (`0700`) so users need zero manual setup.
pub fn ensure_cloudflared_binary(state_dir: &Path, proxy_url: &str) -> Result<PathBuf, GwError> {
    if let Some(sys_bin) = which_in_path("cloudflared") {
        return Ok(sys_bin);
    }

    let bin_dir = state_dir.join("bin");
    ensure_private_dir(&bin_dir).map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    let cached = bin_dir.join("cloudflared");
    if let Ok(meta) = fs::symlink_metadata(&cached) {
        let uid = unsafe { libc::geteuid() };
        if !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.uid() == uid
            && (meta.permissions().mode() & 0o100) != 0
        {
            return Ok(cached);
        }
    }

    let rel = cloudflared_release_for_target().ok_or_else(|| GwError::bad_gateway(WORKER_FAILED))?;
    let url = format!(
        "https://github.com/cloudflare/cloudflared/releases/download/{CLOUDFLARED_VERSION}/{}",
        rel.asset
    );
    eprintln!(
        "gwm login --tunnel: 首次使用，正在自动下载官方 cloudflared ({CLOUDFLARED_VERSION}) 并校验 SHA-256..."
    );

    let tmp_dl = bin_dir.join(format!("cloudflared.dl.{}", random_hex_8()));
    let mut curl = Command::new("curl");
    curl.args([
        "-fsSL",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--connect-timeout",
        "15",
        "--max-time",
        "180",
        "-o",
    ])
    .arg(&tmp_dl)
    .arg(&url)
    .stdin(Stdio::null());
    if !proxy_url.is_empty()
        && std::env::var_os("HTTPS_PROXY").is_none()
        && std::env::var_os("https_proxy").is_none()
    {
        curl.arg("--proxy").arg(proxy_url);
    }
    let st = curl
        .status()
        .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;
    if !st.success() {
        let _ = fs::remove_file(&tmp_dl);
        eprintln!("gwm login --tunnel: 下载 cloudflared 失败（curl 退出码 {st}）。");
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }

    let bytes = fs::read(&tmp_dl).map_err(|_| {
        let _ = fs::remove_file(&tmp_dl);
        GwError::bad_gateway(WORKER_FAILED)
    })?;
    let actual_sha = sha256_hex(&bytes);
    if !ct_eq_str(&actual_sha, rel.sha256) {
        let _ = fs::remove_file(&tmp_dl);
        eprintln!(
            "gwm login --tunnel: cloudflared SHA-256 校验失败 (expected={}, actual={actual_sha})",
            rel.sha256
        );
        return Err(GwError::bad_gateway(WORKER_FAILED));
    }

    if rel.is_tgz {
        let extract_dir = bin_dir.join(format!("extract.{}", random_hex_8()));
        ensure_private_dir(&extract_dir).map_err(|_| {
            let _ = fs::remove_file(&tmp_dl);
            GwError::bad_gateway(WORKER_FAILED)
        })?;
        let tar_st = Command::new("tar")
            .args(["-xzf"])
            .arg(&tmp_dl)
            .arg("-C")
            .arg(&extract_dir)
            .arg("cloudflared")
            .stdin(Stdio::null())
            .status();
        let _ = fs::remove_file(&tmp_dl);
        let ok = tar_st.map(|s| s.success()).unwrap_or(false);
        let extracted = extract_dir.join("cloudflared");
        if !ok || !extracted.is_file() {
            let _ = fs::remove_dir_all(&extract_dir);
            return Err(GwError::bad_gateway(WORKER_FAILED));
        }
        let _ = fs::set_permissions(&extracted, fs::Permissions::from_mode(0o700));
        fs::rename(&extracted, &cached).map_err(|_| {
            let _ = fs::remove_dir_all(&extract_dir);
            GwError::bad_gateway(WORKER_FAILED)
        })?;
        let _ = fs::remove_dir_all(&extract_dir);
    } else {
        fs::set_permissions(&tmp_dl, fs::Permissions::from_mode(0o700)).map_err(|_| {
            let _ = fs::remove_file(&tmp_dl);
            GwError::bad_gateway(WORKER_FAILED)
        })?;
        fs::rename(&tmp_dl, &cached).map_err(|_| {
            let _ = fs::remove_file(&tmp_dl);
            GwError::bad_gateway(WORKER_FAILED)
        })?;
    }

    Ok(cached)
}

/// Ephemeral Cloudflare Quick Tunnel process guarded by RAII (`Drop` kills the entire process group).
pub struct RunningCloudflareTunnel {
    pub public_host: String,
    pub public_url: String,
    child: Option<std::process::Child>,
}

impl RunningCloudflareTunnel {
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(|c| c.id())
    }

    /// Launch `cloudflared tunnel --no-autoupdate --protocol http2 --url http://127.0.0.1:<local_port>`
    /// and wait for the ephemeral `https://<sub.trycloudflare.com>` endpoint.
    /// Tries direct connection first (avoids shared-proxy HTTP 429 on `api.trycloudflare.com`),
    /// falling back to configured proxy only if direct connection fails.
    pub async fn start(
        cloudflared_bin: &Path,
        local_port: u16,
        token: &str,
        proxy_url: &str,
    ) -> Result<Self, GwError> {
        let has_proxy = !proxy_url.is_empty()
            || std::env::var_os("HTTPS_PROXY").is_some()
            || std::env::var_os("https_proxy").is_some();

        match Self::start_attempt(cloudflared_bin, local_port, token, proxy_url, false).await {
            Ok(t) => Ok(t),
            Err(_) if has_proxy => {
                eprintln!(
                    "gwm login --tunnel: 直连 Cloudflare 失败，自动回退代理重试一次..."
                );
                Self::start_attempt(cloudflared_bin, local_port, token, proxy_url, true).await
            }
            Err(e) => Err(e),
        }
    }

    async fn start_attempt(
        cloudflared_bin: &Path,
        local_port: u16,
        token: &str,
        proxy_url: &str,
        use_proxy: bool,
    ) -> Result<Self, GwError> {
        let mut cmd = Command::new(cloudflared_bin);
        cmd.args([
            "tunnel",
            "--no-autoupdate",
            "--protocol",
            "http2",
            "--url",
            &format!("http://127.0.0.1:{local_port}"),
        ])
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .env("no_proxy", "127.0.0.1,localhost,::1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0);

        if use_proxy {
            if !proxy_url.is_empty()
                && std::env::var_os("HTTPS_PROXY").is_none()
                && std::env::var_os("https_proxy").is_none()
            {
                cmd.env("HTTPS_PROXY", proxy_url)
                    .env("https_proxy", proxy_url);
            }
        } else {
            for k in [
                "HTTP_PROXY",
                "HTTPS_PROXY",
                "ALL_PROXY",
                "http_proxy",
                "https_proxy",
                "all_proxy",
            ] {
                cmd.env_remove(k);
            }
        }

        let mut child = cmd
            .spawn()
            .map_err(|_| GwError::bad_gateway(WORKER_FAILED))?;

        let (url_tx, url_rx) = oneshot::channel::<String>();
        let stderr_tail = Arc::new(StdMutex::new(String::new()));
        if let Some(se) = child.stderr.take() {
            let tail_c = Arc::clone(&stderr_tail);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(se);
                let mut tx = Some(url_tx);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Some(host) = extract_trycloudflare_host(&line) {
                                if let Some(sender) = tx.take() {
                                    let _ = sender.send(host);
                                }
                            }
                            if let Ok(mut s) = tail_c.lock() {
                                s.push_str(&line);
                                if s.len() > 8192 {
                                    let cut = s.len() - 8192;
                                    let safe_cut = s.ceil_char_boundary(cut);
                                    s.drain(..safe_cut);
                                }
                            }
                        }
                    }
                }
            });
        }

        let mut tunnel = Self {
            public_host: String::new(),
            public_url: String::new(),
            child: Some(child),
        };

        let host = match tokio::time::timeout(Duration::from_secs(20), url_rx).await {
            Ok(Ok(h)) => h,
            _ => {
                let tail = stderr_tail.lock().map(|s| s.clone()).unwrap_or_default();
                tunnel.stop();
                if use_proxy {
                    eprintln!(
                        "gwm login --tunnel: Cloudflare Quick Tunnel 启动超时或失败: {}",
                        tail.trim()
                    );
                }
                return Err(GwError::bad_gateway(WORKER_FAILED));
            }
        };

        tunnel.public_url = format!("https://{host}/login/{token}");
        tunnel.public_host = host;
        Ok(tunnel)
    }

    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as libc::pid_t;
            unsafe {
                libc::kill(-pid, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while Instant::now() < deadline {
                if let Ok(Some(_)) = child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for RunningCloudflareTunnel {
    fn drop(&mut self) {
        self.stop();
    }
}
