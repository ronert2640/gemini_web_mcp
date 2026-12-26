//! Comprehensive offline integration, Mock CDP HTTP+WebSocket, MCP, DurableJobs,
//! MultiAgents, remote-mcp, CLI ops, and proptest suites for the unified Rust `gwm`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use proptest::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use gwm::cdp::{
    compute_stable_delta, context_parts, execute_cdp_request, is_rate_limit_response,
    is_top_level_signin_redirect, probe_account_capabilities, safe_streaming_prefix,
    CdpRunOptions, CdpStreamEvent, WarmTabPool,
};
use gwm::cli_ops::{
    init_workspace, login_tabs_ready_to_probe, run_connect, run_doctor, run_login_with_options,
    run_relay,
};
use gwm::config::{parse_cdp_url, validate_proxy_url};
use gwm::mcp::{DurableJobs, MultiAgents};
use gwm::protocol::{WorkerEnvelope, WorkerRequest, CLEANUP_FAILED, WEB_GENERATION, WEB_LIMIT};
use gwm::remote_mcp::{
    generate_stealth_secret, mint_scoped_token, serve_remote_mcp, verify_scoped_token,
    Fail2BanState, RemoteMcpConfig,
};
use gwm::selectors::{load_selectors, BUNDLED_PAGE_JS};
use gwm::slots::{SlotPool, WorkerBackend};
use gwm::sse::{LiveSseEncoder, WireRoute};
use gwm::tool_bridge::{build_tool_bridge_instruction, extract_tool_calls, normalize_tools};
use gwm::web_login::{
    extract_css_viewport, extract_trycloudflare_host, render_terminal_qr, start_web_login_server,
    validate_web_login_host, RunningCloudflareTunnel,
};

const TOKEN: &str = "synthetic-full-refactor-bearer-token-0001";

fn gwm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gwm"))
}

// =============================================================================
// Mock CDP HTTP + WebSocket Server
// =============================================================================

#[derive(Clone, Debug)]
enum MockCdpScenario {
    /// Emits incremental reasoning + text chunks before completing.
    Streaming {
        reasoning_steps: Vec<String>,
        text_steps: Vec<String>,
    },
    /// Triggers passive Network.enable HTTP 429 on first send.
    PassiveNetwork429,
    DocumentResponse { main_frame: bool, resource_type: &'static str, status: u16, url: &'static str },
    Document403AfterFill,
    /// Fails `fail_count` attempts with `web_generation`, then succeeds.
    TransientRetry { fail_count: usize, final_body: String },
    /// Echoes the submitted prompt (or acknowledges 24k context chunks with GEMINI_ACK_*).
    EchoAndChunkAck,
    /// The effort submenu replaces the model radio list in the new UI.
    ExclusiveEffortMenu { drift_model: bool },
    /// A fixed selection changes to Auto after a successful submission.
    PostSubmitAutoReset,
    RegularChat { fail_after_submit: bool },
    RegularReadback { mismatch: &'static str, interruption: &'static str },
    RegularPreSubmitRetry,
    PickerDriftBeforeClick,
    RegularSendReplyLost,
    SendBecomesReadyLate,
    HangOnNavigate,
    WaitBeforeSubmit,
    /// Refuses to remove the target from `/json/list` so closeTarget verification fails.
    LingerOnClose,
    /// Returns a tool-bridge XML response for testing `--tool-bridge`.
    ToolCallXml(String),
    /// Unsigned-in guest Gemini page (renders editor & "Auto" button, no account avatar, no gemini-4-* models).
    GuestSignedOut,
    DelayedComposer,
}

struct MockCdpState {
    scenario: MockCdpScenario,
    targets: Mutex<Vec<(String, String)>>,
    next_id: AtomicUsize,
    list_calls: AtomicUsize,
    version_calls: AtomicUsize,
    attempts: AtomicUsize,
    submitted_prompts: Mutex<Vec<String>>,
    has_draft: AtomicBool,
}

struct MockCdpServer {
    http_base: String,
    state: Arc<MockCdpState>,
    shutdown: Arc<AtomicBool>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for MockCdpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.handle.abort();
    }
}

fn extract_page_payload(expr: &str) -> Option<Value> {
    let prefix = BUNDLED_PAGE_JS.trim();
    let rest = expr.strip_prefix(prefix)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    serde_json::from_str(inner).ok()
}

async fn start_mock_cdp(scenario: MockCdpScenario) -> MockCdpServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let http_base = format!("http://127.0.0.1:{port}");
    let state = Arc::new(MockCdpState {
        scenario,
        targets: Mutex::new(Vec::new()),
        next_id: AtomicUsize::new(1),
        list_calls: AtomicUsize::new(0),
        version_calls: AtomicUsize::new(0),
        attempts: AtomicUsize::new(0),
        submitted_prompts: Mutex::new(Vec::new()),
        has_draft: AtomicBool::new(false),
    });
    let shutdown = Arc::new(AtomicBool::new(false));

    let st_c = Arc::clone(&state);
    let sd_c = Arc::clone(&shutdown);
    let handle = tokio::spawn(async move {
        while !sd_c.load(Ordering::SeqCst) {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let st = Arc::clone(&st_c);
            tokio::spawn(async move {
                let mut peek_buf = [0u8; 4096];
                let Ok(n) = stream.peek(&mut peek_buf).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&peek_buf[..n]);
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let is_ws = head.to_ascii_lowercase().contains("upgrade: websocket");

                if is_ws {
                    let is_browser = path.contains("/devtools/browser/");
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    handle_mock_ws(ws, st, is_browser, port).await;
                } else {
                    let mut req_buf = [0u8; 4096];
                    let _ = stream.read(&mut req_buf).await;
                    let (status, body) = if path == "/json/version" {
                        st.version_calls.fetch_add(1, Ordering::SeqCst);
                        (
                            "200 OK",
                            json!({
                                "Browser": "Chrome/135.0.0.0-Mock",
                                "Protocol-Version": "1.3",
                                "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/mock-browser")
                            })
                            .to_string(),
                        )
                    } else if path == "/json/list" {
                        st.list_calls.fetch_add(1, Ordering::SeqCst);
                        let list: Vec<Value> = st
                            .targets
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|(id, url)| {
                                json!({
                                    "id": id,
                                    "type": "page",
                                    "url": url,
                                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}")
                                })
                            })
                            .collect();
                        ("200 OK", serde_json::to_string(&list).unwrap())
                    } else if let Some(tid) = path.strip_prefix("/json/close/") {
                        if !matches!(st.scenario, MockCdpScenario::LingerOnClose) {
                            st.targets.lock().unwrap().retain(|(t, _)| t != tid);
                        }
                        ("200 OK", "Target is closing".to_string())
                    } else {
                        ("404 Not Found", "{}".to_string())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                }
            });
        }
    });

    MockCdpServer {
        http_base,
        state,
        shutdown,
        handle,
    }
}

async fn handle_mock_ws(
    mut ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    st: Arc<MockCdpState>,
    is_browser: bool,
    _port: u16,
) {
    // Per-page tab state
    let mut temp_active = false;
    let mut task_active = false;
    let mut regular_active = false;
    let mut selector_hovered = false;
    let mut regular_readback = false;
    let mut selected_model = "gemini-4-carbon".to_string();
    let mut selected_effort = "high".to_string();
    let mut menu_open = false;
    let mut effort_menu_open = false;
    let mut sent_turns: Vec<String> = Vec::new();
    let mut send_polled = false;
    let mut state_poll_count: usize = 0;
    let mut probe_count = 0;
    let mut attempt_index: usize = 0;
    let mut network_enabled = false;

    while let Some(Ok(msg)) = ws.next().await {
        let WsMsg::Text(txt) = msg else { continue };
        let Ok(req) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let id = req.get("id").and_then(Value::as_u64).unwrap_or(0);
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or(json!({}));

        let result = match method {
            "Target.createTarget" if is_browser => {
                let n = st.next_id.fetch_add(1, Ordering::SeqCst);
                let tid = format!("MOCK_TARGET_{n}");
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("about:blank")
                    .to_string();
                st.targets.lock().unwrap().push((tid.clone(), url));
                json!({"targetId": tid})
            }
            "Target.getTargetInfo" if is_browser => {
                let tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                let url = st
                    .targets
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|(id, _)| id == tid)
                    .map(|(_, u)| u.clone())
                    .unwrap_or_else(|| "about:blank".into());
                json!({
                    "targetInfo": {
                        "targetId": tid,
                        "type": "page",
                        "url": url
                    }
                })
            }
            "Target.closeTarget" if is_browser => {
                let tid = params.get("targetId").and_then(Value::as_str).unwrap_or("");
                if !matches!(st.scenario, MockCdpScenario::LingerOnClose) {
                    st.targets.lock().unwrap().retain(|(t, _)| t != tid);
                }
                json!({"success": true})
            }
            "Page.navigate" if matches!(st.scenario, MockCdpScenario::DocumentResponse { .. }) => {
                if let MockCdpScenario::DocumentResponse { main_frame, resource_type, status, url } = &st.scenario {
                    let frame = if *main_frame { "main-frame" } else { "child-frame" };
                    let request = json!({"method":"Network.requestWillBeSent", "params":{
                        "frameId":frame, "requestId":"nav", "type":resource_type, "documentURL":url, "request":{"url":url}
                    }});
                    let _ = ws.send(WsMsg::Text(request.to_string().into())).await;
                    let event = json!({"method":"Network.responseReceived", "params":{
                        "frameId":frame, "requestId":"nav", "type":resource_type, "response":{"status":status,"url":url}
                    }});
                    let _ = ws.send(WsMsg::Text(event.to_string().into())).await;
                }
                json!({"frameId":"main-frame"})
            }
            "Page.navigate" if matches!(st.scenario, MockCdpScenario::Document403AfterFill) => json!({"frameId":"main-frame"}),
            "Page.navigate" if matches!(st.scenario, MockCdpScenario::HangOnNavigate) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                json!({})
            }
            "Page.enable" | "Runtime.enable" | "Page.navigate" | "Input.dispatchKeyEvent" => {
                if method == "Input.dispatchKeyEvent" {
                    menu_open = false;
                    effort_menu_open = false;
                }
                json!({})
            }
            "Network.enable" => {
                network_enabled = true;
                json!({})
            }
            "Input.dispatchMouseEvent" => {
                assert_eq!(params["type"], "mouseMoved");
                selector_hovered = true;
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params
                    .get("expression")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let Some(payload) = extract_page_payload(expr) else {
                    let reply = json!({"id": id, "result": {"result": {"value": {"error": "internal_error"}}}});
                    let _ = ws.send(WsMsg::Text(reply.to_string().into())).await;
                    continue;
                };
                let op = payload
                    .get("operation")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let args = payload.get("args").cloned().unwrap_or(json!({}));

                let val = match op {
                    "ready" => {
                        attempt_index = st.attempts.fetch_add(1, Ordering::SeqCst) + 1;
                        if let (MockCdpScenario::RegularReadback { mismatch, interruption }, Some(path)) = (&st.scenario, args.get("sessionPath").and_then(Value::as_str)) {
                            assert_eq!(path, "/app/regularthread1234");
                            assert_eq!(args["recoveryReadback"], true);
                            if *mismatch == "model" { selected_model = "gemini-4-neon".into(); }
                            if *mismatch == "effort" { selected_effort = "medium".into(); }
                            if *interruption == "pending_root" && attempt_index == 2 {
                                json!({"error":"web_idle","detail":"thread_not_persisted"})
                            } else {
                                json!({"ready": true, "responses": 1, "queries": 1, "path": path})
                            }
                        } else if let Some(path) = args.get("sessionPath").and_then(Value::as_str) {
                            json!({"ready": true, "responses": 1, "queries": 1, "path": path})
                        } else {
                            json!({"ready": true, "responses": 0, "queries": 0, "path": "/app"})
                        }
                    }
                    "probe-ui" => match &st.scenario {
                        MockCdpScenario::DelayedComposer => {
                            probe_count += 1;
                            json!({
                                "authenticated": true, "hasAccountAvatar": true, "readyComplete": true,
                                "hasEditor": probe_count >= 8, "hasModeButton": probe_count >= 7
                            })
                        }
                        MockCdpScenario::GuestSignedOut => json!({
                            "authenticated": true,
                            "signedOut": false,
                            "hasAccountAvatar": false,
                            "readyComplete": true,
                            "hasModeButton": true,
                            "hasEditor": true,
                            "hasTemporaryToggle": false,
                            "hasTaskPicker": false,
                            "modeButtonText": "Auto",
                            "models": [],
                            "path": "/app"
                        }),
                        _ => json!({
                            "authenticated": true,
                            "hasModeButton": true,
                            "hasEditor": true,
                            "hasTemporaryToggle": true,
                            "hasTaskPicker": true,
                            "modeButtonText": "Carbon 高",
                            "models": ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"],
                            "path": "/app"
                        }),
                    },
                    "temporary" => {
                        temp_active = true;
                        json!({"active": true})
                    }
                    "regular" => {
                        if matches!(st.scenario, MockCdpScenario::RegularPreSubmitRetry) && attempt_index == 1 {
                            json!({"error": "web_idle"})
                        } else {
                            regular_active = true;
                            json!({"active": true})
                        }
                    }
                    "regular-readback" => {
                        assert_eq!(args["sessionPath"], "/app/regularthread1234");
                        assert_eq!(args["prompts"], json!(["readback fixture"]));
                        assert_eq!(args["queryTexts"], json!(["readback fixture"]));
                        regular_readback = true;
                        json!({"confirmed": true})
                    }
                    "task" => {
                        task_active = true;
                        selected_effort = "default".into();
                        json!({"active": true})
                    }
                    "open-menu" => {
                        menu_open = true;
                        effort_menu_open = false;
                        json!({"clicked": true})
                    }
                    "menu" => {
                        let models = if menu_open && !matches!(st.scenario, MockCdpScenario::GuestSignedOut)
                            && !(effort_menu_open && matches!(st.scenario, MockCdpScenario::ExclusiveEffortMenu { .. })) {
                            json!([
                                ["auto", selected_model == "auto"],
                                ["gemini-4-carbon", selected_model == "gemini-4-carbon"],
                                ["gemini-4-neon", selected_model == "gemini-4-neon"],
                                ["gemini-4-hydrogen", selected_model == "gemini-4-hydrogen"]
                            ])
                        } else {
                            json!([])
                        };
                        let efforts = if effort_menu_open {
                            json!([
                                ["low", selected_effort == "low"],
                                ["medium", selected_effort == "medium"],
                                ["high", selected_effort == "high"]
                            ])
                        } else {
                            json!([])
                        };
                        json!({"models": models, "efforts": efforts})
                    }
                    "model" => {
                        if let Some(v) = args.get("value").and_then(Value::as_str) {
                            selected_model = v.to_string();
                        }
                        menu_open = false;
                        json!({"clicked": true})
                    }
                    "effort-menu" => {
                        assert_ne!(selected_model, "auto", "Auto must skip the thinking level menu");
                        effort_menu_open = true;
                        if matches!(st.scenario, MockCdpScenario::ExclusiveEffortMenu { drift_model: true }) {
                            selected_model = "gemini-4-neon".into();
                        }
                        json!({"clicked": true})
                    }
                    "effort" => {
                        if let Some(v) = args.get("value").and_then(Value::as_str) {
                            selected_effort = v.to_string();
                        }
                        menu_open = false;
                        effort_menu_open = false;
                        json!({"clicked": true})
                    }
                    op @ ("fill" | "send") if matches!(st.scenario, MockCdpScenario::PickerDriftBeforeClick) && attempt_index == 1 && op == if regular_active { "send" } else { "fill" } => {
                        json!({"error":"selection_mismatch"})
                    }
                    "fill" => {
                        st.has_draft.store(true, Ordering::SeqCst);
                        if matches!(st.scenario, MockCdpScenario::Document403AfterFill) {
                            let event = json!({"method":"Network.responseReceived", "params":{
                                "frameId":"main-frame","type":"Document","response":{"status":403,"url":"https://gemini.google.com/app"}
                            }});
                            let _ = ws.send(WsMsg::Text(event.to_string().into())).await;
                        }
                        json!({})
                    },
                    "send" if matches!(st.scenario, MockCdpScenario::SendBecomesReadyLate) && !send_polled => {
                        send_polled = true;
                        json!({"submitted":false})
                    }
                    "send" if matches!(st.scenario, MockCdpScenario::WaitBeforeSubmit) => json!({"submitted":false}),
                    "send" => {
                        if matches!(st.scenario, MockCdpScenario::RegularChat { .. } | MockCdpScenario::RegularReadback { .. } | MockCdpScenario::RegularPreSubmitRetry | MockCdpScenario::RegularSendReplyLost) {
                            assert!(regular_active && !temp_active && !task_active);
                            assert_eq!(args["model"], selected_model);
                            assert_eq!(args["effort"], selected_effort);
                        }
                        if selected_model == "auto" {
                            assert_eq!(args["model"], "gemini-auto");
                            assert_eq!(args["effort"], "auto");
                            assert!(!menu_open && !effort_menu_open);
                        }
                        if matches!(st.scenario, MockCdpScenario::ExclusiveEffortMenu { .. }) {
                            assert_eq!(args["model"], selected_model);
                            assert_eq!(args["effort"], selected_effort);
                            assert!(!menu_open && !effort_menu_open);
                        }
                        let text = args
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        sent_turns.push(text.clone());
                        st.submitted_prompts.lock().unwrap().push(text);
                        state_poll_count = 0;

                        // Inject passive Network 429 event right after send if configured
                        if matches!(st.scenario, MockCdpScenario::PassiveNetwork429)
                            && network_enabled
                        {
                            let ev = json!({
                                "method": "Network.responseReceived",
                                "params": {
                                    "response": {
                                        "url": "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate",
                                        "status": 429
                                    }
                                }
                            });
                            let _ = ws.send(WsMsg::Text(ev.to_string().into())).await;
                        }
                        if matches!(st.scenario, MockCdpScenario::RegularSendReplyLost) {
                            json!({"error":"browser_unavailable"})
                        } else {
                            json!({"submitted": true})
                        }
                    }
                    "clear-draft" => {
                        st.has_draft.store(false, Ordering::SeqCst);
                        json!({"cleared": true})
                    }
                    "state" => {
                        state_poll_count += 1;
                        let turn = args.get("turn").and_then(Value::as_u64).unwrap_or(0) as usize;
                        let last_prompt = sent_turns.get(turn).cloned().unwrap_or_default();
                        let include_thoughts = args
                            .get("includeThoughts")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);

                        match &st.scenario {
                            MockCdpScenario::RegularReadback { mismatch, interruption } => {
                                if regular_readback {
                                    assert!(sent_turns.is_empty());
                                    json!({"path":"/app/regularthread1234","thread":"/app/regularthread1234","task":false,"queries":1,"responses":1,"complete":true,"generating":false,"body":if *mismatch == "answer" { "different answer" } else { "saved answer" },"thoughts":"","queryMatches":true,"queryTexts":["readback fixture"],"temporary":false})
                                } else if !interruption.is_empty() {
                                    assert!(regular_active && sent_turns.len() == 1);
                                    if state_poll_count == 1 || *interruption == "soft" {
                                        let path = if *interruption == "no_binding" { "/app" } else { "/app/regularthread1234" };
                                        let complete = *interruption == "completed_then_network";
                                        json!({"path":path,"thread":path,"task":false,"queries":1,"responses":if complete { 1 } else { 0 },"complete":complete,"generating":!complete,"body":if complete { "first answer" } else { "" },"thoughts":"","queryMatches":true,"queryTexts":["readback fixture"],"temporary":false})
                                    } else {
                                        if *interruption == "rate_limit" && network_enabled {
                                            let event = json!({"method":"Network.responseReceived","params":{"response":{"url":"https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate","status":429}}});
                                            let _ = ws.send(WsMsg::Text(event.to_string().into())).await;
                                        }
                                        json!({"error":"web_network"})
                                    }
                                } else {
                                    assert!(regular_active && sent_turns.len() == 1);
                                    json!({"path":"/app/regularthread1234","thread":"/app/regularthread1234","task":false,"queries":1,"responses":1,"complete":false,"generating":false,"selectionPending":true,"hydratingPicker":true,"regularPickerDrift":true,"readbackNeeded":true,"candidateBody":"saved answer","candidateThoughts":"","candidateQueries":["readback fixture"],"body":"","thoughts":"","queryMatches":true,"temporary":false})
                                }
                            }
                            MockCdpScenario::RegularChat { fail_after_submit } => {
                                assert!(regular_active && !sent_turns.is_empty());
                                if *fail_after_submit {
                                    json!({"error": "web_generation"})
                                } else if state_poll_count <= 2 {
                                    json!({
                                        "path": "/app/regularthread1234",
                                        "thread": "/app/regularthread1234",
                                        "task": false,
                                        "queries": sent_turns.len(),
                                        "responses": sent_turns.len(),
                                        "selectionPending": true,
                                        "hydratingPicker": state_poll_count == 2,
                                        "regularPickerDrift": state_poll_count == 2,
                                        "selectorHover": if state_poll_count == 2 { json!({"x": 300, "y": 390}) } else { Value::Null },
                                        "complete": false,
                                        "generating": true,
                                        "body": "",
                                        "thoughts": "",
                                        "queryMatches": true,
                                        "temporary": false
                                    })
                                } else {
                                    assert!(selector_hovered, "hover must run when the composer appears after the first pending frame");
                                    json!({
                                        "path": "/app/regularthread1234",
                                        "thread": "/app/regularthread1234",
                                        "task": false,
                                        "queries": sent_turns.len(),
                                        "responses": sent_turns.len(),
                                        "complete": true,
                                        "regularPickerDrift": true,
                                        "generating": false,
                                        "body": last_prompt,
                                        "thoughts": "",
                                        "queryMatches": true,
                                        "temporary": false
                                    })
                                }
                            }
                            MockCdpScenario::PostSubmitAutoReset => {
                                assert!(!sent_turns.is_empty());
                                json!({"error": "selection_mismatch", "detail": "selected_model_auto"})
                            }
                            MockCdpScenario::Streaming {
                                reasoning_steps,
                                text_steps,
                            } => {
                                let total_steps = reasoning_steps.len().max(text_steps.len()).max(1);
                                let idx = (state_poll_count - 1).min(total_steps - 1);
                                let done = state_poll_count > total_steps;
                                let body = text_steps
                                    .get(idx.min(text_steps.len().saturating_sub(1)))
                                    .cloned()
                                    .unwrap_or_default();
                                let thoughts = if include_thoughts {
                                    reasoning_steps
                                        .get(idx.min(reasoning_steps.len().saturating_sub(1)))
                                        .cloned()
                                        .unwrap_or_default()
                                } else {
                                    String::new()
                                };
                                json!({
                                    "path": "/app",
                                    "thread": if task_active { "/app/mockthread1234" } else { "/app" },
                                    "task": task_active,
                                    "queries": sent_turns.len(),
                                    "responses": sent_turns.len(),
                                    "complete": done,
                                    "generating": !done,
                                    "body": body,
                                    "thoughts": thoughts,
                                    "queryMatches": true,
                                    "temporary": temp_active
                                })
                            }
                            MockCdpScenario::PassiveNetwork429 => {
                                // Keep generating so Network 429 fast-fails before completion
                                json!({
                                    "path": "/app",
                                    "thread": null,
                                    "task": task_active,
                                    "queries": sent_turns.len(),
                                    "responses": sent_turns.len(),
                                    "complete": false,
                                    "generating": true,
                                    "body": "",
                                    "thoughts": "",
                                    "queryMatches": true,
                                    "temporary": temp_active
                                })
                            }
                            MockCdpScenario::TransientRetry {
                                fail_count,
                                final_body,
                            } => {
                                if attempt_index <= *fail_count {
                                    json!({"error": "web_generation"})
                                } else {
                                    json!({
                                        "path": "/app",
                                        "thread": if task_active { "/app/mockthread1234" } else { "/app" },
                                        "task": task_active,
                                        "queries": sent_turns.len(),
                                        "responses": sent_turns.len(),
                                        "complete": true,
                                        "generating": false,
                                        "body": final_body,
                                        "thoughts": "",
                                        "queryMatches": true,
                                        "temporary": temp_active
                                    })
                                }
                            }
                            MockCdpScenario::RegularPreSubmitRetry | MockCdpScenario::PickerDriftBeforeClick if regular_active => {
                                assert!(regular_active && sent_turns.len() == 1);
                                json!({"path":"/app/regularthread1234","thread":"/app/regularthread1234","task":false,"queries":1,"responses":1,"complete":true,"generating":false,"body":last_prompt,"thoughts":"","queryMatches":true,"queryTexts":["retry fixture"],"temporary":false})
                            }
                            MockCdpScenario::RegularSendReplyLost => json!({"error":"internal_error"}),
                            MockCdpScenario::WaitBeforeSubmit | MockCdpScenario::HangOnNavigate | MockCdpScenario::SendBecomesReadyLate => json!({"error":"internal_error"}),
                            MockCdpScenario::PickerDriftBeforeClick | MockCdpScenario::RegularPreSubmitRetry | MockCdpScenario::EchoAndChunkAck | MockCdpScenario::ExclusiveEffortMenu { .. } | MockCdpScenario::DocumentResponse { .. } | MockCdpScenario::Document403AfterFill => {
                                // Check if this is a chunk requesting GEMINI_ACK_<token>
                                let body = if let Some(pos) = last_prompt.find("GEMINI_ACK_") {
                                    let tok: String = last_prompt[pos..]
                                        .chars()
                                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                        .collect();
                                    tok
                                } else {
                                    format!("ECHO_TURNS={}:{}", sent_turns.len(), last_prompt)
                                };
                                let path = args.get("sessionPath").and_then(Value::as_str).unwrap_or("/app");
                                let held = last_prompt == "held-session-fixture" && path != "/app";
                                json!({
                                    "path": path,
                                    "thread": if task_active { "/app/mockthread1234" } else { path },
                                    "task": task_active,
                                    "queries": sent_turns.len(),
                                    "responses": sent_turns.len(),
                                    "complete": !held,
                                    "generating": held,
                                    "body": if held { String::new() } else { body },
                                    "thoughts": "",
                                    "queryMatches": true,
                                    "temporary": temp_active
                                })
                            }
                            MockCdpScenario::LingerOnClose => json!({
                                "path": "/app",
                                "thread": null,
                                "task": task_active,
                                "queries": sent_turns.len(),
                                "responses": sent_turns.len(),
                                "complete": true,
                                "generating": false,
                                "body": "linger-ok",
                                "thoughts": "",
                                "queryMatches": true,
                                "temporary": temp_active
                            }),
                            MockCdpScenario::ToolCallXml(xml) => json!({
                                "path": "/app",
                                "thread": null,
                                "task": task_active,
                                "queries": sent_turns.len(),
                                "responses": sent_turns.len(),
                                "complete": true,
                                "generating": false,
                                "body": xml,
                                "thoughts": "",
                                "queryMatches": true,
                                "temporary": temp_active
                            }),
                            MockCdpScenario::GuestSignedOut => json!({"error": "signed_out"}),
                            MockCdpScenario::DelayedComposer => unreachable!(),
                        }
                    }
                    _ => json!({"error": "internal_error"}),
                };

                json!({"result": {"value": val}})
            }
            _ => json!({}),
        };

        let reply = json!({"id": id, "result": result});
        if ws.send(WsMsg::Text(reply.to_string().into())).await.is_err() {
            break;
        }
    }
}

fn fast_cdp_opts(http_base: &str) -> CdpRunOptions {
    let selectors = load_selectors(None).unwrap();
    let mut opts = CdpRunOptions::default_for(http_base.to_string(), 1, selectors);
    opts.pause_ms = 5;
    opts.backoff_ms = 1;
    opts.close_timeout_ms = 200;
    opts.temporary_settle_ms = 500;
    opts.startup_timeout_ms = 3000;
    opts.retry_min_remaining_ms = 500;
    opts
}

fn make_req(prompt: &str, mode: &str, effort: &str) -> WorkerRequest {
    WorkerRequest {
        prompt: prompt.to_string(),
        model: "gemini-4-carbon".to_string(),
        effort: effort.to_string(),
        mode: Some(mode.to_string()),
        timeout_sec: 30,
        expect_json_object: None,
        include_thoughts: None,
        session_id: None,
        first_signal_timeout_sec: None,
        stalled_progress_timeout_sec: None,
        max_retries: None,
    }
}

// =============================================================================
// 1. Mock CDP Driver Tests (Streaming, Network 429, 24k Chunking, Retries, WarmTabPool)
// =============================================================================

#[tokio::test]
async fn cdp_explicit_auto_skips_manual_effort_menu_and_keeps_accounting_honest() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let mut req = make_req("auto fixture", "chat", "auto");
    req.model = "gemini-auto".into();
    let env = gwm::cdp::run_cdp_attempt(&req, &fast_cdp_opts(&mock.http_base), None, None)
        .await
        .expect("explicit Auto must select the Auto radio without a level menu");
    assert_eq!(env.model, "gemini-auto");
    assert_eq!(env.effort, "auto");
    assert_eq!(env.to_json_value()["usage"], Value::Null);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_fixed_model_auto_reset_is_not_replayed_or_accepted() {
    let mock = start_mock_cdp(MockCdpScenario::PostSubmitAutoReset).await;
    let mut req = make_req("explicit model only", "chat", "high");
    req.max_retries = Some(3);
    let error = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None)
        .await.expect_err("unverified model must be rejected");
    assert_eq!(error.code, gwm::protocol::SELECTION_MISMATCH);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_regular_chat_binds_thread_and_never_replays() {
    for fail_after_submit in [false, true] {
        let mock = start_mock_cdp(MockCdpScenario::RegularChat { fail_after_submit }).await;
        let mut req = make_req("regular fixture", "regular", "high");
        req.max_retries = Some(3);
        let result = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await;
        if fail_after_submit {
            assert_eq!(result.expect_err("persistent chat must not replay").code, WEB_GENERATION);
        } else {
            let env = result.expect("regular conversation must bind its verified thread");
            assert_eq!(env.model, req.model);
            assert_eq!(env.effort, req.effort);
            assert_eq!(env.response, req.prompt);
            assert_eq!(env.session_id.as_deref(), Some("/app/regularthread1234"));
        }
        assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cdp_regular_readback_requires_same_saved_selection_and_answer() {
    for mismatch in ["", "model", "effort", "answer"] {
        let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch, interruption: "" }).await;
        let mut req = make_req("readback fixture", "regular", "high");
        req.max_retries = Some(3);
        let result = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await;
        if mismatch.is_empty() {
            let env = result.expect("same saved thread must be verified");
            assert_eq!(env.response, "saved answer");
            assert_eq!(env.session_id.as_deref(), Some("/app/regularthread1234"));
        } else if mismatch == "answer" {
            assert_eq!(result.unwrap_err().code, gwm::protocol::UNSAFE_PAGE);
        } else {
            assert_eq!(result.unwrap_err().code, gwm::protocol::SELECTION_MISMATCH);
        }
        assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cdp_regular_transport_failure_recovers_saved_thread_without_resubmission() {
    let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch: "", interruption: "network" }).await;
    let mut req = make_req("readback fixture", "regular", "high");
    req.max_retries = Some(2);
    let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.expect("reopen the verified saved conversation after transport failure");
    assert_eq!(env.response, "saved answer");
    assert_eq!(env.session_id.as_deref(), Some("/app/regularthread1234"));
    assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_regular_waits_and_reopens_when_saved_thread_is_not_yet_available() {
    let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch: "", interruption: "pending_root" }).await;
    let mut req = make_req("readback fixture", "regular", "high");
    req.timeout_sec = 6;
    req.max_retries = Some(2);
    let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.expect("temporarily unavailable history must be reopened without sending again");
    assert_eq!(env.response, "saved answer");
    assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_regular_reserves_time_to_reopen_a_slow_window() {
    let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch: "", interruption: "soft" }).await;
    let mut req = make_req("readback fixture", "regular", "high");
    req.timeout_sec = 3;
    req.max_retries = Some(1);
    let started = Instant::now();
    let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.expect("soft cutoff must leave time to retrieve the saved turn");
    assert_eq!(env.response, "saved answer");
    assert!(started.elapsed() < Duration::from_secs(req.timeout_sec));
    assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_regular_never_replays_after_uncertain_submission_or_missing_thread() {
    for scenario in [MockCdpScenario::RegularSendReplyLost, MockCdpScenario::RegularReadback { mismatch: "", interruption: "no_binding" }] {
        let mock = start_mock_cdp(scenario).await;
        let mut req = make_req("readback fixture", "regular", "high");
        req.max_retries = Some(3);
        assert!(execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.is_err());
        assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 1);
        assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cdp_regular_zero_retries_disables_automatic_recovery() {
    let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch: "", interruption: "network" }).await;
    let mut req = make_req("readback fixture", "regular", "high");
    req.max_retries = Some(0);
    let error = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.unwrap_err();
    assert_eq!(error.code, gwm::cdp::WEB_NETWORK);
    assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 1);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_send_phase_deadline_prevents_a_late_submission() {
    let mock = start_mock_cdp(MockCdpScenario::SendBecomesReadyLate).await;
    let mut opts = fast_cdp_opts(&mock.http_base);
    opts.send_timeout_ms = 100;
    opts.pause_ms = 150;
    let mut req = make_req("late send fixture", "regular", "high");
    req.max_retries = Some(0);
    let error = execute_cdp_request(&req, &opts, None, None).await.unwrap_err();
    assert_eq!(error.code, gwm::protocol::PROMPT_MISMATCH);
    assert!(mock.state.submitted_prompts.lock().unwrap().is_empty());
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_regular_recovery_rejects_rate_limits_and_changed_completed_answers() {
    for (interruption, expected, opened) in [("rate_limit", WEB_LIMIT, 1), ("completed_then_network", gwm::protocol::UNSAFE_PAGE, 2)] {
        let mock = start_mock_cdp(MockCdpScenario::RegularReadback { mismatch: "", interruption }).await;
        let mut req = make_req("readback fixture", "regular", "high");
        req.max_retries = Some(3);
        let error = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.unwrap_err();
        assert_eq!(error.code, expected);
        assert_eq!(mock.state.attempts.load(Ordering::SeqCst), opened);
        assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cdp_cancel_during_tab_creation_closes_the_owned_target() {
    let mock = start_mock_cdp(MockCdpScenario::HangOnNavigate).await;
    let opts = fast_cdp_opts(&mock.http_base);
    let start = mock.state.next_id.load(Ordering::SeqCst);
    let result = tokio::time::timeout(Duration::from_millis(200), gwm::cdp::ManagedTab::open(&opts, "https://gemini.google.com/app", Instant::now() + Duration::from_secs(3))).await;
    assert!(result.is_err());
    assert!(mock.state.next_id.load(Ordering::SeqCst) > start, "the target must have been created before cancellation");
    let deadline = Instant::now() + Duration::from_secs(1);
    while !mock.state.targets.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn native_session_lock_prevents_overlapping_writes_and_releases_on_cancel() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let opts = fast_cdp_opts(&mock.http_base);
    let id = format!("session{}", gwm::protocol::random_hex_16());
    let mut first = make_req("held-session-fixture", "session", "medium");
    first.session_id = Some(format!("/app/{id}"));
    let first_opts = opts.clone();
    let running = tokio::spawn(async move { execute_cdp_request(&first, &first_opts, None, None).await });
    let deadline = Instant::now() + Duration::from_secs(5);
    while mock.state.submitted_prompts.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().as_slice(), ["held-session-fixture"]);
    let mut next = make_req("same-session-fixture", "session", "medium");
    // The account-qualified alias must contend with the canonical thread path.
    next.session_id = Some(format!("/u/1/app/{id}"));
    let attempts = mock.state.next_id.load(Ordering::SeqCst);
    let error = execute_cdp_request(&next, &opts, None, None).await.unwrap_err();
    assert_eq!(error.code, "GW_BUSY");
    assert_eq!(mock.state.next_id.load(Ordering::SeqCst), attempts, "busy call must not create a tab");
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);

    let mut other = make_req("independent-session-fixture", "session", "medium");
    other.session_id = Some(format!("/app/session{}", gwm::protocol::random_hex_16()));
    let ok = execute_cdp_request(&other, &opts, None, None).await.unwrap();
    assert_eq!(ok.response, "ECHO_TURNS=1:independent-session-fixture");
    assert!(!running.is_finished(), "another session must finish while the first remains active");

    running.abort();
    assert!(running.await.unwrap_err().is_cancelled());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !mock.state.targets.lock().unwrap().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(mock.state.targets.lock().unwrap().is_empty());
    let ok = loop {
        match execute_cdp_request(&next, &opts, None, None).await {
            Ok(env) => break env,
            Err(e) if e.code == "GW_BUSY" && Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("session did not become reusable: {e:?}"),
        }
    };
    assert_eq!(ok.session_id.as_deref(), Some(format!("/app/{id}").as_str()));
    assert_eq!(ok.response, "ECHO_TURNS=1:same-session-fixture");
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().as_slice(), ["held-session-fixture", "independent-session-fixture", "same-session-fixture"]);
    // Successful completion releases the same session too.
    let again = execute_cdp_request(&next, &opts, None, None).await.unwrap();
    assert_eq!(again.response, ok.response);
}

#[tokio::test]
async fn cdp_regular_retries_a_fresh_window_only_before_send() {
    let mock = start_mock_cdp(MockCdpScenario::RegularPreSubmitRetry).await;
    let mut req = make_req("retry fixture", "regular", "high");
    req.max_retries = Some(2);
    let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.expect("pre-submission failure must retry in a fresh window");
    assert_eq!(env.response, "retry fixture");
    assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 2);
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_picker_drift_before_click_restarts_without_duplicate_send() {
    for mode in ["chat", "regular"] {
        let mock = start_mock_cdp(MockCdpScenario::PickerDriftBeforeClick).await;
        let mut req = make_req("retry fixture", mode, "high");
        req.max_retries = Some(1);
        let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.unwrap();
        assert!(env.response.ends_with("retry fixture"));
        assert_eq!(mock.state.attempts.load(Ordering::SeqCst), 2);
        assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 1);
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn cdp_selection_succeeds_when_effort_submenu_replaces_model_radios() {
    let mock = start_mock_cdp(MockCdpScenario::ExclusiveEffortMenu { drift_model: false }).await;
    let opts = fast_cdp_opts(&mock.http_base);
    for model in ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"] {
        for effort in ["low", "medium", "high"] {
            let mut req = make_req("selection fixture", "chat", effort);
            req.model = model.into();
            let env = gwm::cdp::run_cdp_attempt(&req, &opts, None, None)
                .await
                .expect("exclusive effort submenu must complete selection");
            assert_eq!(env.model, model);
            assert_eq!(env.effort, effort);
        }
    }
    assert_eq!(mock.state.submitted_prompts.lock().unwrap().len(), 9);
    assert!(mock.state.targets.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_exclusive_effort_submenu_rejects_model_drift_before_submission() {
    let mock = start_mock_cdp(MockCdpScenario::ExclusiveEffortMenu { drift_model: true }).await;
    let req = make_req("must not submit", "chat", "high");
    let err = gwm::cdp::run_cdp_attempt(&req, &fast_cdp_opts(&mock.http_base), None, None)
        .await
        .expect_err("model must be checked again after effort selection");
    assert_eq!(err.code, gwm::protocol::SELECTION_MISMATCH);
    assert!(mock.state.submitted_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn cdp_live_streaming_with_reasoning_and_usage_null() {
    let mock = start_mock_cdp(MockCdpScenario::Streaming {
        reasoning_steps: vec!["Thinking...".into(), "Thinking... step 2".into()],
        text_steps: vec![
            "Hello ".into(),
            "Hello 世界 ".into(),
            "Hello 世界 🚀".into(),
        ],
    })
    .await;

    let mut req = make_req("greet me", "chat", "high");
    req.include_thoughts = Some(true);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, Some(tx))
        .await
        .expect("cdp streaming should succeed");

    assert_eq!(env.response, "Hello 世界 🚀");
    assert_eq!(env.reasoning.as_deref(), Some("Thinking... step 2"));

    let mut acc_text = String::new();
    let mut acc_reason = String::new();
    let mut saw_complete = false;
    while let Ok(ev) = rx.try_recv() {
        match ev {
            CdpStreamEvent::TextDelta(d) => acc_text.push_str(&d),
            CdpStreamEvent::ReasoningDelta(d) => acc_reason.push_str(&d),
            CdpStreamEvent::Complete(e) => {
                saw_complete = true;
                assert_eq!(e.response, "Hello 世界 🚀");
            }
        }
    }
    assert!(saw_complete);
    assert_eq!(acc_text, "Hello 世界 🚀");
    assert_eq!(acc_reason, "Thinking... step 2");
    assert!(
        mock.state.targets.lock().unwrap().is_empty(),
        "tab must be closed after request"
    );
}

#[tokio::test]
async fn cdp_top_level_gemini_403_stops_without_submitting_or_retrying() {
    let blocked = MockCdpScenario::DocumentResponse { main_frame:true, resource_type:"Document", status:403, url:"https://gemini.google.com/app" };
    for mode in ["chat", "regular"] {
        let mock = start_mock_cdp(blocked.clone()).await;
        let opts = fast_cdp_opts(&mock.http_base);
        let req = make_req("must not send on blocked page", mode, "high");
        let err = execute_cdp_request(&req, &opts, None, None).await.unwrap_err();
        assert_eq!(err.code, "GW_WEB_BLOCKED");
        assert_eq!(mock.state.next_id.load(Ordering::SeqCst), 2, "one navigation, no retries");
        assert!(mock.state.submitted_prompts.lock().unwrap().is_empty());
        assert!(mock.state.targets.lock().unwrap().is_empty());
    }
    let late = start_mock_cdp(MockCdpScenario::Document403AfterFill).await;
    let req = make_req("blocked after fill fixture", "chat", "high");
    assert_eq!(execute_cdp_request(&req, &fast_cdp_opts(&late.http_base), None, None).await.unwrap_err().code, "GW_WEB_BLOCKED");
    assert!(late.state.submitted_prompts.lock().unwrap().is_empty());
    assert_eq!(late.state.next_id.load(Ordering::SeqCst), 2);
    let mock = start_mock_cdp(blocked).await;
    assert_eq!(probe_account_capabilities(&mock.http_base, 1, None).await.unwrap_err().code, "GW_WEB_BLOCKED");
    for scenario in [
        MockCdpScenario::DocumentResponse { main_frame:false, resource_type:"Document", status:403, url:"https://gemini.google.com/app" },
        MockCdpScenario::DocumentResponse { main_frame:true, resource_type:"XHR", status:403, url:"https://gemini.google.com/app" },
        MockCdpScenario::DocumentResponse { main_frame:true, resource_type:"Document", status:403, url:"https://example.invalid/app" },
    ] {
        let mock = start_mock_cdp(scenario).await;
        let req = make_req("unrelated 403 fixture", "chat", "high");
        let env = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None).await.unwrap();
        assert_eq!(env.response, "ECHO_TURNS=1:unrelated 403 fixture");
    }
}

#[tokio::test]
async fn cdp_passive_network_429_fast_fails_with_web_limit() {
    let mock = start_mock_cdp(MockCdpScenario::PassiveNetwork429).await;
    let req = make_req("trigger 429", "chat", "high");
    let started = Instant::now();
    let err = execute_cdp_request(&req, &fast_cdp_opts(&mock.http_base), None, None)
        .await
        .expect_err("HTTP 429 must fail with GW_WEB_LIMIT");
    assert_eq!(err.code, WEB_LIMIT);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "429 must fast-fail without waiting for idle timeout"
    );

    // Regression test: background RotateCookies / ListAccounts requests MUST NOT trigger auth redirect
    assert!(!is_top_level_signin_redirect(
        "Fetch",
        "https://accounts.google.com/RotateCookies",
        "https://gemini.google.com/app",
    ));
    assert!(!is_top_level_signin_redirect(
        "XHR",
        "https://accounts.google.com/ListAccounts",
        "https://gemini.google.com/app",
    ));
    assert!(!is_top_level_signin_redirect(
        "Document",
        "https://accounts.google.com/RotateCookiesPage",
        "https://gemini.google.com/app",
    ));
    assert!(is_top_level_signin_redirect(
        "Document",
        "https://accounts.google.com/v3/signin/identifier",
        "https://accounts.google.com/v3/signin/identifier",
    ));
    assert!(is_top_level_signin_redirect(
        "Document",
        "https://accounts.google.com/ServiceLogin?continue=https://gemini.google.com/app",
        "",
    ));

    // Regression test: 429 filter must fire on StreamGenerate/Document/sorry, NOT auxiliary log/telemetry
    assert!(is_rate_limit_response(
        "Document",
        429,
        "https://www.google.com/sorry/index?continue=https://gemini.google.com/app",
    ));
    assert!(is_rate_limit_response(
        "XHR",
        429,
        "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate",
    ));
    assert!(!is_rate_limit_response(
        "Fetch",
        429,
        "https://gemini.google.com/log?format=json",
    ));
}

#[tokio::test]
async fn cdp_24k_utf16_chunking_with_uuid_ack_and_emoji_safety() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    // Construct a prompt > 25,000 UTF-16 code units containing 4-byte emojis (2 UTF-16 units each)
    let big_prompt = format!("{}END_MARKER", "🚀".repeat(13_000));
    let parts = context_parts(&big_prompt, "testtoken123");
    assert!(parts.len() >= 2, "must split into multiple chunks");

    let req = make_req(&big_prompt, "chat", "high");
    let mut opts = fast_cdp_opts(&mock.http_base);
    opts.upload_threshold_u16 = 0; // Explicitly exercise multi-chunk delivery path
    let env = execute_cdp_request(&req, &opts, None, None)
        .await
        .expect("multi-chunk chat must succeed with UUID ACK");

    assert!(env.response.contains("END_MARKER"));
    let submitted = mock.state.submitted_prompts.lock().unwrap();
    assert_eq!(submitted.len(), parts.len());
    assert!(submitted[0].contains("GEMINI_ACK_"));
}

#[tokio::test]
async fn cdp_chat_retries_transient_errors_but_task_never_retries() {
    // 1. Chat retries up to 5x and succeeds on attempt 3
    let mock_chat = start_mock_cdp(MockCdpScenario::TransientRetry {
        fail_count: 2,
        final_body: "recovered-on-3".into(),
    })
    .await;
    let env = execute_cdp_request(
        &make_req("retry chat", "chat", "high"),
        &fast_cdp_opts(&mock_chat.http_base),
        None,
        None,
    )
    .await
    .expect("chat must recover on 3rd attempt");
    assert_eq!(env.response, "recovered-on-3");
    assert_eq!(mock_chat.state.attempts.load(Ordering::SeqCst), 3);

    // 2. Task MUST NEVER retry (executes exactly once)
    let mock_task = start_mock_cdp(MockCdpScenario::TransientRetry {
        fail_count: 2,
        final_body: "should-not-reach".into(),
    })
    .await;
    let err = execute_cdp_request(
        &make_req("no replay task", "task", "default"),
        &fast_cdp_opts(&mock_task.http_base),
        None,
        None,
    )
    .await
    .expect_err("task must fail immediately without replay");
    assert_eq!(err.code, WEB_GENERATION);
    assert_eq!(
        mock_task.state.attempts.load(Ordering::SeqCst),
        1,
        "mode=task MUST NEVER retry"
    );
}

#[tokio::test]
async fn cdp_warm_tab_pool_and_cleanup_verification_and_account_probe() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let opts = fast_cdp_opts(&mock.http_base);

    // Account capability probe
    let probe = probe_account_capabilities(&mock.http_base, 1, None)
        .await
        .expect("probe_account_capabilities should succeed");
    assert!(probe.authenticated);
    assert!(probe.has_mode_button);
    assert!(probe.has_temporary_toggle);
    assert!(probe.has_task_picker);
    assert_eq!(probe.available_models.len(), 3);

    // WarmTabPool pre-warm + checkout + close_all
    let pool = WarmTabPool::new(Duration::from_secs(60));
    pool.warm_slot(opts.clone()).await;
    let env = execute_cdp_request(&make_req("warm tab", "chat", "high"), &opts, Some(&pool), None)
        .await
        .expect("warm tab request should succeed");
    assert!(env.response.contains("warm tab"));
    pool.close_all().await;

    // LingerOnClose -> GW_CLEANUP_FAILED
    let mock_linger = start_mock_cdp(MockCdpScenario::LingerOnClose).await;
    let err = execute_cdp_request(
        &make_req("linger", "chat", "high"),
        &fast_cdp_opts(&mock_linger.http_base),
        None,
        None,
    )
    .await
    .expect_err("lingering tab must return GW_CLEANUP_FAILED");
    assert_eq!(err.code, CLEANUP_FAILED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gwm_worker_stdio_e2e_against_mock_cdp() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let mut child = Command::new(gwm_bin())
        .args(["worker", "--cdp-url", &mock.http_base, "--slot", "1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gwm worker");

    let mut stdin = child.stdin.take().unwrap();
    let req = json!({
        "prompt": "hello from gwm worker",
        "model": "gemini-4-carbon",
        "effort": "high",
        "mode": "chat",
        "timeout_sec": 30
    });
    writeln!(stdin, "{req}").unwrap();
    stdin.flush().unwrap();

    // Keep stdin open while reading stdout (closing stdin signals disconnect/cancel).
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read worker envelope line");
    drop(stdin);

    let status = child.wait().unwrap();
    assert!(status.success(), "gwm worker failed: line={line:?}");
    let env: Value = serde_json::from_str(&line).expect("valid worker envelope");
    assert_eq!(env["status"], "SUCCESS");
    assert!(env["usage"].is_null());
    assert!(env["response"]
        .as_str()
        .unwrap()
        .contains("hello from gwm worker"));
}

// =============================================================================
// 2. Gateway E2E against Mock CDP: Anthropic, Live SSE, Tool Bridge, GW-MCP-03
// =============================================================================

struct RunningCdpGateway {
    child: Child,
    port: u16,
}

impl RunningCdpGateway {
    fn start(cdp_url: &str, extra_args: &[&str], env_extra: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(gwm_bin());
        cmd.arg("gateway")
            .arg("--cdp-url")
            .arg(cdp_url)
            .arg("--slots")
            .arg("2")
            .arg("--port")
            .arg("0")
            .args(extra_args)
            .env("GWM_GATEWAY_TOKEN", TOKEN)
            .env_remove("GEMINI_WEB_GATEWAY_TOKEN")
            .env("GWM_PACE_FILE", "off")
            .env_remove("GW_PACE_FILE")
            .env_remove("GWM_STATE_DIR")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env_extra {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn gwm gateway --cdp-url");
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read listen url");
        let url = line.trim();
        assert!(
            url.starts_with("http://127.0.0.1:"),
            "unexpected startup line: {url:?}"
        );
        let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();
        Self { child, port }
    }
}

impl Drop for RunningCdpGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[allow(dead_code)]
struct SimpleResp {
    status: u16,
    headers: HashMap<String, String>,
    body: String,
}

fn http_call(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&str>,
) -> SimpleResp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    // An early 404 or 403 can close the connection between separate writes.
    req.push_str(body.unwrap_or_default());
    stream.write_all(req.as_bytes()).unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let txt = String::from_utf8_lossy(&raw).to_string();
    let (head, rest) = txt.split_once("\r\n\r\n").expect("valid http response");
    let mut lines = head.lines();
    let status: u16 = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut hdrs = HashMap::new();
    let mut chunked = false;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_string();
            if kl == "transfer-encoding" && vl.eq_ignore_ascii_case("chunked") {
                chunked = true;
            }
            hdrs.insert(kl, vl);
        }
    }
    let body_out = if chunked {
        let mut out = String::new();
        let mut rem = rest;
        while let Some((sz_hex, after)) = rem.split_once("\r\n") {
            let sz = usize::from_str_radix(sz_hex.trim(), 16).unwrap_or(0);
            if sz == 0 {
                break;
            }
            out.push_str(&after[..sz]);
            rem = &after[sz + 2..];
        }
        out
    } else {
        rest.to_string()
    };
    SimpleResp {
        status,
        headers: hdrs,
        body: body_out,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_cdp_anthropic_live_sse_thoughts_count_tokens_and_gw_mcp_03_health() {
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mock = start_mock_cdp(MockCdpScenario::Streaming {
        reasoning_steps: vec!["Step 1".into(), "Step 1 + Step 2".into()],
        text_steps: vec!["Anthropic ".into(), "Anthropic Live OK".into()],
    })
    .await;

    let gw = RunningCdpGateway::start(
        &mock.http_base,
        &[],
        &[
            ("GWM_LOCK_DIR", lock_dir.to_str().unwrap()),
            ("GWM_LOGIN_LEASE_FILE", tmp.path().join("no-lease").to_str().unwrap()),
        ],
    );

    // 1. GW-MCP-03: /health and /healthz MUST probe /json/version ONLY, NEVER /json/list!
    let r_health = http_call(gw.port, "GET", "/health", &[], None);
    assert_eq!(r_health.status, 200);
    let hjson: Value = serde_json::from_str(&r_health.body).unwrap();
    assert_eq!(hjson["status"], "ok");
    assert_eq!(hjson["cdpReachable"], true);
    assert_eq!(mock.state.version_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        mock.state.list_calls.load(Ordering::SeqCst),
        0,
        "GW-MCP-03 VIOLATION: /health must NEVER call /json/list"
    );

    // 2. Anthropic /v1/messages/count_tokens -> honest input_tokens: null
    let r_ct = http_call(
        gw.port,
        "POST",
        "/v1/messages/count_tokens",
        &[("x-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(r#"{"model":"gemini-4-carbon-chat-high","messages":[{"role":"user","content":"hi"}]}"#),
    );
    assert_eq!(r_ct.status, 200);
    let ct_json: Value = serde_json::from_str(&r_ct.body).unwrap();
    assert!(ct_json["input_tokens"].is_null());

    // 3. Anthropic /v1/messages JSON with x-api-key + X-GW-Include-Thoughts: 1
    let r_anth = http_call(
        gw.port,
        "POST",
        "/v1/messages",
        &[
            ("x-api-key", TOKEN),
            ("Content-Type", "application/json"),
            ("X-GW-Include-Thoughts", "1"),
        ],
        Some(r#"{"model":"gemini-4-carbon-chat-high","max_tokens":1024,"messages":[{"role":"user","content":"hello claude"}]}"#),
    );
    assert_eq!(r_anth.status, 200, "body={}", r_anth.body);
    let anth: Value = serde_json::from_str(&r_anth.body).unwrap();
    assert_eq!(anth["type"], "message");
    assert!(anth["usage"].is_null(), "Anthropic usage MUST be null");
    assert_eq!(anth["content"][0]["type"], "thinking");
    assert_eq!(anth["content"][0]["thinking"], "Step 1 + Step 2");
    assert_eq!(anth["content"][1]["type"], "text");
    assert_eq!(anth["content"][1]["text"], "Anthropic Live OK");

    // 4. Anthropic /v1/messages Live SSE (default on!) + thinking_delta + text_delta
    let r_anth_sse = http_call(
        gw.port,
        "POST",
        "/v1/messages",
        &[
            ("x-api-key", TOKEN),
            ("Content-Type", "application/json"),
            ("X-GW-Include-Thoughts", "1"),
        ],
        Some(r#"{"model":"gemini-4-carbon-chat-high","stream":true,"max_tokens":1024,"messages":[{"role":"user","content":"stream me"}]}"#),
    );
    assert_eq!(r_anth_sse.status, 200);
    assert!(r_anth_sse.body.contains("event: message_start\n"));
    assert!(r_anth_sse.body.contains("thinking_delta"));
    assert!(r_anth_sse.body.contains("text_delta"));
    assert!(r_anth_sse.body.contains("event: message_stop\n"));
    assert!(r_anth_sse.body.contains(r#""usage":null"#));

    // 5. OpenAI Chat Live SSE + X-GW-Verified-Stream: 1 fallback
    let r_chat_live = http_call(
        gw.port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &format!("Bearer {TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"model":"gemini-4-carbon-chat-high","stream":true,"messages":[{"role":"user","content":"live chat"}]}"#),
    );
    assert_eq!(r_chat_live.status, 200);
    assert!(r_chat_live.body.contains("Anthropic Live OK") || r_chat_live.body.contains("Anthropic "));
    assert!(r_chat_live.body.contains("data: [DONE]\n\n"));

    let r_chat_verified = http_call(
        gw.port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &format!("Bearer {TOKEN}")),
            ("Content-Type", "application/json"),
            ("X-GW-Verified-Stream", "1"),
        ],
        Some(r#"{"model":"gemini-4-carbon-chat-high","stream":true,"messages":[{"role":"user","content":"verified chat"}]}"#),
    );
    assert_eq!(r_chat_verified.status, 200);
    assert!(r_chat_verified.body.contains("Anthropic Live OK"));
    assert!(r_chat_verified.body.contains("data: [DONE]\n\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_cdp_tool_bridge_openai_and_anthropic_synthesis() {
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let xml = r#"Let me check the weather.
<client_tool_call name="get_weather">{"city":"Tokyo"}</client_tool_call>"#;
    let mock = start_mock_cdp(MockCdpScenario::ToolCallXml(xml.into())).await;

    let gw = RunningCdpGateway::start(
        &mock.http_base,
        &["--tool-bridge"],
        &[
            ("GWM_LOCK_DIR", lock_dir.to_str().unwrap()),
            ("GWM_LOGIN_LEASE_FILE", tmp.path().join("no-lease").to_str().unwrap()),
        ],
    );

    // OpenAI Chat with tools
    let oai_body = json!({
        "model": "gemini-4-carbon-chat-high",
        "messages": [{"role": "user", "content": "Weather in Tokyo?"}],
        "tools": [{
            "type": "function",
            "function": {
                "name": "get_weather",
                "description": "Fetch weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}
            }
        }]
    })
    .to_string();

    let r_oai = http_call(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", &format!("Bearer {TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        Some(&oai_body),
    );
    assert_eq!(r_oai.status, 200, "body={}", r_oai.body);
    let oai: Value = serde_json::from_str(&r_oai.body).unwrap();
    assert_eq!(oai["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(
        oai["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
        "get_weather"
    );
    assert!(oai["usage"].is_null());

    // Anthropic Messages with tools
    let anth_body = json!({
        "model": "gemini-4-carbon-chat-high",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "Weather in Tokyo?"}],
        "tools": [{
            "name": "get_weather",
            "description": "Fetch weather",
            "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}}
        }]
    })
    .to_string();

    let r_anth = http_call(
        gw.port,
        "POST",
        "/v1/messages",
        &[("x-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(&anth_body),
    );
    assert_eq!(r_anth.status, 200, "body={}", r_anth.body);
    let anth: Value = serde_json::from_str(&r_anth.body).unwrap();
    assert_eq!(anth["stop_reason"], "tool_use");
    assert_eq!(anth["content"][1]["type"], "tool_use");
    assert_eq!(anth["content"][1]["name"], "get_weather");
    assert_eq!(anth["content"][1]["input"]["city"], "Tokyo");
    assert!(anth["usage"].is_null());
}

// =============================================================================
// 3. Native Rust MCP, DurableJobs, MultiAgents, remote_mcp, and CLI ops Tests
// =============================================================================

fn make_echo_worker(dir: &Path, name: &str, sleep_ms: u64) -> PathBuf {
    let p = dir.join(name);
    let script = format!(
        r#"#!/usr/bin/env python3
import json, sys, time
line = sys.stdin.readline()
if not line:
    sys.exit(1)
req = json.loads(line)
if {sleep_ms} > 0:
    time.sleep({sleep_ms} / 1000.0)
out = {{"status": "SUCCESS", "model": req["model"], "effort": req["effort"], "response": str(req["timeout_sec"]) if req["prompt"] == "timeout-budget-fixture" else "ECHO:" + req["prompt"], "usage": None}}
sys.stdout.write(json.dumps(out) + "\n")
sys.stdout.flush()
"#
    );
    fs::write(&p, script).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
    p
}

#[tokio::test]
async fn native_durable_jobs_lifecycle_idempotency_and_cancel() {
    let tmp = TempDir::new().unwrap();
    let tasks_dir = tmp.path().join("tasks");
    fs::create_dir_all(&tasks_dir).unwrap();
    fs::set_permissions(&tasks_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let w1 = make_echo_worker(tmp.path(), "worker-1", 30);
    let pool = SlotPool::new(vec![w1], None).unwrap();
    let jobs = DurableJobs::new(tasks_dir, WorkerBackend::ExternalWorkers(pool)).unwrap();

    for field in ["mode", "effort"] {
        for invalid in [json!(false), json!(123), Value::Null] {
            let mut args = json!({"prompt":"invalid fixture", "model":"gemini-4-neon", "mode":"regular", "effort":"medium", "timeout_sec":30});
            args[field] = invalid;
            let result = jobs.call("gemini_task_start", &args).await;
            assert_eq!(result.unwrap_err().code, "GW_INVALID_REQUEST");
        }
    }

    let rk = "a".repeat(32);
    let started = jobs
        .call(
            "gemini_task_start",
            &json!({
                "prompt": "durable rust job",
                "model": "gemini-4-carbon",
                "effort": "high",
                "timeout_sec": 30,
                "request_key": rk
            }),
        )
        .await
        .unwrap();
    let task_id = started["task_id"].as_str().unwrap().to_string();

    // Idempotent duplicate request_key returns same task_id
    let dup = jobs
        .call(
            "gemini_task_start",
            &json!({
                "prompt": "durable rust job",
                "model": "gemini-4-carbon",
                "effort": "high",
                "timeout_sec": 30,
                "request_key": "a".repeat(32)
            }),
        )
        .await
        .unwrap();
    assert_eq!(dup["task_id"].as_str().unwrap(), task_id);

    // Poll until completed
    let mut final_view = Value::Null;
    for _ in 0..100 {
        let v = jobs
            .call("gemini_task_status", &json!({"task_id": task_id}))
            .await
            .unwrap();
        if v["state"] != "queued" && v["state"] != "running" {
            final_view = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(final_view["state"], "completed");
    assert_eq!(final_view["result"]["response"], "ECHO:durable rust job");
    assert!(final_view["result"]["usage"].is_null());

    // Forget removes record
    let forgot = jobs
        .call("gemini_task_forget", &json!({"task_id": task_id}))
        .await
        .unwrap();
    assert_eq!(forgot["state"], "forgotten");
}

#[tokio::test]
async fn native_multi_agents_parallel_delegation_and_inbox_security() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("agent_state");
    for sub in ["", "inbox", "outbox"] {
        let d = if sub.is_empty() {
            root.clone()
        } else {
            root.join(sub)
        };
        fs::create_dir_all(&d).unwrap();
        fs::set_permissions(&d, fs::Permissions::from_mode(0o700)).unwrap();
    }
    fs::write(root.join("inbox/context.txt"), "approved context data").unwrap();
    fs::set_permissions(root.join("inbox/context.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    // Create a symlink inside inbox to verify O_NOFOLLOW rejection
    std::os::unix::fs::symlink(root.join("inbox/context.txt"), root.join("inbox/bad_link.txt"))
        .unwrap();

    let w1 = make_echo_worker(tmp.path(), "worker-1", 10);
    let w2 = make_echo_worker(tmp.path(), "worker-2", 10);
    let pool = SlotPool::new(vec![w1, w2], None).unwrap();
    let agents = MultiAgents::new(root.clone(), WorkerBackend::ExternalWorkers(pool)).unwrap();

    // Symlink in inbox MUST be rejected (reported as per-role FAILED with GW_INVALID_REQUEST)
    let sym_out = agents
        .execute(&json!({
            "tasks": [{"role": "sec", "prompt": "hi", "inputs": ["bad_link.txt"]}]
        }))
        .await
        .unwrap();
    assert_eq!(sym_out["succeeded"], 0);
    assert_eq!(sym_out["results"][0]["status"], "FAILED");
    assert_eq!(sym_out["results"][0]["error"], "GW_INVALID_REQUEST");

    // Valid parallel delegation
    let out = agents
        .execute(&json!({
            "tasks": [
                {"role": "architect", "prompt": "review design", "inputs": ["context.txt"]},
                {"role": "auditor", "prompt": "check security"}
            ]
        }))
        .await
        .unwrap();
    let results = out["results"].as_array().unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["role"], "architect");
    assert_eq!(results[0]["status"], "SUCCESS");
    assert!(results[0]["response"]
        .as_str()
        .unwrap()
        .contains("approved context data"));
    let outbox_rel = results[0]["file"].as_str().unwrap();
    assert!(root.join(outbox_rel).is_file());
    assert_eq!(results[1]["role"], "auditor");
    assert_eq!(results[1]["status"], "SUCCESS");
}

#[test]
fn gwm_mcp_stdio_jsonrpc_handshake_and_gemini_ask() {
    let tmp = TempDir::new().unwrap();
    let w1 = make_echo_worker(tmp.path(), "worker-1", 0);
    let mut child = Command::new(gwm_bin())
        .args(["mcp", "--worker", w1.to_str().unwrap()])
        .env_remove("GWM_PACE_FILE")
        .env_remove("GW_PACE_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gwm mcp");

    let mut stdin = child.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"test","version":"1"}}})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"gemini_ask","arguments":{"prompt":"ping mcp","model":"gemini-4-carbon","effort":"high","timeout_sec":30}}})
    )
    .unwrap();
    stdin.flush().unwrap();

    // Read all 3 responses before closing stdin (EOF aborts in-flight requests).
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    for _ in 0..3 {
        let mut line = String::new();
        reader.read_line(&mut line).expect("read mcp reply");
        lines.push(serde_json::from_str::<Value>(&line).expect("valid mcp json"));
    }
    let schema = &lines[1]["result"]["tools"][0]["inputSchema"];
    assert_eq!(schema["properties"]["timeout_sec"]["default"], 3600);
    assert!(!schema["required"].as_array().unwrap().contains(&json!("timeout_sec")));
    writeln!(stdin, "{}", json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"gemini_ask","arguments":{"prompt":"timeout-budget-fixture","model":"gemini-4-carbon","effort":"high"}}})).unwrap();
    stdin.flush().unwrap();
    let mut reply = String::new();
    reader.read_line(&mut reply).unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    let default_env: Value = serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(default_env["response"], "3600");
    drop(stdin);
    let status = child.wait().unwrap();
    assert!(status.success(), "gwm mcp failed");
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["result"]["serverInfo"]["name"], "gwm-mcp");
    assert_eq!(lines[1]["result"]["tools"][0]["name"], "gemini_ask");
    assert_eq!(lines[2]["result"]["isError"], false);
    let inner: Value =
        serde_json::from_str(lines[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(inner["response"], "ECHO:ping mcp");
    assert!(inner["usage"].is_null());
}

#[tokio::test]
async fn remote_mcp_stealth_404_fail2ban_and_scoped_token_auth() {
    let tmp = TempDir::new().unwrap();
    let w1 = make_echo_worker(tmp.path(), "worker-1", 0);
    let pool = SlotPool::new(vec![w1], None).unwrap();

    let stealth = generate_stealth_secret();
    let master = generate_stealth_secret();
    let cfg = RemoteMcpConfig {
        host: "127.0.0.1".into(),
        port: 0,
        stealth_secret: stealth.clone(),
        master_secret: master.clone(),
        idle_timeout_min: 10,
        allow_query_token: false,
        max_timeout_sec: 30,
    };

    // Unit-check Fail2Ban state machine
    let mut f2b = Fail2BanState::new();
    let ip: std::net::IpAddr = "127.0.0.1".parse().unwrap();
    for _ in 0..4 {
        f2b.record_failure(ip);
        assert!(!f2b.is_banned(ip));
    }
    f2b.record_failure(ip);
    assert!(f2b.is_banned(ip), "5th failure must ban IP for 15 minutes");

    // Token mint + verify
    let revoked = HashSet::new();
    let (tok, _minted_claims) =
        mint_scoped_token(&master, 300, "full", Some("127.0.0.1".into())).unwrap();
    let claims = verify_scoped_token(&master, &tok, Some(ip), &revoked).unwrap();
    assert_eq!(claims.scope, "full");
    let other_ip: std::net::IpAddr = "127.0.0.2".parse().unwrap();
    assert!(verify_scoped_token(&master, &tok, Some(other_ip), &revoked).is_err());

    // Keep serve_remote_mcp compile/config validation verified
    let mut bad_cfg = cfg;
    bad_cfg.host = "0.0.0.0".into();
    assert!(serve_remote_mcp(WorkerBackend::ExternalWorkers(pool), bad_cfg)
        .await
        .is_err());
}

#[tokio::test]
async fn cli_ops_init_doctor_connect_and_relay_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let state_dir = tmp.path().join("state");
    let config_dir = tmp.path().join("config");

    let init1 = init_workspace(
        state_dir.clone(),
        config_dir.clone(),
        3,
        8877,
        "http://127.0.0.1:29333",
        "",
        false,
    )
    .unwrap();
    assert_eq!(init1["token_created"], true);
    assert_eq!(init1["slots"], 3);
    assert_eq!(fs::metadata(&state_dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(
        fs::metadata(config_dir.join("gateway.env"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // Re-init preserves token without --force
    let init2 = init_workspace(
        state_dir.clone(),
        config_dir.clone(),
        3,
        8877,
        "http://127.0.0.1:29333",
        "",
        false,
    )
    .unwrap();
    assert_eq!(init2["token_created"], false);
    assert_eq!(init1["token_preview"], init2["token_preview"]);

    // --force rotates token
    let init3 = init_workspace(
        state_dir.clone(),
        config_dir.clone(),
        3,
        8877,
        "http://127.0.0.1:29333",
        "",
        true,
    )
    .unwrap();
    assert_eq!(init3["token_created"], true);
    assert_ne!(init1["token_preview"], init3["token_preview"]);

    // Offline doctor succeeds
    let report = run_doctor(
        Some(state_dir.clone()),
        Some(config_dir.clone()),
        None,
        None,
        true,
        false,
    )
    .await;
    assert_eq!(report["ok"], true, "doctor should pass offline: {report}");

    // Loosening gateway.env permissions causes doctor to fail
    fs::set_permissions(
        config_dir.join("gateway.env"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let bad_report = run_doctor(
        Some(state_dir.clone()),
        Some(config_dir.clone()),
        None,
        None,
        true,
        false,
    )
    .await;
    assert_eq!(bad_report["ok"], false, "loose 0644 gateway.env must fail doctor");

    // gwm connect dry-run prints masked config for claude/codex/pi/agy/mcp
    for client in ["claude", "codex", "pi", "agy", "mcp"] {
        let res = run_connect(client, false, false, false, "gemini-4-carbon-chat-high").unwrap();
        assert_eq!(res["client"], client);
        assert!(res.as_object().unwrap().len() >= 2);
    }

    // gwm relay install -> status -> uninstall
    let relay_dir = tmp.path().join("relay-plugin");
    let inst = run_relay("install", Some(relay_dir.clone())).unwrap();
    assert_eq!(inst["status"], "installed");
    assert_eq!(
        run_relay("status", Some(relay_dir.clone())).unwrap()["installed"],
        true
    );
    let uninst = run_relay("uninstall", Some(relay_dir.clone())).unwrap();
    assert_eq!(uninst["status"], "uninstalled");
    assert_eq!(
        run_relay("status", Some(relay_dir)).unwrap()["installed"],
        false
    );

    // Config validation rejects non-loopback CDP and shell-metachar proxy
    assert!(parse_cdp_url("http://0.0.0.0:29229").is_err());
    assert!(parse_cdp_url("http://198.51.100.1:29229").is_err());
    assert!(validate_proxy_url("http://127.0.0.1:8080;id").is_err());
    assert!(validate_proxy_url("socks5://127.0.0.1:1080").is_ok());

    // Tool bridge helper sanity
    let tools_val = json!([{
        "type": "function",
        "function": {"name": "search", "description": "web", "parameters": {"type": "object"}}
    }]);
    let tools = normalize_tools(Some(&tools_val));
    assert_eq!(tools.len(), 1);
    let instr = build_tool_bridge_instruction(&tools, None);
    assert!(instr.contains("<client_tool_call"));
    let (rem, calls) = extract_tool_calls(
        r#"Hi <client_tool_call name="search">{"q":"rust"}</client_tool_call>"#,
    );
    assert_eq!(rem, "Hi");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "search");
}

#[tokio::test]
async fn cli_ops_login_zero_focus_steal_15min_expiry_and_lease_cleanup() {
    // 1. Focus-safety invariant: NEVER probe while user is typing password/2FA on accounts.google.com
    assert!(!login_tabs_ready_to_probe(&[]));
    assert!(!login_tabs_ready_to_probe(&[
        json!({"type": "page", "url": "https://gemini.google.com/app"}),
        json!({"type": "page", "url": "https://accounts.google.com/v3/signin/identifier"}),
    ]));
    assert!(!login_tabs_ready_to_probe(&[
        json!({"type": "page", "url": "https://myaccount.google.com/security"}),
    ]));
    assert!(login_tabs_ready_to_probe(&[
        json!({"type": "page", "url": "https://gemini.google.com/app"}),
    ]));

    // 2. Live Mock CDP login flow: acquires lock & lease, detects authenticated session, cleans up lease & lock on exit
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    let lease_file = tmp.path().join("approved");

    let out = run_login_with_options(
        900,
        Some(mock.http_base.clone()),
        false,
        "127.0.0.1".into(),
        0,
        false,
        false,
        Some(lock_dir.clone()),
        Some(lease_file.clone()),
    )
    .await
    .expect("run_login_with_options should succeed");

    assert_eq!(out["authenticated"], true);
    assert_eq!(out["expires_in_sec"], 900);
    assert_eq!(out["available_models"].as_array().unwrap().len(), 3);
    assert!(
        !lease_file.exists(),
        "temporary login lease file MUST be removed automatically on exit"
    );

    // Verify alpha-mcp.lock is cleanly released (non-blocking exclusive flock must succeed)
    let lock_path = lock_dir.join("alpha-mcp.lock");
    assert!(lock_path.is_file());
    let c_lock = std::ffi::CString::new(lock_path.to_str().unwrap()).unwrap();
    let fd = unsafe { libc::open(c_lock.as_ptr(), libc::O_RDWR) };
    assert!(fd >= 0);
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    unsafe { libc::close(fd) };
    assert_eq!(rc, 0, "alpha-mcp.lock MUST be released after gwm login exits");

    // Regression: `--force` on an already-authenticated Chrome MUST NOT immediately auto-close at t=0
    // before the user has entered AccountChooser / sign-in or clicked "完成登录并关闭".
    let t0 = Instant::now();
    let forced = run_login_with_options(
        1,
        Some(mock.http_base.clone()),
        false,
        "127.0.0.1".into(),
        0,
        true,
        false,
        Some(lock_dir),
        Some(lease_file.clone()),
    )
    .await
    .expect("forced login should wait until timeout without panicking");
    assert!(
        t0.elapsed() >= Duration::from_millis(850),
        "gwm login --force closed prematurely on pre-existing session in {:?}",
        t0.elapsed()
    );
    assert_eq!(forced["authenticated"], false);
    assert!(!lease_file.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_login_host_validation_stealth_404_and_html_serving() {
    // Host validation: loopback + private LAN + Tailscale allowed; 0.0.0.0 & public IPs rejected
    assert!(validate_web_login_host("127.0.0.1").is_ok());
    assert!(validate_web_login_host("localhost").is_ok());
    assert!(validate_web_login_host("::1").is_ok());
    assert!(validate_web_login_host("192.168.1.50").is_ok());
    assert!(validate_web_login_host("10.0.0.5").is_ok());
    assert!(validate_web_login_host("172.16.0.5").is_ok());
    assert!(validate_web_login_host("100.64.1.2").is_ok());
    assert!(validate_web_login_host("0.0.0.0").is_err());
    assert!(validate_web_login_host("::").is_err());
    assert!(validate_web_login_host("8.8.8.8").is_err());
    assert!(validate_web_login_host("198.51.100.1").is_err());

    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let srv = start_web_login_server(mock.http_base.clone(), "127.0.0.1", 0, 900)
        .await
        .expect("start_web_login_server");
    let port = srv.bind_addr.port();

    // Wrong path / wrong token -> empty 404
    let r_bad = http_call(port, "GET", "/login/wrong-token", &[], None);
    assert_eq!(r_bad.status, 404);
    assert!(r_bad.body.is_empty());

    // Valid one-click link -> 200 HTML with DENY framing & no-store
    let r_ok = http_call(port, "GET", &format!("/login/{}", srv.token), &[], None);
    assert_eq!(r_ok.status, 200);
    assert_eq!(
        r_ok.headers.get("x-frame-options").map(String::as_str),
        Some("DENY")
    );
    assert_eq!(
        r_ok.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert!(r_ok.body.contains(&srv.token));
    assert!(r_ok.body.contains("Page") || r_ok.body.contains("canvas"));

    srv.stop().await;
}

// =============================================================================
// 4. Property-Based Tests (proptest)
// =============================================================================

proptest! {
    #[test]
    fn prop_live_sse_encoder_roundtrip_all_routes(
        chunks in proptest::collection::vec("[\\PC\\n\\r\u{4e00}-\u{9fff}🚀🦀\"\\\\]{0,40}", 1..8),
        reasoning_chunks in proptest::collection::vec("[a-zA-Z0-9 中🚀]{0,20}", 0..4),
    ) {
        let full_text: String = chunks.concat();
        let full_reason: String = reasoning_chunks.concat();
        let include_thoughts = !full_reason.is_empty();

        for route in [WireRoute::Chat, WireRoute::Responses, WireRoute::Anthropic, WireRoute::Gemini] {
            let mut enc = LiveSseEncoder::new(route, "gemini-4-carbon-chat-high".into());
            let mut wire = String::new();
            for rc in &reasoning_chunks {
                if !rc.is_empty() {
                    wire.push_str(&enc.push_reasoning_delta(rc));
                }
            }
            for tc in &chunks {
                if !tc.is_empty() {
                    wire.push_str(&enc.push_text_delta(tc));
                }
            }
            let env = WorkerEnvelope {
                model: "gemini-4-carbon-chat-high".into(),
                effort: "high".into(),
                response: full_text.clone(),
                reasoning: if include_thoughts { Some(full_reason.clone()) } else { None },
                session_id: None,
            };
            wire.push_str(&enc.finish(&env));

            // Reconstruct text across all SSE data lines and assert honest usage: null
            let mut recon_text = String::new();
            let mut recon_reason = String::new();
            for line in wire.lines() {
                if let Some(data) = line.strip_prefix("data: ") {
                    if data == "[DONE]" {
                        continue;
                    }
                    let v: Value = serde_json::from_str(data).expect("valid SSE JSON");
                    if let Some(u) = v.get("usage") {
                        prop_assert!(u.is_null(), "usage must be null on {:?}", route);
                    }
                    match route {
                        WireRoute::Chat => {
                            if let Some(c) = v["choices"][0]["delta"]["content"].as_str() {
                                recon_text.push_str(c);
                            }
                            if let Some(r) = v["choices"][0]["delta"]["reasoning_content"].as_str() {
                                recon_reason.push_str(r);
                            }
                        }
                        WireRoute::Responses => {
                            if v["type"] == "response.output_text.delta" {
                                recon_text.push_str(v["delta"].as_str().unwrap_or(""));
                            } else if v["type"] == "response.reasoning_summary_text.delta" {
                                recon_reason.push_str(v["delta"].as_str().unwrap_or(""));
                            }
                        }
                        WireRoute::Anthropic => {
                            if v["type"] == "content_block_delta" {
                                if v["delta"]["type"] == "text_delta" {
                                    recon_text.push_str(v["delta"]["text"].as_str().unwrap_or(""));
                                } else if v["delta"]["type"] == "thinking_delta" {
                                    recon_reason.push_str(v["delta"]["thinking"].as_str().unwrap_or(""));
                                }
                            }
                        }
                        WireRoute::Gemini | WireRoute::Vertex => {
                            if let Some(parts) = v["candidates"][0]["content"]["parts"].as_array() {
                                for p in parts {
                                    if p.get("thought").and_then(Value::as_bool) == Some(true) {
                                        recon_reason.push_str(p["text"].as_str().unwrap_or(""));
                                    } else if let Some(t) = p["text"].as_str() {
                                        recon_text.push_str(t);
                                    }
                                }
                            }
                            prop_assert!(v.get("usageMetadata").is_none());
                        }
                    }
                }
            }
            prop_assert_eq!(recon_text, full_text.clone());
            if include_thoughts {
                prop_assert_eq!(recon_reason, full_reason.clone());
            }
        }
    }

    #[test]
    fn prop_compute_stable_delta_monotonic_and_utf8_safe(
        a in "[a-zA-Z0-9中🚀]{0,30}",
        b in "[a-zA-Z0-9中🚀]{0,30}",
    ) {
        let full = format!("{a}{b}");
        let delta = compute_stable_delta(&a, &full);
        if b.is_empty() {
            prop_assert_eq!(delta, None);
        } else {
            prop_assert_eq!(delta, Some(b.as_str()));
        }
        // Non-prefix edit returns None (never emits corrupt mid-stream edit)
        if !a.is_empty() && !b.is_empty() && !b.starts_with(&a) {
            prop_assert_eq!(compute_stable_delta(&a, &b), None);
        }
    }

    #[test]
    fn prop_remote_mcp_hmac_token_tamper_and_ip_invariants(
        secret in "[a-zA-Z0-9]{32,48}",
        scope in "(full|readonly)",
        ip_suffix in 1u8..250u8,
    ) {
        let ip_str = format!("127.0.0.{ip_suffix}");
        let ip: std::net::IpAddr = ip_str.parse().unwrap();
        let other_ip: std::net::IpAddr = format!("127.0.0.{}", (ip_suffix % 249) + 1).parse().unwrap();
        let revoked = HashSet::new();
        let (tok, _) = mint_scoped_token(&secret, 600, &scope, Some(ip_str)).unwrap();
        let verified = verify_scoped_token(&secret, &tok, Some(ip), &revoked).unwrap();
        prop_assert_eq!(verified.scope, scope);
        // Wrong IP fails
        if ip != other_ip {
            prop_assert!(verify_scoped_token(&secret, &tok, Some(other_ip), &revoked).is_err());
        }
        // Wrong secret fails
        let wrong_secret = format!("{secret}X");
        prop_assert!(verify_scoped_token(&wrong_secret, &tok, Some(ip), &revoked).is_err());
        // Tampered signature byte fails
        let mut bytes = tok.into_bytes();
        let last = bytes.len() - 1;
        bytes[last] = if bytes[last] == b'A' { b'B' } else { b'A' };
        let tampered = String::from_utf8(bytes).unwrap();
        prop_assert!(verify_scoped_token(&secret, &tampered, Some(ip), &revoked).is_err());
    }

    #[test]
    fn prop_tool_bridge_never_panics_and_respects_attr_boundaries(
        prefix in "[a-zA-Z0-9 <>\"'=/-]{0,40}",
        evil in "[a-zA-Z0-9_-]{1,12}",
        real in "[a-zA-Z][a-zA-Z0-9_-]{1,12}",
        val in -1000i64..1000i64,
    ) {
        let payload = format!(
            "{prefix}<client_tool_call data-name=\"{evil}\" name=\"{real}\">{{\"v\":{val}}}</client_tool_call>"
        );
        let (_rem, calls) = extract_tool_calls(&payload);
        prop_assert_eq!(calls.len(), 1);
        prop_assert_eq!(&calls[0].name, &real);
        let parsed_args: Value = serde_json::from_str(&calls[0].arguments).unwrap();
        prop_assert_eq!(parsed_args["v"].as_i64(), Some(val));
        // Unclosed stray tag before a valid tag must not swallow the valid tag
        let stray = format!(
            "<client_tool_call name=\"broken\">oops <client_tool_call name=\"{real}\">{{\"v\":{val}}}</client_tool_call>"
        );
        let (_rem2, calls2) = extract_tool_calls(&stray);
        prop_assert_eq!(calls2.len(), 1);
        prop_assert_eq!(&calls2[0].name, &real);
    }
}

// =============================================================================
// 5. E2E Audit Regression Suite (Every P0/P1 Fix Pinned by Test)
// =============================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_mcp_http_stealth_origin_xff_scope_and_tool_name_regression() {
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let stealth = generate_stealth_secret();
    let master = "remote-mcp-master-secret-for-audit-test-0001";

    let mut child = Command::new(gwm_bin())
        .args([
            "remote-mcp",
            "start",
            "--host",
            "127.0.0.1",
            "--port",
            "0",
            "--cdp-url",
            &mock.http_base,
            "--slots",
            "2",
            "--timeout-sec",
            "7200",
            "--stealth-secret",
            &stealth,
        ])
        .env("GWM_GATEWAY_TOKEN", master)
        .env("GWM_LOCK_DIR", &lock_dir)
        .env("GWM_LOGIN_LEASE_FILE", tmp.path().join("no-lease"))
        .env("GWM_PACE_FILE", "off")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gwm remote-mcp start");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read remote-mcp url");
    let listen_url = line.trim().to_string();
    assert!(
        listen_url.ends_with(&format!("/{stealth}/mcp")),
        "unexpected remote-mcp url: {listen_url}"
    );
    let after_scheme = listen_url.strip_prefix("http://127.0.0.1:").unwrap();
    let port: u16 = after_scheme.split('/').next().unwrap().parse().unwrap();
    let valid_path = format!("/{stealth}/mcp");

    let (full_tok, _) = mint_scoped_token(master, 600, "full", None).unwrap();
    let (ro_tok, _) = mint_scoped_token(master, 600, "readonly", None).unwrap();

    // 1. Wrong path + Origin header MUST return empty 404 (no 403 stealth-path oracle!)
    let r_wrong_origin = http_call(
        port,
        "POST",
        "/wrong-path/mcp",
        &[("Origin", "https://evil.example"), ("X-Forwarded-For", "1.1.1.1")],
        Some("{}"),
    );
    assert_eq!(r_wrong_origin.status, 404);
    assert!(r_wrong_origin.body.is_empty());

    // 2. Valid path + Origin header -> 403
    let r_valid_origin = http_call(
        port,
        "POST",
        &valid_path,
        &[("Origin", "https://evil.example")],
        Some("{}"),
    );
    assert_eq!(r_valid_origin.status, 403);

    // 3. readonly scope token CANNOT invoke tools/call (-32003)
    let r_ro = http_call(
        port,
        "POST",
        &valid_path,
        &[
            ("Authorization", &format!("Bearer {ro_tok}")),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"gemini_ask","arguments":{"prompt":"hi","model":"gemini-4-carbon-chat-high","timeout_sec":30}}}"#),
    );
    assert_eq!(r_ro.status, 200);
    let ro_json: Value = serde_json::from_str(&r_ro.body).unwrap();
    assert_eq!(ro_json["error"]["code"], -32003);

    // 4. full scope token + wrong tool name MUST be rejected with -32602
    let r_bad_tool = http_call(
        port,
        "POST",
        &valid_path,
        &[
            ("Authorization", &format!("Bearer {full_tok}")),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"shell_exec","arguments":{"prompt":"hi","model":"gemini-4-carbon-chat-high","timeout_sec":30}}}"#),
    );
    assert_eq!(r_bad_tool.status, 200);
    let bad_tool_json: Value = serde_json::from_str(&r_bad_tool.body).unwrap();
    assert_eq!(bad_tool_json["error"]["code"], -32602);

    // 5. full scope token + gemini_ask succeeds
    let schema_response = http_call(port, "POST", &valid_path, &[("Authorization", &format!("Bearer {full_tok}")), ("Content-Type", "application/json")], Some(r#"{"jsonrpc":"2.0","id":10,"method":"tools/list"}"#));
    let schema: Value = serde_json::from_str(&schema_response.body).unwrap();
    let input = &schema["result"]["tools"][0]["inputSchema"];
    assert_eq!(input["properties"]["timeout_sec"]["default"], 3600);
    assert_eq!(input["properties"]["timeout_sec"]["maximum"], 7200);
    assert!(!input["required"].as_array().unwrap().contains(&json!("timeout_sec")));
    let r_ok = http_call(
        port,
        "POST",
        &valid_path,
        &[
            ("Authorization", &format!("Bearer {full_tok}")),
            ("Content-Type", "application/json"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"gemini_ask","arguments":{"prompt":"remote audit ok","model":"gemini-4-carbon-chat-high"}}}"#),
    );
    assert_eq!(r_ok.status, 200);
    let ok_json: Value = serde_json::from_str(&r_ok.body).unwrap();
    assert_eq!(ok_json["result"]["isError"], false);

    // Malformed optional fields must not be treated as an omitted mode or effort.
    for field in ["mode", "effort"] {
        for invalid in [json!(false), json!(123), Value::Null] {
            let mut arguments = json!({"prompt":"invalid fixture", "model":"gemini-4-neon-regular", "timeout_sec":1});
            arguments[field] = invalid;
            let request = json!({"jsonrpc":"2.0", "id":11, "method":"tools/call", "params":{"name":"gemini_ask", "arguments":arguments}}).to_string();
            let r = http_call(port, "POST", &valid_path,
                &[("Authorization", &format!("Bearer {full_tok}")), ("Content-Type", "application/json")], Some(&request));
            let response: Value = serde_json::from_str(&r.body).unwrap();
            assert_eq!(response["error"]["code"], -32602, "{field}: {response}");
        }
    }

    // 6. X-Forwarded-For spoofing does NOT bypass Fail2Ban (3 more failures -> total 5 -> banned 404)
    for ip in ["2.2.2.2", "3.3.3.3", "4.4.4.4"] {
        let _ = http_call(
            port,
            "POST",
            "/bad-probe",
            &[("X-Forwarded-For", ip)],
            Some("{}"),
        );
    }
    let r_banned = http_call(
        port,
        "POST",
        &valid_path,
        &[
            ("Authorization", &format!("Bearer {full_tok}")),
            ("Content-Type", "application/json"),
            ("X-Forwarded-For", "9.9.9.9"),
        ],
        Some(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#),
    );
    assert_eq!(r_banned.status, 404);
    assert!(r_banned.body.is_empty());

    let _ = child.kill();
    let _ = child.wait();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_jobs_native_task_cancel_digest_conflict_and_dead_pid_sweep() {
    let tmp = TempDir::new().unwrap();
    let task_dir = tmp.path().join("tasks");
    let worker_path = tmp.path().join("slow-worker.sh");
    fs::write(
        &worker_path,
        "#!/usr/bin/env bash\nread -r _line\nsleep 5\nprintf '{\"status\":\"SUCCESS\",\"model\":\"gemini-4-carbon\",\"effort\":\"default\",\"response\":\"slow\",\"usage\":null}\\n'\n",
    )
    .unwrap();
    fs::set_permissions(&worker_path, fs::Permissions::from_mode(0o700)).unwrap();

    let pool = SlotPool::new(vec![worker_path], None).unwrap();
    let jobs = DurableJobs::new(task_dir.clone(), WorkerBackend::ExternalWorkers(pool)).unwrap();

    // 1. Start native task and immediately cancel -> transitions to cancelled_local + GW_TASK_REMOTE_UNKNOWN
    let req_key = "abcdef0123456789abcdef0123456789";
    let started = jobs
        .call(
            "gemini_task_start",
            &json!({
                "request_key": req_key,
                "prompt": "long task",
                "model": "gemini-4-carbon-task",
                "mode": "task",
                "timeout_sec": 30
            }),
        )
        .await
        .unwrap();
    let tid = started["task_id"].as_str().unwrap().to_string();

    // Reusing same request_key with different prompt MUST fail (digest conflict)
    let conflict = jobs
        .call(
            "gemini_task_start",
            &json!({
                "request_key": req_key,
                "prompt": "different prompt",
                "model": "gemini-4-carbon-task",
                "mode": "task",
                "timeout_sec": 30
            }),
        )
        .await;
    assert!(conflict.is_err());

    tokio::time::sleep(Duration::from_millis(120)).await;
    let cancel_ack = jobs
        .call("gemini_task_cancel", &json!({"task_id": tid}))
        .await
        .unwrap();
    assert_eq!(cancel_ack["state"], "cancelling");

    let mut final_view = json!({});
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        final_view = jobs
            .call("gemini_task_status", &json!({"task_id": tid}))
            .await
            .unwrap();
        if final_view["state"] != "cancelling" {
            break;
        }
    }
    assert_eq!(final_view["state"], "cancelled_local");
    assert_eq!(final_view["error"], "GW_TASK_REMOTE_UNKNOWN");

    // 2. Inject an orphaned active job with dead owner_pid -> swept to failed on status check
    let orphan_id = "0123456789abcdef0123456789abcdef";
    let tasks_json = task_dir.join("tasks.json");
    let mut store: Value = serde_json::from_str(&fs::read_to_string(&tasks_json).unwrap()).unwrap();
    store[orphan_id] = json!({
        "id": orphan_id,
        "request_key": "orphan_1",
        "digest": "deadbeef",
        "state": "running",
        "deadline": 9_999_999_999.0,
        "updated": 1_700_000_000.0,
        "owner_pid": 999_999_999u32,
        "result": null,
        "error": null
    });
    fs::write(&tasks_json, serde_json::to_vec(&store).unwrap()).unwrap();

    let swept = jobs
        .call("gemini_task_status", &json!({"task_id": orphan_id}))
        .await
        .unwrap();
    assert_eq!(swept["state"], "failed");
    assert_eq!(swept["error"], "GW_WORKER_FAILED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_session_validation_anthropic_thinking_and_dedup_isolation() {
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let gw = RunningCdpGateway::start(
        &mock.http_base,
        &["--tool-bridge"],
        &[
            ("GWM_LOCK_DIR", lock_dir.to_str().unwrap()),
            ("GWM_LOGIN_LEASE_FILE", tmp.path().join("no-lease").to_str().unwrap()),
        ],
    );

    // 1. Conflicting session_id + conversation_id rejected (400)
    let r_both = http_call(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &format!("Bearer {TOKEN}")), ("Content-Type", "application/json")],
        Some(r#"{"model":"gemini-4-carbon","session_id":"/app/abcdef123456","conversation_id":"/app/zzzzzz123456","messages":[{"role":"user","content":"hi"}]}"#),
    );
    assert_eq!(r_both.status, 400);

    // 2. -chat suffix with session_id (mode=session) rejected (400)
    let r_chat_sess = http_call(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &format!("Bearer {TOKEN}")), ("Content-Type", "application/json")],
        Some(r#"{"model":"gemini-4-carbon-chat-high","session_id":"/app/abcdef123456","messages":[{"role":"user","content":"hi"}]}"#),
    );
    assert_eq!(r_chat_sess.status, 400);

    // 3. Anthropic thinking + redacted_thinking blocks + tool_choice {"type":"none"} accepted cleanly
    let r_anth = http_call(
        gw.port,
        "POST",
        "/v1/messages",
        &[("x-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(r#"{
            "model":"gemini-4-carbon-chat-high",
            "max_tokens":256,
            "tools":[{"name":"calc","description":"calc","input_schema":{"type":"object"}}],
            "tool_choice":{"type":"none"},
            "messages":[
                {"role":"assistant","content":[{"type":"thinking","thinking":"internal"},{"type":"redacted_thinking","data":"abc"},{"type":"text","text":"prior"}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","is_error":true,"content":"boom"}]}
            ]
        }"#),
    );
    assert_eq!(r_anth.status, 200, "body={}", r_anth.body);

    // 4. tool_choice {"type":"any"} instruction mentions required tool call
    let raw_tools = json!([{"name":"search","description":"web","input_schema":{"type":"object"}}]);
    let tools = normalize_tools(Some(&raw_tools));
    let instr = build_tool_bridge_instruction(&tools, Some(&json!({"type":"any"})));
    assert!(instr.contains("You MUST invoke at least one tool in this turn."));
}

#[test]
fn sse_responses_error_monotonic_sequence_and_safe_streaming_prefix() {
    let mut enc = LiveSseEncoder::new(WireRoute::Responses, "gemini-4-carbon-chat-high".into());
    let mut wire = String::new();
    wire.push_str(&enc.push_text_delta("partial "));
    wire.push_str(&enc.encode_error("GW_WEB_LIMIT"));

    let mut seqs = Vec::new();
    let mut saw_error = false;
    for line in wire.lines() {
        if let Some(d) = line.strip_prefix("data: ") {
            let v: Value = serde_json::from_str(d).unwrap();
            if let Some(s) = v.get("sequence_number").and_then(Value::as_u64) {
                seqs.push(s);
            }
            if v.get("type").and_then(Value::as_str) == Some("error") {
                saw_error = true;
            }
        }
    }
    assert!(saw_error);
    assert!(seqs.len() >= 3);
    for w in seqs.windows(2) {
        assert!(w[1] > w[0], "sequence_number must stay strictly monotonic: {seqs:?}");
    }

    // Non-prefix edit in finish() MUST fail loudly with GW_RESPONSE_INCOMPLETE instead of fabricating corrupted text
    let mut enc2 = LiveSseEncoder::new(WireRoute::Chat, "gemini-4-carbon-chat-high".into());
    let _ = enc2.push_text_delta("hello world");
    let fin = enc2.finish(&WorkerEnvelope {
        model: "gemini-4-carbon-chat-high".into(),
        effort: "high".into(),
        response: "hello there".into(),
        reasoning: None,
        session_id: None,
    });
    assert!(
        fin.contains("GW_RESPONSE_INCOMPLETE"),
        "finish must emit GW_RESPONSE_INCOMPLETE on prefix divergence: {fin}"
    );
    assert!(
        !fin.contains("[DONE]"),
        "finish must not emit [DONE] after prefix divergence error: {fin}"
    );

    // safe_streaming_prefix holds back auto-closed trailing markdown code fences
    assert_eq!(safe_streaming_prefix("Intro line\n```rust\nfn main()\n```"), "Intro line\n");
    assert_eq!(safe_streaming_prefix("```rust\nfn main()\n```"), "");
    assert_eq!(safe_streaming_prefix("normal text"), "normal text");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_login_host_header_and_cswsh_origin_rejection_regression() {
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let srv = start_web_login_server(mock.http_base.clone(), "127.0.0.1", 0, 900)
        .await
        .expect("start_web_login_server");
    let port = srv.bind_addr.port();

    // 1. Bad Host header rejected with 404 (DNS rebinding defense)
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let req = format!(
        "GET /login/{} HTTP/1.1\r\nHost: evil.example:{port}\r\nConnection: close\r\n\r\n",
        srv.token
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    s.read_to_string(&mut raw).unwrap();
    assert!(raw.starts_with("HTTP/1.1 404"), "raw={raw:?}");

    // 2. WS upgrade with cross-origin Origin rejected with 404 (CSWSH defense)
    let mut s2 = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let ws_req = format!(
        "GET /ws/{} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nOrigin: https://evil.example\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        srv.token
    );
    s2.write_all(ws_req.as_bytes()).unwrap();
    let mut raw2 = String::new();
    s2.read_to_string(&mut raw2).unwrap();
    assert!(raw2.starts_with("HTTP/1.1 404"), "raw2={raw2:?}");

    // Ordinary logins must reject Magpie's opaque sandbox origin.
    let mut opaque = TcpStream::connect(("127.0.0.1", port)).unwrap();
    opaque.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    opaque.write_all(ws_req.replace("https://evil.example", "null").as_bytes()).unwrap();
    let mut rejected = String::new();
    opaque.read_to_string(&mut rejected).unwrap();
    assert!(rejected.starts_with("HTTP/1.1 404"));

    // 3. WS upgrade with missing Origin rejected with 404
    let mut s3 = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s3.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    let ws_req_no_orig = format!(
        "GET /ws/{} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        srv.token
    );
    s3.write_all(ws_req_no_orig.as_bytes()).unwrap();
    let mut raw3 = String::new();
    s3.read_to_string(&mut raw3).unwrap();
    assert!(raw3.starts_with("HTTP/1.1 404"), "raw3={raw3:?}");

    // 4. HiDPI / zoomed Chrome CSS viewport extraction regression (dpr=2: physical 1280x900 -> CSS 640x450)
    let hidpi = json!({
        "layoutViewport": {"clientWidth": 1280, "clientHeight": 900},
        "visualViewport": {"clientWidth": 1280, "clientHeight": 900, "scale": 1, "zoom": 2},
        "cssVisualViewport": {"clientWidth": 640, "clientHeight": 450, "scale": 1, "zoom": 2}
    });
    assert_eq!(extract_css_viewport(&hidpi), Some((640.0, 450.0)));
    let fallback_zoom = json!({
        "visualViewport": {"clientWidth": 1280, "clientHeight": 900, "zoom": 2}
    });
    assert_eq!(extract_css_viewport(&fallback_zoom), Some((640.0, 450.0)));
    let normal_1x = json!({
        "cssVisualViewport": {"clientWidth": 1280, "clientHeight": 900}
    });
    assert_eq!(extract_css_viewport(&normal_1x), Some((1280.0, 900.0)));

    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_login_stop_flushes_closed_frame_and_preserves_err_status() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;

    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let srv = start_web_login_server(mock.http_base.clone(), "127.0.0.1", 0, 900)
        .await
        .expect("start_web_login_server");
    let port = srv.bind_addr.port();

    // HTML check: ws.onclose preserves `.err` banner and updates status immediately on metrics/frame.
    let html_resp = http_call(port, "GET", &format!("/login/{}", srv.token), &[], None);
    assert_eq!(html_resp.status, 200);
    assert!(html_resp
        .body
        .contains(r#"!statusEl.classList.contains("ok") && !statusEl.classList.contains("err")"#));
    assert!(html_resp.body.contains("updateStatus();"));

    // Stopping/cancelling server MUST flush {"type":"closed"} to connected WS clients before closing.
    let mut req = format!("ws://127.0.0.1:{port}/ws/{}", srv.token)
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Origin", format!("http://127.0.0.1:{port}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .expect("WS connect with matching Origin");

    // Wait briefly so bridge_ws_to_cdp enters its main loop.
    tokio::time::sleep(Duration::from_millis(80)).await;
    srv.stop().await;

    let mut saw_closed = false;
    let mut saw_authenticated = false;
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(2), ws.next()).await {
        if let WsMsg::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                match v.get("type").and_then(Value::as_str) {
                    Some("closed") => saw_closed = true,
                    Some("authenticated") => saw_authenticated = true,
                    _ => {}
                }
            }
        }
    }
    assert!(saw_closed, "srv.stop() must flush closed WS frame before exit");
    assert!(!saw_authenticated, "srv.stop() must never emit authenticated");

    // Same guarantee for notify_closing_countdown(10) (keeps WS open), manual close ("close"),
    // and notify_authenticated() + stop().
    let mut srv2 = start_web_login_server(mock.http_base.clone(), "127.0.0.1", 0, 900)
        .await
        .expect("start_web_login_server 2");
    let mut close_rx2 = srv2.take_close_rx().expect("close_rx");
    let port2 = srv2.bind_addr.port();
    let mut req2 = format!("ws://127.0.0.1:{port2}/ws/{}", srv2.token)
        .into_client_request()
        .unwrap();
    req2.headers_mut().insert(
        "Origin",
        format!("http://127.0.0.1:{port2}").parse().unwrap(),
    );
    let (mut ws2, _) = tokio_tungstenite::connect_async(req2)
        .await
        .expect("WS connect 2");
    tokio::time::sleep(Duration::from_millis(80)).await;

    // 1. Auto-close 10s countdown pushes `countdown` frame WITHOUT closing the WS
    srv2.notify_closing_countdown(10);
    let mut saw_countdown = false;
    let cd_deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < cd_deadline {
        let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_millis(500), ws2.next()).await
        else {
            break;
        };
        if let WsMsg::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                if v.get("type").and_then(Value::as_str) == Some("countdown") {
                    let secs = v.get("seconds").and_then(Value::as_u64).unwrap_or(0);
                    assert!((8..=10).contains(&secs), "unexpected countdown seconds={secs}");
                    saw_countdown = true;
                    break;
                }
            }
        }
    }
    assert!(saw_countdown, "notify_closing_countdown(10) must push countdown message");

    // 2. Manual click on "关闭链接" sends {"type":"close"} and wakes close_rx immediately
    ws2.send(WsMsg::Text(json!({"type": "close"}).to_string().into()))
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), close_rx2.recv())
            .await
            .ok()
            .flatten()
            .is_some(),
        "manual close click must notify close_rx immediately"
    );

    // 3. Final notify_authenticated() + stop() flushes `authenticated` frame
    srv2.notify_authenticated();
    srv2.stop().await;

    let mut saw_auth2 = false;
    let mut saw_closed2 = false;
    while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(2), ws2.next()).await {
        if let WsMsg::Text(txt) = msg {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                match v.get("type").and_then(Value::as_str) {
                    Some("authenticated") => saw_auth2 = true,
                    Some("closed") => saw_closed2 = true,
                    _ => {}
                }
            }
        }
    }
    assert!(saw_auth2, "notify_authenticated() + stop() must deliver authenticated");
    assert!(!saw_closed2, "authenticated shutdown must not emit closed");
}

#[test]
fn cli_ops_connect_masks_secrets_preserves_corrupt_json_and_safe_relay_uninstall() {
    let tmp = TempDir::new().unwrap();
    let fake_home = tmp.path();
    let secret = "real-secret-token-for-connect-mask-test-0001";

    // 1. `gwm connect pi --write` writes real token to disk, masks stdout JSON
    let out = Command::new(gwm_bin())
        .args(["connect", "pi", "--write"])
        .env("HOME", fake_home)
        .env("GWM_GATEWAY_TOKEN", secret)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout_str.contains(secret),
        "stdout JSON MUST NOT leak real token without --show-secrets: {stdout_str}"
    );
    let models_json = fake_home.join(".pi/agent/models.json");
    let disk_str = fs::read_to_string(&models_json).unwrap();
    assert!(disk_str.contains(secret), "disk config must receive real token");

    // 2. Corrupt/JSONC file MUST cause error and NEVER be silently wiped!
    let corrupt_content = "{ // user jsonc comment\n  \"providers\": { } }\n";
    fs::write(&models_json, corrupt_content).unwrap();
    let out_corrupt = Command::new(gwm_bin())
        .args(["connect", "pi", "--write"])
        .env("HOME", fake_home)
        .env("GWM_GATEWAY_TOKEN", secret)
        .output()
        .unwrap();
    assert!(!out_corrupt.status.success(), "corrupt JSON must fail instead of wiping");
    assert_eq!(fs::read_to_string(&models_json).unwrap(), corrupt_content);

    // 3. `run_relay("uninstall")` deletes only managed files and preserves unrelated user files
    let relay_dir = tmp.path().join("relay-custom");
    run_relay("install", Some(relay_dir.clone())).unwrap();
    let user_file = relay_dir.join("my-precious-notes.txt");
    fs::write(&user_file, "do not delete me").unwrap();
    run_relay("uninstall", Some(relay_dir.clone())).unwrap();
    assert!(user_file.is_file(), "uninstall MUST NOT delete unrelated user files");
    assert!(!relay_dir.join("agents/gwm-web.md").exists());
    assert!(!relay_dir.join("rules/gwm-relay.md").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_login_tunnel_host_validation_qr_and_raii_process_cleanup() {
    // 1. Strict trycloudflare.com hostname parsing
    assert_eq!(
        extract_trycloudflare_host("INF |  https://demo-alpha-123.trycloudflare.com  |"),
        Some("demo-alpha-123.trycloudflare.com".into())
    );
    assert_eq!(extract_trycloudflare_host("https://evil.example/foo"), None);
    assert_eq!(
        extract_trycloudflare_host("https://a.b.trycloudflare.com"),
        None
    );

    // 2. Terminal UTF-8 QR code rendering
    let qr = render_terminal_qr("https://demo-alpha-123.trycloudflare.com/login/abcdef123456");
    assert!(qr.lines().count() >= 15, "QR code should have multiple rows");

    // 3. Exact single-host allowlist + CSWSH Origin match + mobile touch support in HTML
    let mock = start_mock_cdp(MockCdpScenario::EchoAndChunkAck).await;
    let srv = start_web_login_server(mock.http_base.clone(), "127.0.0.1", 0, 900)
        .await
        .expect("start_web_login_server");
    let port = srv.bind_addr.port();
    assert!(srv.set_tunnel_host("evil.example").is_err());
    srv.set_tunnel_host("demo-alpha-123.trycloudflare.com")
        .expect("valid trycloudflare host");

    // Exact tunnel host -> 200 OK with mobile touch listeners and ONLY ONE button ("关闭链接")
    let mut s_ok = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s_ok.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s_ok.write_all(
        format!(
            "GET /login/{} HTTP/1.1\r\nHost: demo-alpha-123.trycloudflare.com\r\nConnection: close\r\n\r\n",
            srv.token
        )
        .as_bytes(),
    )
    .unwrap();
    let mut raw_ok = String::new();
    s_ok.read_to_string(&mut raw_ok).unwrap();
    assert!(raw_ok.starts_with("HTTP/1.1 200"), "raw_ok={raw_ok:?}");
    assert!(raw_ok.contains("location.pathname"), "login WS must preserve Magpie prefix");
    assert!(raw_ok.contains("touchstart") && raw_ok.contains("touchend"));
    assert_eq!(
        raw_ok.matches("<button ").count(),
        1,
        "page must contain ONLY ONE button (关闭链接)"
    );
    assert!(raw_ok.contains(r#"id="closeBtn""#) && raw_ok.contains("关闭链接"));
    assert!(!raw_ok.contains("backBtn") && !raw_ok.contains("switchBtn") && !raw_ok.contains("doneBtn"));

    // Different trycloudflare subdomain MUST still be rejected with 404 (no wildcard!)
    let mut s_other = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s_other
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    s_other
        .write_all(
            format!(
                "GET /login/{} HTTP/1.1\r\nHost: other-sub.trycloudflare.com\r\nConnection: close\r\n\r\n",
                srv.token
            )
            .as_bytes(),
        )
        .unwrap();
    let mut raw_other = String::new();
    s_other.read_to_string(&mut raw_other).unwrap();
    assert!(
        raw_other.starts_with("HTTP/1.1 404"),
        "other subdomain must be 404: {raw_other:?}"
    );

    // An HTTPS reverse proxy can use its own public hostname and TLS port.
    for invalid in ["http://example.com", "https://user@example.com", "https://example.com/path", "https://example.com/?x=1", "https://example.com/#fragment", "https://example.com:abc", "https://example.com:65536"] {
        assert!(srv.set_public_origin(invalid).is_err(), "accepted {invalid}");
    }
    assert_eq!(srv.set_public_origin("https://login.example.com:443").unwrap(), format!("https://login.example.com/login/{}", srv.token));
    let public_url = srv.set_public_origin("https://login.example.com:8443").unwrap();
    assert_eq!(public_url, format!("https://login.example.com:8443/login/{}", srv.token));
    for (host, status) in [("login.example.com:8443", "200"), ("login.example.com", "404"), ("demo-alpha-123.trycloudflare.com", "404")] {
        let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write!(socket, "GET /login/{} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n", srv.token).unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).unwrap();
        assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
    }

    // 4. RAII RunningCloudflareTunnel spawns fake cloudflared, captures URL, and destroys process on drop
    let tmp = TempDir::new().unwrap();
    let fake_cf = tmp.path().join("fake-cloudflared");
    fs::write(
        &fake_cf,
        "#!/usr/bin/env bash\necho 'INF +-----------------------------------+' >&2\necho 'INF | https://demo-alpha-123.trycloudflare.com |' >&2\nsleep 60\n",
    )
    .unwrap();
    fs::set_permissions(&fake_cf, fs::Permissions::from_mode(0o700)).unwrap();

    let tunnel = RunningCloudflareTunnel::start(&fake_cf, port, &srv.token, "")
        .await
        .expect("fake tunnel should start");
    assert_eq!(tunnel.public_host, "demo-alpha-123.trycloudflare.com");
    assert_eq!(
        tunnel.public_url,
        format!("https://demo-alpha-123.trycloudflare.com/login/{}", srv.token)
    );
    let pid = tunnel.pid().expect("running pid") as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0, "tunnel child must be alive");

    drop(tunnel);
    assert_ne!(
        unsafe { libc::kill(pid, 0) },
        0,
        "cloudflared child process MUST be destroyed immediately on drop"
    );

    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_account_capabilities_rejects_unsigned_guest_gemini_page() {
    // Regression: fresh unsigned-in Chrome on gemini.google.com/app renders a guest editor and
    // "Auto" button before/without any Google Account avatar or gemini-4-* models.
    // `probe_account_capabilities` MUST return authenticated=false so `gwm login --tunnel`
    // never triggers the 10s auto-close countdown while the user is still signing in.
    let mock = start_mock_cdp(MockCdpScenario::GuestSignedOut).await;
    let probe = gwm::cdp::probe_account_capabilities(&mock.http_base, 1, None)
        .await
        .expect("probe_account_capabilities should succeed");
    assert!(
        !probe.authenticated,
        "guest Gemini page with hasAccountAvatar=false and empty models MUST NOT report authenticated=true: {probe:?}"
    );
    assert!(probe.available_models.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_live_sse_error_does_not_livelock_on_closed_delta_channel() {
    // Regression: when execute_cdp_request returns early with an error (dropping `stream_tx`)
    // while `run_call` awaits `record_failure`, `stream_inference`'s `biased;` select MUST clear
    // `delta_rx = None` on `Ready(None)` instead of busy-looping and starving `work_fut`.
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    let pace_file = tmp.path().join("pace");
    fs::create_dir_all(&lock_dir).unwrap();
    fs::set_permissions(&lock_dir, fs::Permissions::from_mode(0o700)).unwrap();

    let mock = start_mock_cdp(MockCdpScenario::PassiveNetwork429).await;
    let gw = RunningCdpGateway::start(
        &mock.http_base,
        &[],
        &[
            ("GWM_LOCK_DIR", lock_dir.to_str().unwrap()),
            ("GWM_PACE_FILE", pace_file.to_str().unwrap()),
            ("GWM_LOGIN_LEASE_FILE", tmp.path().join("no-lease").to_str().unwrap()),
        ],
    );

    let t0 = Instant::now();
    let resp = http_call(
        gw.port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &format!("Bearer {TOKEN}")),
            ("Content-Type", "application/json"),
        ],
        Some(
            &json!({
                "model": "gemini-4-carbon-chat-low",
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}]
            })
            .to_string(),
        ),
    );
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains("GW_WEB_LIMIT"),
        "expected SSE GW_WEB_LIMIT error event, got: {}",
        resp.body
    );
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "live SSE error must return promptly without biased-select livelock (took {:?})",
        t0.elapsed()
    );
}

#[tokio::test]
async fn audit_delegate_auto_resolves_before_wrapping() {
    let dir = TempDir::new().unwrap();
    for sub in ["", "inbox", "outbox"] {
        gwm::config::ensure_private_dir(&dir.path().join(sub)).unwrap();
    }
    let worker = make_echo_worker(dir.path(), "echo", 0);
    let pool = SlotPool::new(vec![worker], None).unwrap();
    let agents = MultiAgents::new(dir.path().to_owned(), WorkerBackend::ExternalWorkers(pool)).unwrap();
    for prompt in ["[task] reply", "[task]\nreply"] {
        let out = agents.execute(&json!({"tasks":[{"role":"review","prompt":prompt,"mode":"auto","effort":"default"}]})).await.unwrap();
        assert_eq!(out["succeeded"], 1, "{out}");
        assert_eq!(out["results"][0]["effort"], "default");
    }
    for (prompt, expected) in [("[task] hi", "default"), ("[task]", "high"), ("[task]extra", "high")] {
        let out = agents.execute(&json!({"tasks":[{"role":"review","prompt":prompt,"mode":"auto"}]})).await.unwrap();
        assert_eq!(out["results"][0]["effort"], expected);
    }
    for invalid in [json!({"inputs":"file"}), json!({"mode":"session"}), json!({"effort":false}), json!({"model":false}), json!({"mode":"task","effort":"high"})] {
        let mut task = json!({"role":"review","prompt":"hi"});
        task.as_object_mut().unwrap().extend(invalid.as_object().unwrap().clone());
        assert!(agents.execute(&json!({"tasks":[task]})).await.is_err());
    }
}

#[tokio::test]
async fn audit_cancelled_delegation_never_dispatches_the_selected_files() {
    let dir = TempDir::new().unwrap();
    for sub in ["", "inbox", "outbox"] {
        gwm::config::ensure_private_dir(&dir.path().join(sub)).unwrap();
    }
    fs::write(dir.path().join("inbox/input.txt"), "test-only").unwrap();
    let worker = dir.path().join("worker");
    fs::write(&worker, r#"#!/usr/bin/env python3
import sys, json, pathlib, time
root = pathlib.Path(__file__).parent
q = json.loads(sys.stdin.readline())
if q['prompt'].startswith('Choose relevant files'):
    (root/'choosing').touch()
    while not (root/'release').exists(): time.sleep(.01)
else:
    (root/'resubmitted').touch()
print(json.dumps(dict(status='SUCCESS', model=q['model'], effort=q['effort'], usage=None, response='["input.txt"]')))
"#).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    let pool = SlotPool::new(vec![worker], None).unwrap();
    let ag = MultiAgents::new(dir.path().to_owned(), WorkerBackend::ExternalWorkers(pool.clone())).unwrap();
    let task = tokio::spawn(async move {
        ag.execute(&json!({"tasks":[{"role":"audit","prompt":"check","inputs":["input.txt"],"lazy":true}]})).await
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dir.path().join("choosing").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let owns_cleanup = pool.active_reaper_count() == 1 || pool.busy_count() == 0;
    fs::write(dir.path().join("release"), "").unwrap();
    pool.drain_reapers().await;
    assert!(owns_cleanup, "a detached task still owns the worker");
    assert_eq!(pool.busy_count(), 0);
    assert!(!dir.path().join("resubmitted").exists());
    assert!(dir.path().join("outbox").read_dir().unwrap().all(|batch| !batch.unwrap().path().join("audit.md").exists()));
}

#[tokio::test]
async fn audit_stdio_worker_waits_for_its_own_target_on_eof() {
    for scenario in [MockCdpScenario::HangOnNavigate, MockCdpScenario::WaitBeforeSubmit] {
        let wait_for_fill = matches!(scenario, MockCdpScenario::WaitBeforeSubmit);
        let mock = start_mock_cdp(scenario).await;
        let mut child = tokio::process::Command::new(gwm_bin())
            .args(["worker", "--cdp-url", &mock.http_base])
            .stdin(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true)
            .spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"{\"prompt\":\"hello\",\"model\":\"gemini-4-carbon\",\"effort\":\"high\",\"mode\":\"chat\",\"timeout_sec\":30}\n").await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while mock.state.targets.lock().unwrap().is_empty()
                || (wait_for_fill && !mock.state.has_draft.load(Ordering::SeqCst)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        drop(stdin);
        let out = tokio::time::timeout(Duration::from_secs(6), child.wait_with_output()).await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&out.stderr).contains("cancelled"));
        assert!(mock.state.targets.lock().unwrap().is_empty());
        assert!(mock.state.submitted_prompts.lock().unwrap().is_empty());
        assert!(!mock.state.has_draft.load(Ordering::SeqCst));
    }
}

#[tokio::test]
async fn audit_external_worker_success_resets_rate_limit_history() {
    let dir = TempDir::new().unwrap();
    let worker = make_echo_worker(dir.path(), "echo", 0);
    let pace = dir.path().join("pace");
    fs::write(&pace, "0 1 0").unwrap();
    fs::set_permissions(&pace, fs::Permissions::from_mode(0o600)).unwrap();
    let pool = SlotPool::new(vec![worker], Some(pace.clone())).unwrap();
    let req = gwm::protocol::validate_worker_request("ok".into(), "gemini-4-neon", "high", "chat", 10, false).unwrap();
    for expected in ["1 1", "1 2", ""] {
        gwm::slots::run_worker_call(&pool, &req, Duration::from_secs(5)).await.unwrap();
        let record = fs::read_to_string(&pace).unwrap();
        let mut parts = record.split_whitespace();
        assert!(parts.next().unwrap().parse::<u64>().unwrap() > 0);
        let counters = parts.collect::<Vec<_>>().join(" ");
        assert_eq!(counters, expected);
        fs::write(&pace, format!("0 {counters}")).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn audit_login_close_without_cdp_requires_the_exact_token_and_origin() {
    let mut srv = start_web_login_server("http://127.0.0.1:1".into(), "127.0.0.1", 0, 60)
        .await.unwrap();
    let mut close = srv.take_close_rx().unwrap();
    let port = srv.bind_addr.port();
    let login = format!("/login/{}", srv.token);
    let origin = format!("http://127.0.0.1:{port}");
    for (path, header) in [
        (login.as_str(), None), (&login, Some("https://other.invalid")),
        (&login, Some("null")), ("/login/wrong-token", Some(origin.as_str())),
    ] {
        let headers = header.map(|o| vec![("Origin",o)]).unwrap_or_default();
        assert_eq!(http_call(port,"POST",path,&headers,None).status,404);
        assert!(close.try_recv().is_err());
    }
    assert_eq!(http_call(port,"POST",&login,&[("Origin",&origin)],None).status,204);
    assert_eq!(tokio::time::timeout(Duration::from_secs(1),close.recv()).await.unwrap(),Some(()));
    srv.stop().await;
}


#[tokio::test]
async fn signed_in_probe_waits_for_picker_and_editor_after_the_account_avatar() {
    let mock = start_mock_cdp(MockCdpScenario::DelayedComposer).await;
    let probe = gwm::cdp::probe_account_capabilities(&mock.http_base, 1, None)
        .await
        .unwrap();
    assert!(probe.authenticated && probe.has_mode_button && probe.has_editor);
    assert_eq!(probe.available_models.len(), 3);
}


#[tokio::test]
async fn audit_only_main_documents_can_expire_auth_or_start_a_cooldown() {
    for (status, url, expected) in [
        (429, "https://gemini.google.com/embed", "GW_WEB_LIMIT"),
        (200, "https://accounts.google.com/ServiceLogin", "GW_NOT_AUTHENTICATED"),
    ] {
        for main_frame in [false, true] {
            let mock = start_mock_cdp(MockCdpScenario::DocumentResponse {
                main_frame, resource_type: "Document", status, url,
            }).await;
            let mut opts = fast_cdp_opts(&mock.http_base);
            let hits = Arc::new(AtomicUsize::new(0));
            let witness = hits.clone();
            opts.on_rate_limit = Some(gwm::cdp::RateLimitHook(Arc::new(move |_| {
                witness.fetch_add(1, Ordering::SeqCst);
            })));
            let req = make_req("main frame signal", "chat", "high");
            let result = execute_cdp_request(&req, &opts, None, None).await;
            if main_frame {
                assert_eq!(result.unwrap_err().code, expected);
                assert!(mock.state.submitted_prompts.lock().unwrap().is_empty());
            } else {
                assert_eq!(result.unwrap().response, "ECHO_TURNS=1:main frame signal");
            }
            assert_eq!(hits.load(Ordering::SeqCst), usize::from(main_frame && status == 429));
        }
    }
}
