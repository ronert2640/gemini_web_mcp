//! Property tests and fault-injection suites for `gwm` stability, >24KB upload/chunk fallback,
//! zoom-immune viewport enforcement, PENDING-RESPONSE first-signal timeouts, Anti-Ban, and WarmTabPool.

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use proptest::prelude::*;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMsg;

use gwm::cdp::{
    context_parts, is_rate_limit_response, matches_safe_ack, run_cdp_attempt,
    window_target_params, CdpRunOptions, WarmTabPool, UI_LIMIT_UTF16,
};
use gwm::framing::utf16_len;
use gwm::protocol::{sha256_hex, GwError, WorkerRequest, WEB_GENERATION, WEB_IDLE, WEB_LIMIT};
use gwm::selectors::{load_selectors, BUNDLED_PAGE_JS};
use gwm::slots::{
    admit_pace_jittered, admit_pace_with_clock, is_pace_cooling_down, record_pace_success,
    LocalCdpPool,
};

#[derive(Clone)]
enum Scenario {
    ZoomedMobile { initial_dpr: f64 },
    MultiTurnVerify { fail_turn1_first_menu: bool },
    PendingResponseStall,
    UploadCapture { fail_attach: bool, wrap_ack_in_backticks: bool },
    UploadGenErrThenChunkOk,
    Batchexecute429LingerClose,
    UnhealthyWarmTab,
}

struct SharedMock {
    scenario: Scenario,
    targets: Mutex<Vec<(String, String)>>,
    next_id: AtomicUsize,
    emulation_calls: Mutex<Vec<Value>>,
    page_scale_calls: Mutex<Vec<Value>>,
    open_menu_calls: AtomicUsize,
    escape_calls: AtomicUsize,
    uploaded_files: Mutex<Vec<(String, String)>>,
    sent_turns_all: Mutex<Vec<String>>,
    turn1_menu_failed_once: AtomicUsize,
}

struct MockHandle {
    http_base: String,
    shared: Arc<SharedMock>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn extract_payload(expr: &str) -> Option<Value> {
    let prefix = BUNDLED_PAGE_JS.trim();
    let rest = expr.strip_prefix(prefix)?;
    let inner = rest.strip_prefix('(')?.strip_suffix(')')?;
    serde_json::from_str(inner).ok()
}

async fn start_mock(scenario: Scenario) -> MockHandle {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let shared = Arc::new(SharedMock {
        scenario,
        targets: Mutex::new(Vec::new()),
        next_id: AtomicUsize::new(1),
        emulation_calls: Mutex::new(Vec::new()),
        page_scale_calls: Mutex::new(Vec::new()),
        open_menu_calls: AtomicUsize::new(0),
        escape_calls: AtomicUsize::new(0),
        uploaded_files: Mutex::new(Vec::new()),
        sent_turns_all: Mutex::new(Vec::new()),
        turn1_menu_failed_once: AtomicUsize::new(0),
    });
    let st = shared.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let st_c = st.clone();
            tokio::spawn(async move {
                let mut peek = vec![0u8; 4096];
                let n = match stream.peek(&mut peek).await {
                    Ok(n) if n > 0 => n,
                    _ => return,
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                let first_line = head.lines().next().unwrap_or("");
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                if head.to_ascii_lowercase().contains("upgrade: websocket") {
                    let is_browser = path.starts_with("/devtools/browser/");
                    let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                        return;
                    };
                    handle_ws(ws, st_c, is_browser).await;
                    return;
                }
                let mut req_buf = vec![0u8; 4096];
                let _ = stream.read(&mut req_buf).await;
                let (status, body) = if path == "/json/version" {
                    (
                        "200 OK",
                        json!({
                            "Browser": "Chrome/145.0.0.0",
                            "Protocol-Version": "1.3",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/MOCK_B")
                        })
                        .to_string(),
                    )
                } else if path == "/json/list" {
                    let list: Vec<Value> = st_c
                        .targets
                        .lock()
                        .unwrap()
                        .iter()
                        .map(|(id, url)| json!({"id": id, "type": "page", "url": url}))
                        .collect();
                    ("200 OK", Value::Array(list).to_string())
                } else if let Some(tid) = path.strip_prefix("/json/close/") {
                    if matches!(st_c.scenario, Scenario::Batchexecute429LingerClose) {
                        // Simulate slow 1.5s tab close to prove 429 cooldown writes IMMEDIATELY (<500ms)!
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                    }
                    st_c.targets.lock().unwrap().retain(|(t, _)| t != tid);
                    ("200 OK", "Target is closing".to_string())
                } else {
                    ("404 Not Found", "not found".to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    MockHandle {
        http_base: format!("http://127.0.0.1:{port}"),
        shared,
        task,
    }
}

async fn handle_ws(
    mut ws: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    st: Arc<SharedMock>,
    is_browser: bool,
) {
    let mut temp_active = false;
    let mut selected_model = "gemini-4-carbon".to_string();
    let mut selected_effort = "high".to_string();
    let mut menu_open = false;
    let mut effort_menu_open = false;
    let mut sent_turns: Vec<String> = Vec::new();
    let mut emu_width: u64 = 1280;
    let mut attached_stem: Option<String> = None;
    let mut network_enabled = false;
    let mut ready_calls = 0usize;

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
                let tid = format!("T_{n}");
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
                    .find(|(i, _)| i == tid)
                    .map(|(_, u)| u.clone())
                    .unwrap_or_else(|| "about:blank".into());
                json!({"targetInfo": {"targetId": tid, "type": "page", "url": url}})
            }
            "Emulation.setDeviceMetricsOverride" => {
                if let Some(w) = params.get("width").and_then(Value::as_u64) {
                    emu_width = w;
                }
                st.emulation_calls.lock().unwrap().push(params);
                json!({})
            }
            "Emulation.setPageScaleFactor" => {
                st.page_scale_calls.lock().unwrap().push(params);
                json!({})
            }
            "Network.enable" => {
                network_enabled = true;
                json!({})
            }
            "Input.dispatchKeyEvent" => {
                st.escape_calls.fetch_add(1, Ordering::SeqCst);
                menu_open = false;
                effort_menu_open = false;
                json!({})
            }
            "Runtime.evaluate" => {
                let expr = params.get("expression").and_then(Value::as_str).unwrap_or("");
                let Some(payload) = extract_payload(expr) else {
                    continue;
                };
                let op = payload.get("operation").and_then(Value::as_str).unwrap_or("");
                let args = payload.get("args").cloned().unwrap_or(json!({}));

                let val = match op {
                    "ready" => {
                        ready_calls += 1;
                        match &st.scenario {
                            Scenario::ZoomedMobile { initial_dpr } => {
                                let eff_w = ((emu_width as f64) / initial_dpr).round() as u64;
                                let is_mobile = eff_w < 1024;
                                json!({
                                    "ready": !is_mobile,
                                    "responses": 0,
                                    "queries": 0,
                                    "path": "/app",
                                    "viewport": { "w": eff_w, "h": 900, "dpr": initial_dpr, "mobile": is_mobile }
                                })
                            }
                            Scenario::UnhealthyWarmTab => {
                                // First ready (during warm_slot) succeeds; second ready (during take) reports signed-out!
                                if ready_calls == 1 {
                                    json!({"ready": true, "responses": 0, "queries": 0, "path": "/app", "viewport": {"w": 1280, "h": 900, "dpr": 1, "mobile": false}})
                                } else {
                                    json!({"ready": false, "login": true, "responses": 0, "queries": 0, "path": "/app"})
                                }
                            }
                            _ => json!({
                                "ready": true,
                                "responses": 0,
                                "queries": 0,
                                "path": "/app",
                                "viewport": { "w": 1280, "h": 900, "dpr": 1, "mobile": false }
                            }),
                        }
                    }
                    "temporary" => {
                        temp_active = true;
                        json!({"active": true})
                    }
                    "verify-selection" => {
                        let ok = match &st.scenario {
                            Scenario::MultiTurnVerify { fail_turn1_first_menu: true } => false,
                            _ => !menu_open && !effort_menu_open,
                        };
                        json!({"ok": ok, "overlayOpen": menu_open || effort_menu_open})
                    }
                    "close-overlay" => {
                        menu_open = false;
                        effort_menu_open = false;
                        json!({"clicked": true})
                    }
                    "open-menu" => {
                        st.open_menu_calls.fetch_add(1, Ordering::SeqCst);
                        if matches!(
                            st.scenario,
                            Scenario::MultiTurnVerify { fail_turn1_first_menu: true }
                        ) && sent_turns.len() == 1
                            && st.turn1_menu_failed_once.fetch_add(1, Ordering::SeqCst) == 0
                        {
                            // Inject single SELECTION_UNAVAILABLE fault on turn=1 first attempt
                            json!({"error": "selection_unavailable"})
                        } else {
                            menu_open = true;
                            effort_menu_open = false;
                            json!({"clicked": true})
                        }
                    }
                    "menu" => {
                        let models = if menu_open {
                            json!([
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
                        effort_menu_open = true;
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
                    "attach-file" => match &st.scenario {
                        Scenario::UploadCapture { fail_attach: true, .. } => {
                            json!({"ok": false, "reason": "injected_attach_failure"})
                        }
                        _ => {
                            let fname = args.get("filename").and_then(Value::as_str).unwrap_or("").to_string();
                            let content = args.get("content").and_then(Value::as_str).unwrap_or("").to_string();
                            attached_stem = Some(fname.trim_end_matches(".txt").to_string());
                            st.uploaded_files.lock().unwrap().push((fname, content));
                            json!({"ok": true})
                        }
                    },
                    "attach-status" => {
                        let stem = args.get("stem").and_then(Value::as_str).unwrap_or("");
                        let ok = attached_stem.as_deref() == Some(stem);
                        json!({"attached": ok, "uploading": false, "text": attached_stem.clone().unwrap_or_default()})
                    }
                    "clear-attachments" => {
                        attached_stem = None;
                        json!({"removed": 1})
                    }
                    "fill" | "clear-draft" => json!({"cleared": false}),
                    "send" => {
                        let text = args.get("text").and_then(Value::as_str).unwrap_or("").to_string();
                        sent_turns.push(text.clone());
                        st.sent_turns_all.lock().unwrap().push(text);
                        if matches!(st.scenario, Scenario::Batchexecute429LingerClose) && network_enabled {
                            let ev = json!({
                                "method": "Network.responseReceived",
                                "params": {
                                    "requestId": "req-batch-429",
                                    "type": "XHR",
                                    "response": {
                                        "url": "https://gemini.google.com/_/BardChatUi/data/batchexecute",
                                        "status": 429
                                    }
                                }
                            });
                            let _ = ws.send(WsMsg::Text(ev.to_string().into())).await;
                        }
                        if matches!(st.scenario, Scenario::UploadGenErrThenChunkOk) && network_enabled {
                            let ev1 = json!({
                                "method": "Network.requestWillBeSent",
                                "params": {
                                    "requestId": "req-gql-stream",
                                    "request": {
                                        "url": "https://geminiweb-pa.clients6.google.com/v1/executeGraphqlStream"
                                    }
                                }
                            });
                            let ev2 = json!({
                                "method": "Network.dataReceived",
                                "params": {
                                    "requestId": "req-gql-stream",
                                    "dataLength": 4096
                                }
                            });
                            let _ = ws.send(WsMsg::Text(ev1.to_string().into())).await;
                            let _ = ws.send(WsMsg::Text(ev2.to_string().into())).await;
                        }
                        json!({"submitted": true})
                    }
                    "state" => {
                        let last_prompt = sent_turns.last().cloned().unwrap_or_default();
                        match &st.scenario {
                            Scenario::PendingResponseStall => json!({
                                "path": "/app",
                                "thread": null,
                                "task": false,
                                "queries": sent_turns.len(),
                                "responses": 0,
                                "complete": false,
                                "generating": true,
                                "body": "",
                                "thoughts": "",
                                "liveChars": 0,
                                "queryMatches": true,
                                "temporary": temp_active
                            }),
                            Scenario::Batchexecute429LingerClose => json!({
                                "path": "/app",
                                "thread": null,
                                "task": false,
                                "queries": sent_turns.len(),
                                "responses": 0,
                                "complete": false,
                                "generating": true,
                                "body": "",
                                "thoughts": "",
                                "liveChars": 0,
                                "queryMatches": true,
                                "temporary": temp_active
                            }),
                            Scenario::UploadGenErrThenChunkOk if attached_stem.is_some() => json!({
                                "path": "/app",
                                "thread": null,
                                "task": false,
                                "queries": sent_turns.len(),
                                "responses": sent_turns.len(),
                                "complete": true,
                                "generating": false,
                                "error": "web_generation",
                                "detail": "gen_encountered_error",
                                "body": "",
                                "thoughts": "",
                                "liveChars": 0,
                                "queryMatches": true,
                                "temporary": temp_active
                            }),
                            _ => {
                                let body = if let Some(pos) = last_prompt.find("GEMINI_ACK_") {
                                    let tok: String = last_prompt[pos..]
                                        .chars()
                                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                                        .collect();
                                    if matches!(
                                        st.scenario,
                                        Scenario::UploadCapture { wrap_ack_in_backticks: true, .. }
                                    ) {
                                        format!("`{tok}`.")
                                    } else {
                                        tok
                                    }
                                } else {
                                    format!("OK:turns={}", sent_turns.len())
                                };
                                json!({
                                    "path": "/app",
                                    "thread": null,
                                    "task": false,
                                    "queries": sent_turns.len(),
                                    "responses": sent_turns.len(),
                                    "complete": true,
                                    "generating": false,
                                    "body": body,
                                    "thoughts": "",
                                    "liveChars": body.len(),
                                    "queryMatches": true,
                                    "temporary": temp_active
                                })
                            }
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

fn fast_opts(cdp_url: &str) -> CdpRunOptions {
    let mut o = CdpRunOptions::default_for(cdp_url.to_string(), 1, load_selectors(None).unwrap());
    o.pause_ms = 10;
    o.backoff_ms = 10;
    o.startup_timeout_ms = 5_000;
    o.temporary_settle_ms = 2_000;
    o.close_timeout_ms = 3_000;
    o.idle_timeout_ms = 1_000;
    o
}

fn chat_req(prompt: String) -> WorkerRequest {
    WorkerRequest {
        prompt,
        model: "gemini-4-carbon".into(),
        effort: "high".into(),
        timeout_sec: 15,
        mode: Some("chat".into()),
        include_thoughts: Some(false),
        expect_json_object: Some(false),
        session_id: None,
        first_signal_timeout_sec: None,
        stalled_progress_timeout_sec: None,
        max_retries: None,
    }
}

#[tokio::test]
async fn test_1_viewport_zoom_immunity_and_emulation_witness() {
    // 1. Verify window_target_params enforces 1280x900 desktop & background=false
    let wp = window_target_params("about:blank#x", 1).unwrap();
    assert_eq!(wp["width"], 1280);
    assert_eq!(wp["height"], 900);
    assert_eq!(wp["background"], false);

    // 2. Simulate Chrome Profile persisted 200% zoom -> initial effective width 640 (mobile=true)
    let mock = start_mock(Scenario::ZoomedMobile { initial_dpr: 2.0 }).await;
    let opts = fast_opts(&mock.http_base);
    let env = run_cdp_attempt(&chat_req("hello".into()), &opts, None, None)
        .await
        .expect("zoom compensation must resolve mobile layout and succeed");
    assert_eq!(env.response, "OK:turns=1");

    let emu = mock.shared.emulation_calls.lock().unwrap();
    assert!(emu.len() >= 2, "must apply initial 1280x900 and compensated 2560x1800: {emu:?}");
    assert_eq!(emu[0]["width"], 1280);
    assert_eq!(emu[0]["height"], 900);
    assert_eq!(emu[0]["deviceScaleFactor"], 1);
    assert_eq!(emu[0]["mobile"], false);
    assert_eq!(emu[1]["width"], 2560);
    assert_eq!(emu[1]["height"], 1800);
    assert!(!mock.shared.page_scale_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn test_2_multiturn_skips_menu_when_verified_and_retries_on_mismatch() {
    let long_prompt = "X".repeat(52_000); // 3 chunks when upload disabled

    // Case A: verify-selection returns ok=true on turn>=1 -> open-menu called STRICTLY ONCE!
    let mock_ok = start_mock(Scenario::MultiTurnVerify {
        fail_turn1_first_menu: false,
    })
    .await;
    let mut opts_ok = fast_opts(&mock_ok.http_base);
    opts_ok.upload_threshold_u16 = 0; // force multi-turn chunking
    let env = run_cdp_attempt(&chat_req(long_prompt.clone()), &opts_ok, None, None)
        .await
        .expect("multi-turn chunking should succeed");
    assert_eq!(env.response, "OK:turns=3");
    assert_eq!(
        mock_ok.shared.open_menu_calls.load(Ordering::SeqCst),
        1,
        "turn>=1 must skip nested menu when verify-selection passes"
    );

    // Case B: turn=1 verify-selection returns false AND first menu open fails -> automatic 1-retry recovers!
    let mock_fault = start_mock(Scenario::MultiTurnVerify {
        fail_turn1_first_menu: true,
    })
    .await;
    let mut opts_fault = fast_opts(&mock_fault.http_base);
    opts_fault.upload_threshold_u16 = 0;
    let env2 = run_cdp_attempt(&chat_req(long_prompt), &opts_fault, None, None)
        .await
        .expect("turn=1 selection_unavailable fault must recover via 1-retry");
    assert_eq!(env2.response, "OK:turns=3");
    assert!(mock_fault.shared.open_menu_calls.load(Ordering::SeqCst) >= 3);
}

#[tokio::test]
async fn test_3_pending_response_stall_aborts_with_web_idle_within_timeout() {
    let mock = start_mock(Scenario::PendingResponseStall).await;
    let mut opts = fast_opts(&mock.http_base);
    opts.first_signal_timeout_ms = 300;
    // Use non-heavy model so carbon-high 240s floor isn't applied during this fast unit test
    let mut req = chat_req("stall test".into());
    req.model = "gemini-4-neon".into();
    req.effort = "low".into();

    let started = Instant::now();
    let err = run_cdp_attempt(&req, &opts, None, None)
        .await
        .expect_err("PENDING-RESPONSE stall with zero output must abort with GW_WEB_IDLE");
    assert_eq!(err.code, WEB_IDLE);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "must abort promptly near first_signal_timeout_ms, took {:?}",
        started.elapsed()
    );
    assert!(
        mock.shared.targets.lock().unwrap().is_empty(),
        "stalled tab must be closed cleanly"
    );
}

#[tokio::test]
async fn test_4_upload_primary_sha256_exact_and_chunk_fallback_with_safe_ack() {
    // 4a. Primary upload path: >24k UTF-16 including emojis & empty lines -> 1 single turn + SHA-256 exact match
    let mut prompt = String::new();
    for i in 0..700 {
        prompt.push_str(&format!("Line {i}: 🚀 日本語测试 — alpha beta gamma delta epsilon\n\n"));
    }
    assert!(utf16_len(&prompt) > UI_LIMIT_UTF16);
    let expected_sha = sha256_hex(prompt.as_bytes());

    let mock_up = start_mock(Scenario::UploadCapture {
        fail_attach: false,
        wrap_ack_in_backticks: false,
    })
    .await;
    let opts_up = fast_opts(&mock_up.http_base);
    let env = run_cdp_attempt(&chat_req(prompt.clone()), &opts_up, None, None)
        .await
        .expect("single-file attachment upload primary path must succeed");
    assert_eq!(env.response, "OK:turns=1", "upload must collapse 24KB+ into 1 turn");
    let files = mock_up.shared.uploaded_files.lock().unwrap();
    assert_eq!(files.len(), 1);
    assert!(files[0].0.starts_with("context_") && files[0].0.ends_with(".txt"));
    assert_eq!(sha256_hex(files[0].1.as_bytes()), expected_sha, "uploaded bytes must match prompt SHA-256 bit-exact");

    // 4b. Default (GWM_ALLOW_CHUNK_FALLBACK unset): upload failure returns retryable GW_WEB_GENERATION
    //     so execute_cdp_request opens a fresh clean tab instead of silently dropping into broken chunking.
    let prev_chunk = std::env::var("GWM_ALLOW_CHUNK_FALLBACK").ok();
    unsafe { std::env::remove_var("GWM_ALLOW_CHUNK_FALLBACK"); }
    let mock_no_fb = start_mock(Scenario::UploadCapture {
        fail_attach: true,
        wrap_ack_in_backticks: true,
    })
    .await;
    let err_no_fb = run_cdp_attempt(&chat_req(prompt.clone()), &fast_opts(&mock_no_fb.http_base), None, None)
        .await
        .expect_err("default upload failure must return retryable GW_WEB_GENERATION, not silent chunk fallback");
    assert_eq!(err_no_fb.code, WEB_GENERATION);

    // 4c. Explicit opt-in (GWM_ALLOW_CHUNK_FALLBACK=1): upload failure falls back to chunking + relaxed safe ACK
    unsafe { std::env::set_var("GWM_ALLOW_CHUNK_FALLBACK", "1"); }
    let mock_fb = start_mock(Scenario::UploadCapture {
        fail_attach: true,
        wrap_ack_in_backticks: true,
    })
    .await;
    let opts_fb = fast_opts(&mock_fb.http_base);
    let env_fb = run_cdp_attempt(&chat_req(prompt.clone()), &opts_fb, None, None)
        .await
        .expect("opt-in GWM_ALLOW_CHUNK_FALLBACK=1 must fall back to chunking");
    match prev_chunk {
        Some(v) => unsafe { std::env::set_var("GWM_ALLOW_CHUNK_FALLBACK", v); },
        None => unsafe { std::env::remove_var("GWM_ALLOW_CHUNK_FALLBACK"); },
    }
    let expected_turns = context_parts(&prompt, "0123456789abcdef").len();
    assert_eq!(env_fb.response, format!("OK:turns={expected_turns}"));
}

proptest! {
    #[test]
    fn prop_safe_ack_accepts_formatting_and_rejects_extra_prose(
        token in "[a-f0-9]{16}",
        num in 1usize..50,
        extra in "[A-Za-z]{2,20}"
    ) {
        let ack = format!("GEMINI_ACK_{}_{}", token, num);
        let backtick = format!("  `{}`.  ", ack);
        let fenced = format!("```text\n{}\n```", ack);
        let quoted = format!("\"{}\"。", ack);
        let bad_prefix = format!("{} {}", extra, ack);
        let bad_suffix = format!("{}\n{}", ack, extra);
        let bad_sure = format!("Sure! {}", ack);
        prop_assert!(matches_safe_ack(&ack, &ack));
        prop_assert!(matches_safe_ack(&backtick, &ack));
        prop_assert!(matches_safe_ack(&fenced, &ack));
        prop_assert!(matches_safe_ack(&quoted, &ack));
        // Must REJECT any extra natural language prose (prevents silent premature answers)
        prop_assert!(!matches_safe_ack(&bad_prefix, &ack));
        prop_assert!(!matches_safe_ack(&bad_suffix, &ack));
        prop_assert!(!matches_safe_ack(&bad_sure, &ack));
    }
}

#[tokio::test]
async fn test_5_antiban_429_escalation_sorry_instant_cooldown_and_warm_reaper() {
    // 5a. Network 429 detection covers batchexecute, StreamGenerate, executeGraphqlStream, executeQuery, Document, and /sorry/, ignores telemetry
    assert!(is_rate_limit_response("XHR", 429, "https://gemini.google.com/_/BardChatUi/data/batchexecute"));
    assert!(is_rate_limit_response("Fetch", 429, "https://gemini.google.com/_/BardChatUi/data/assistant.lamda.BardFrontendService/StreamGenerate"));
    assert!(is_rate_limit_response("Fetch", 429, "https://geminiweb-pa.clients6.google.com/v1/executeGraphqlStream"));
    assert!(is_rate_limit_response("Fetch", 429, "https://gemini.google.com/u/1/_/BardChatUi/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery"));
    assert!(is_rate_limit_response("Document", 429, "https://gemini.google.com/app"));
    assert!(is_rate_limit_response("Document", 200, "https://www.google.com/sorry/index?continue=https://gemini.google.com"));
    assert!(!is_rate_limit_response("Fetch", 429, "https://play.google.com/log"));

    // 5b. Exponential 429 escalation (60s -> 180s -> 600s), /sorry/ 1800s, and 3x success reset
    let tmp = TempDir::new().unwrap();
    let pace = tmp.path().join("pace");
    let now = 1_000_000u64;
    assert!(admit_pace_with_clock(Some(&pace), Some("GW_WEB_LIMIT"), || now).unwrap());
    let s1 = std::fs::read_to_string(&pace).unwrap();
    assert!(s1.starts_with(&(now + 60_000).to_string()), "1st 429 = 60s, got {s1}");

    assert!(admit_pace_with_clock(Some(&pace), Some("GW_WEB_LIMIT"), || now + 61_000).unwrap());
    let s2 = std::fs::read_to_string(&pace).unwrap();
    assert!(s2.starts_with(&(now + 61_000 + 180_000).to_string()), "2nd 429 = 180s, got {s2}");

    assert!(admit_pace_with_clock(Some(&pace), Some("GW_WEB_LIMIT"), || now + 250_000).unwrap());
    let s3 = std::fs::read_to_string(&pace).unwrap();
    assert!(s3.starts_with(&(now + 250_000 + 600_000).to_string()), "3rd 429 = 600s, got {s3}");

    // 3 consecutive successes reset consecutive_limits back to 0 (next 429 starts at 60s again)
    record_pace_success(Some(&pace));
    record_pace_success(Some(&pace));
    record_pace_success(Some(&pace));
    assert!(admit_pace_with_clock(Some(&pace), Some("GW_WEB_LIMIT"), || now + 900_000).unwrap());
    let s_reset = std::fs::read_to_string(&pace).unwrap();
    assert!(s_reset.starts_with(&(now + 900_000 + 60_000).to_string()), "after 3 OKs reset to 60s, got {s_reset}");

    // /sorry/ sets 1800s immediately
    assert!(admit_pace_with_clock(Some(&pace), Some("GW_WEB_SORRY"), || now + 970_000).unwrap());
    let s_sorry = std::fs::read_to_string(&pace).unwrap();
    assert!(s_sorry.starts_with(&(now + 970_000 + 1_800_000).to_string()), "/sorry/ = 1800s, got {s_sorry}");
    assert!(is_pace_cooling_down(Some(&pace), || now + 970_500));

    // Jitter produces values in [2000, 3500] ms
    let pace_j = tmp.path().join("pace_j");
    assert!(admit_pace_jittered(Some(&pace_j), None, 1500, || 10_000).unwrap());
    let stamp_j: u64 = std::fs::read_to_string(&pace_j).unwrap().trim().parse().unwrap();
    assert!((12_000..=13_500).contains(&stamp_j), "jittered stamp {stamp_j} out of [12000,13500]");

    // 5c. Instant (<500ms) cooldown write on batchexecute 429 EVEN WHEN tab close lingers 1.5s,
    //     and WarmTabPool creates 0 tabs during cooldown!
    let mock429 = start_mock(Scenario::Batchexecute429LingerClose).await;
    let lock_dir = tmp.path().join("locks");
    std::fs::create_dir_all(&lock_dir).unwrap();
    std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let pace_live = tmp.path().join("pace_live");
    let mut pool = LocalCdpPool::new(mock429.http_base.clone(), 2, Some(pace_live.clone()), None, true).unwrap();
    pool.runtime_dir = lock_dir;
    pool.login_lease_path = tmp.path().join("no-lease");

    let pace_watch = pace_live.clone();
    let watcher = tokio::spawn(async move {
        let watch_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < watch_deadline {
            if let Ok(txt) = std::fs::read_to_string(&pace_watch) {
                if txt.split_whitespace().nth(1) == Some("1") {
                    return Some(Instant::now());
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    });

    let err = pool
        .run_call(&chat_req("trigger 429".into()), Duration::from_secs(10), None)
        .await
        .expect_err("batchexecute 429 must fail with GW_WEB_LIMIT");
    let call_finished_at = Instant::now();
    assert_eq!(err.code, WEB_LIMIT);
    let cooldown_at = watcher
        .await
        .unwrap()
        .expect("cooldown file must be written immediately on 429");
    let lead_time = call_finished_at.saturating_duration_since(cooldown_at);
    assert!(
        lead_time >= Duration::from_millis(1000),
        "429 cooldown must persist BEFORE the 1.5s lingering tab close completes (lead_time={lead_time:?})"
    );
    // WarmTabPool must have 0 tabs created after 429 error / during cooldown
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pool.warm_pool.as_ref().unwrap().len().await, 0, "must not warm tabs during 429 cooldown");
    pool.shutdown().await;

    // 5d. WarmTabPool TTL reaper auto-closes expired tabs AND take() rejects unhealthy signed-out tabs
    let mock_warm = start_mock(Scenario::UnhealthyWarmTab).await;
    let wp_reap = WarmTabPool::new(Duration::from_millis(150));
    let o_w = fast_opts(&mock_warm.http_base);
    wp_reap.warm_slot(o_w.clone()).await;
    assert_eq!(wp_reap.len().await, 1);
    let reap_deadline = Instant::now() + Duration::from_secs(2);
    while wp_reap.len().await != 0 && Instant::now() < reap_deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(wp_reap.len().await, 0, "periodic reaper must sweep expired warm tabs");
    assert!(mock_warm.shared.targets.lock().unwrap().is_empty(), "swept warm tab must be closed");
    wp_reap.close_all().await;

    // take() health check rejects tab that signed out after warming
    let mock_bad = start_mock(Scenario::UnhealthyWarmTab).await;
    let wp_hc = WarmTabPool::new(Duration::from_secs(300));
    wp_hc.warm_slot(fast_opts(&mock_bad.http_base)).await;
    assert_eq!(wp_hc.len().await, 1);
    assert!(wp_hc.take(1).await.is_none(), "take() must reject signed-out warm tab");
    assert!(mock_bad.shared.targets.lock().unwrap().is_empty(), "rejected warm tab must be closed");
    wp_hc.close_all().await;
}

#[test]
fn test_6_multi_account_authuser_url_and_login_probe_detection() {
    use gwm::cdp::default_gemini_app_url;
    use gwm::cli_ops::{login_tabs_ready_to_probe, parse_gemini_authuser_from_url};

    assert_eq!(parse_gemini_authuser_from_url("https://gemini.google.com/app"), None);
    assert_eq!(parse_gemini_authuser_from_url("https://gemini.google.com/u/1/app"), Some(1));
    assert_eq!(parse_gemini_authuser_from_url("https://gemini.google.com/u/9/app/abc12345"), Some(9));
    assert_eq!(parse_gemini_authuser_from_url("https://gemini.google.com/u/10/app"), None);
    assert_eq!(parse_gemini_authuser_from_url("https://evil.example/u/1/app"), None);

    assert!(login_tabs_ready_to_probe(&[json!({
        "type": "page",
        "url": "https://gemini.google.com/u/1/app"
    })]));
    assert!(!login_tabs_ready_to_probe(&[
        json!({"type": "page", "url": "https://gemini.google.com/app"}),
        json!({"type": "page", "url": "https://accounts.google.com/AddSession?continue=https://gemini.google.com/app"})
    ]));

    let prev = std::env::var("GWM_AUTHUSER").ok();
    unsafe { std::env::remove_var("GWM_AUTHUSER"); }
    assert_eq!(default_gemini_app_url(), "https://gemini.google.com/app");
    unsafe { std::env::set_var("GWM_AUTHUSER", "0"); }
    assert_eq!(default_gemini_app_url(), "https://gemini.google.com/app");
    unsafe { std::env::set_var("GWM_AUTHUSER", "1"); }
    assert_eq!(default_gemini_app_url(), "https://gemini.google.com/u/1/app");
    unsafe { std::env::set_var("GWM_AUTHUSER", "99"); }
    assert_eq!(default_gemini_app_url(), "https://gemini.google.com/app");
    match prev {
        Some(v) => unsafe { std::env::set_var("GWM_AUTHUSER", v); },
        None => unsafe { std::env::remove_var("GWM_AUTHUSER"); },
    }
}

#[tokio::test]
async fn test_7_slot_cancel_during_rpm_wait_releases_flock_raii() {
    let tmp = TempDir::new().unwrap();
    let lock_dir = tmp.path().join("locks");
    std::fs::create_dir_all(&lock_dir).unwrap();
    std::fs::set_permissions(&lock_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    let prev_rpm = std::env::var("GWM_MAX_RPM").ok();
    unsafe { std::env::set_var("GWM_MAX_RPM", "1"); }
    let mut pool = LocalCdpPool::new("http://127.0.0.1:29229".into(), 1, None, None, false).unwrap();
    match prev_rpm {
        Some(v) => unsafe { std::env::set_var("GWM_MAX_RPM", v); },
        None => unsafe { std::env::remove_var("GWM_MAX_RPM"); },
    }
    pool.runtime_dir = lock_dir;
    pool.login_lease_path = tmp.path().join("no-lease");

    // First lease consumes the sole RPM slot (1/1) then drops its flock.
    let lease1 = pool.acquire_slot(Duration::from_secs(2)).await.expect("first lease");
    drop(lease1);

    // Second acquire_slot obtains global_fd + slot_fd, then blocks in admit_rpm_budget().await.
    // Cancel it mid-await; RAII FlockFdGuard MUST close both FDs so slot lock is NOT leaked!
    let pool_clone = pool.clone();
    let h = tokio::spawn(async move {
        let _ = pool_clone.acquire_slot(Duration::from_secs(30)).await;
    });
    tokio::time::sleep(Duration::from_millis(120)).await;
    h.abort();
    let _ = h.await;

    // Verify both global lock and slot-1 lock can be acquired immediately without EWOULDBLOCK!
    let pool_unlimited = {
        let prev = std::env::var("GWM_MAX_RPM").ok();
        unsafe { std::env::set_var("GWM_MAX_RPM", "0"); }
        let mut p = LocalCdpPool::new("http://127.0.0.1:29229".into(), 1, None, None, false).unwrap();
        match prev {
            Some(v) => unsafe { std::env::set_var("GWM_MAX_RPM", v); },
            None => unsafe { std::env::remove_var("GWM_MAX_RPM"); },
        }
        p.runtime_dir = pool.runtime_dir.clone();
        p.login_lease_path = tmp.path().join("no-lease");
        p
    };
    let lease_after_cancel = pool_unlimited
        .acquire_slot(Duration::from_millis(500))
        .await
        .expect("cancelled acquire_slot must not leak flock FDs");
    assert_eq!(lease_after_cancel.slot, 1);
    drop(lease_after_cancel);
    pool.shutdown().await;
    pool_unlimited.shutdown().await;
}

#[tokio::test]
async fn test_8_deep_thinking_3600s_defaults_zero_disable_and_no_sentinel_discard() {
    use gwm::cdp::{execute_cdp_request, JSON_SUFFIX_SENTINEL};
    use gwm::config::DEFAULT_TIMEOUT_SEC;

    assert_eq!(DEFAULT_TIMEOUT_SEC, 3600, "default total timeout must cover multi-attempt deep thinking");
    let def = CdpRunOptions::default_for("http://127.0.0.1:29229".into(), 1, load_selectors(None).unwrap());
    assert_eq!(def.first_signal_timeout_ms, 3_600_000);
    assert_eq!(def.stalled_progress_timeout_ms, 3_600_000);
    assert_eq!(def.upload_timeout_ms, 60_000);
    assert_eq!(def.max_retries, 5);
    assert_eq!(gwm::cdp::MAX_RETRIES, 8);

    // Prompt ending with JSON_SUFFIX_SENTINEL returning non-JSON text with expect_json_object: None
    // MUST succeed without silent discard/retry!
    let mock = start_mock(Scenario::ZoomedMobile { initial_dpr: 1.0 }).await;
    let mut opts = fast_opts(&mock.http_base);
    opts.retry_min_remaining_ms = 500;
    let mut req = chat_req(format!("Analyze this.\n{JSON_SUFFIX_SENTINEL}"));
    req.expect_json_object = None;
    let env = execute_cdp_request(&req, &opts, None, None)
        .await
        .expect("JSON_SUFFIX_SENTINEL must not implicitly discard valid response when expect_json_object is None");
    assert_eq!(env.response, "OK:turns=1");

    // Setting first_signal_timeout_sec=Some(0) & stalled_progress_timeout_sec=Some(0) disables early abort
    // (must NOT treat 0 as Duration::ZERO instant timeout!).
    let mut req_zero = chat_req("hello zero".into());
    req_zero.first_signal_timeout_sec = Some(0);
    req_zero.stalled_progress_timeout_sec = Some(0);
    let env_zero = execute_cdp_request(&req_zero, &opts, None, None)
        .await
        .expect("0 timeout must disable early abort, not trigger instant timeout");
    assert_eq!(env_zero.response, "OK:turns=1");
}

#[test]
fn test_9_page_js_does_not_classify_rate_limit_prose_as_web_limit() {
    // Verify bundled selectors.json bodyError excludes rate-limit/quota prose while genericError retains it for banners
    let sel = load_selectors(None).unwrap();
    let body_err = sel["regex"]["bodyError"].as_str().expect("bodyError regex must exist");
    let gen_err = sel["regex"]["genericError"].as_str().expect("genericError regex must exist");
    assert!(!body_err.contains("rate limit"), "bodyError must never match normal 'rate limit' prose");
    assert!(!body_err.contains("quota exceeded"), "bodyError must never match normal 'quota exceeded' prose");
    assert!(gen_err.contains("rate limit"), "genericError for real UI banners must still match rate limit");
    // Verify BUNDLED_PAGE_JS contains thoughtRawChars and error detail enums
    assert!(BUNDLED_PAGE_JS.contains("thoughtRawChars"));
    assert!(BUNDLED_PAGE_JS.contains("gen_encountered_error"));
    assert!(BUNDLED_PAGE_JS.contains("banner_rate_limit"));
}

#[tokio::test]
async fn test_10_upload_gen_err_falls_back_to_chunk_and_propagates_error_detail() {
    use gwm::cdp::execute_cdp_request;

    // Build a >24KB prompt (guaranteed to trigger upload primary path on attempt 0)
    let big_prompt = "X".repeat(UI_LIMIT_UTF16 + 2000);

    // 10a. Default (GWM_UPLOAD_FALLBACK_ON_GEN_ERR unset): stays pure upload across retries and propagates sanitized error_class
    let prev_fb = std::env::var("GWM_UPLOAD_FALLBACK_ON_GEN_ERR").ok();
    unsafe { std::env::remove_var("GWM_UPLOAD_FALLBACK_ON_GEN_ERR"); }
    let mock_err = start_mock(Scenario::UploadGenErrThenChunkOk).await;
    let mut opts_pure_upload = fast_opts(&mock_err.http_base);
    opts_pure_upload.max_retries = 2;
    opts_pure_upload.retry_min_remaining_ms = 500;
    let err = execute_cdp_request(&chat_req(big_prompt.clone()), &opts_pure_upload, None, None)
        .await
        .expect_err("default pure-upload retries must stay on upload (not chunk) and fail with GW_WEB_GENERATION");
    assert_eq!(err.code, WEB_GENERATION);
    assert_eq!(err.detail.as_deref(), Some("gen_encountered_error"));
    assert_eq!(mock_err.shared.uploaded_files.lock().unwrap().len(), 3, "all 3 attempts (0..=2) must use pure upload");

    // 10b. Opt-in (GWM_UPLOAD_FALLBACK_ON_GEN_ERR=1): attempt 1 switches from upload to chunk after GW_WEB_GENERATION
    unsafe { std::env::set_var("GWM_UPLOAD_FALLBACK_ON_GEN_ERR", "1"); }
    let mock_fb = start_mock(Scenario::UploadGenErrThenChunkOk).await;
    let mut opts_fb = fast_opts(&mock_fb.http_base);
    opts_fb.max_retries = 2;
    opts_fb.retry_min_remaining_ms = 500;
    let env = execute_cdp_request(&chat_req(big_prompt), &opts_fb, None, None)
        .await
        .expect("opt-in GWM_UPLOAD_FALLBACK_ON_GEN_ERR=1 must fallback to chunk on attempt 1");
    match prev_fb {
        Some(v) => unsafe { std::env::set_var("GWM_UPLOAD_FALLBACK_ON_GEN_ERR", v); },
        None => unsafe { std::env::remove_var("GWM_UPLOAD_FALLBACK_ON_GEN_ERR"); },
    }
    assert_eq!(mock_fb.shared.uploaded_files.lock().unwrap().len(), 1, "attempt 1 must not re-upload");
    assert!(env.response.starts_with("OK:turns="), "unexpected fallback response: {}", env.response);
    let turns: usize = env.response.trim_start_matches("OK:turns=").parse().unwrap();
    assert!(turns >= 2, "chunk fallback must send >=2 turns, got {turns}");

    // 10c. GwError::with_detail builder sanity
    let e = GwError::new(502, WEB_GENERATION).with_detail(Some("gen_encountered_error".into()));
    assert_eq!(e.detail.as_deref(), Some("gen_encountered_error"));
}
