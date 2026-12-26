//! End-to-end HTTP gateway & CLI (`gwm ask`) integration tests using synthetic workers.

use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use gwm::protocol::sha256_hex;

const TOKEN: &str = "synthetic-e2e-bearer-token-32chars-0001";

fn gwm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gwm"))
}

/// Synthetic POSIX Python/shell-free? Wait: use `/bin/sh` or python3?
/// Use `/usr/bin/env python3`? No, check pure Python3 or compile tiny shell/python worker.
/// Python3 from system/venv is fine for synthetic e2e test script!
fn create_mock_worker(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let script = format!(
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time

state = pathlib.Path({state_dir:?})
line = sys.stdin.readline()
if not line:
    sys.exit(1)
req = json.loads(line)
prompt = req["prompt"]
model = req["model"]
effort = req["effort"]

# Record calls for task / expect_json assertions
if req.get("mode") == "task":
    with (state / "task.calls").open("a") as f:
        f.write(prompt.splitlines()[0] + "\n")
if req.get("expect_json_object") is True:
    with (state / "expect_json.calls").open("a") as f:
        f.write("1\n")

# Verify gateway bearer token is scrubbed from child env
if "GEMINI_WEB_GATEWAY_TOKEN" in os.environ or "GWM_GATEWAY_TOKEN" in os.environ:
    sys.stderr.write("token_leaked\n")
    sys.exit(1)

if prompt.startswith("busy:"):
    sys.exit(75)
if prompt.startswith("known:"):
    sys.stderr.write("selection_mismatch\nsecret-diagnostic-never-leak\n")
    sys.exit(1)
if prompt.startswith("failure:"):
    sys.stderr.write("raw-secret-stderr\n")
    sys.exit(1)
if prompt.startswith("hold:"):
    tag = prompt.split(":", 1)[1].strip()
    (state / f"{{tag}}.started").write_text("1")
    # Wait until stdin hits EOF (client disconnect / cancel)
    sys.stdin.read()
    (state / f"{{tag}}.eof").write_text("1")
    sys.exit(1)

env = {{
    "status": "SUCCESS",
    "model": model,
    "effort": effort,
    "response": prompt,
    "usage": None,
}}
if "timeout-budget-fixture" in prompt:
    env["response"] = str(req["timeout_sec"])
if "watchdog-budget-fixture" in prompt:
    env["response"] = str(req.get("first_signal_timeout_sec", req["timeout_sec"])) + "/" + str(req.get("stalled_progress_timeout_sec", req["timeout_sec"]))
if prompt.startswith("<client_tools>") and prompt.endswith("</client_tool_call>"):
    env["response"] = prompt.split("</client_tools>", 1)[1].strip()
if prompt == "plugin-settings-fixture":
    env["response"] = os.environ.get("GWM_PACE_MS", "missing")
if req.get("mode") == "regular":
    env["session_id"] = "/app/regularthread1234"
elif req.get("mode") == "session":
    env["session_id"] = req["session_id"]
elif prompt == "session-metadata-unexpected-fixture":
    env["session_id"] = "/app/unexpected1234"
sys.stdout.write(json.dumps(env, ensure_ascii=False, separators=(",", ":")) + "\n")
sys.stdout.flush()
"#,
        state_dir = dir.to_string_lossy().to_string()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path
}

struct RunningGateway {
    child: Child,
    port: u16,
}

impl RunningGateway {
    fn start(worker: &Path, extra_args: &[&str]) -> Self {
        let mut cmd = Command::new(gwm_bin());
        cmd.arg("gateway")
            .arg("--worker")
            .arg(worker)
            .arg("--port")
            .arg("0")
            .args(extra_args)
            .env("GEMINI_WEB_GATEWAY_TOKEN", TOKEN)
            .env_remove("GWM_GATEWAY_TOKEN")
            .env_remove("GW_PACE_FILE")
            .env_remove("GWM_PACE_FILE")
            .env_remove("GWM_TIMEOUT_SEC")
            .env_remove("GWM_PACE_MS")
            .env_remove("GWM_DEFAULT_MODE")
            .env_remove("GWM_FIRST_SIGNAL_TIMEOUT_SEC")
            .env_remove("GWM_STALLED_PROGRESS_TIMEOUT_SEC")
            .env("GWM_CONFIG_DIR", worker.parent().unwrap())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("spawn gwm gateway");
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

impl Drop for RunningGateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).expect("valid json body")
    }
}

fn raw_http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> HttpResp {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let has_host = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host"));
    let mut req = format!("{method} {path} HTTP/1.1\r\n");
    if !has_host {
        req.push_str(&format!("Host: 127.0.0.1:{port}\r\n"));
    }
    req.push_str("Connection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(b) = body {
        let has_cl = headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"));
        if !has_cl {
            req.push_str(&format!("Content-Length: {}\r\n", b.len()));
        }
    }
    req.push_str("\r\n");
    // Keep the body with the headers even when the gateway rejects a request early.
    let mut req = req.into_bytes();
    req.extend_from_slice(body.unwrap_or_default());
    stream.write_all(&req).unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, mut rest) = text.split_once("\r\n\r\n").expect("http response framing");
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut hdrs = Vec::new();
    let mut is_chunked = false;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            let val = v.trim().to_string();
            if k.eq_ignore_ascii_case("transfer-encoding") && val.eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            }
            hdrs.push((k.trim().to_string(), val));
        }
    }
    if is_chunked {
        rest = Box::leak(decode_chunked(rest).into_boxed_str());
    }
    HttpResp {
        status,
        headers: hdrs,
        body: rest.to_string(),
    }
}

fn decode_chunked(input: &str) -> String {
    let mut out = String::new();
    let mut rem = input;
    while let Some((hex_len, after_len)) = rem.split_once("\r\n") {
        let len = usize::from_str_radix(hex_len.trim(), 16).unwrap_or(0);
        if len == 0 {
            break;
        }
        out.push_str(&after_len[..len]);
        rem = &after_len[len + 2..];
    }
    out
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for {}", path.display());
}

#[test]
fn gateway_inference_and_mcp_default_to_3600_with_explicit_larger_cap() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(&worker, &["--timeout-sec", "7200"]);
    let auth = format!("Bearer {TOKEN}");
    let base_headers = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
    let body = serde_json::to_vec(&json!({"model":"gemini-4-carbon","messages":[{"role":"user","content":"timeout-budget-fixture"}]})).unwrap();
    let result = raw_http(gw.port, "POST", "/raw/v1/chat/completions", &base_headers, Some(&body));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "3600");
    let result = raw_http(gw.port, "POST", "/raw/v1/chat/completions", &[("Authorization", &auth), ("Content-Type", "application/json"), ("X-GW-Timeout-Sec", "5400")], Some(&body));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "5400");
    let watchdog = serde_json::to_vec(&json!({"model":"gemini-4-carbon","messages":[{"role":"user","content":"watchdog-budget-fixture"}]})).unwrap();
    let result = raw_http(gw.port, "POST", "/raw/v1/chat/completions", &base_headers, Some(&watchdog));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "3600/3600");
    let result = raw_http(gw.port, "POST", "/raw/v1/chat/completions", &[("Authorization", &auth), ("Content-Type", "application/json"), ("X-GW-First-Signal-Timeout-Sec", "0"), ("X-GW-Stalled-Timeout-Sec", "123")], Some(&watchdog));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "0/123");
    let env_file = tmp.path().join("gateway.env");
    fs::write(&env_file, "GWM_FIRST_SIGNAL_TIMEOUT_SEC=5000\nGWM_STALLED_PROGRESS_TIMEOUT_SEC=0\n").unwrap();
    fs::set_permissions(&env_file, fs::Permissions::from_mode(0o600)).unwrap();
    let configured = RunningGateway::start(&worker, &["--timeout-sec", "7200", "--first-signal-timeout-sec", "5400"]);
    let result = raw_http(configured.port, "POST", "/raw/v1/chat/completions", &base_headers, Some(&watchdog));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "5400/0");
    let result = raw_http(configured.port, "POST", "/raw/v1/chat/completions", &[("Authorization", &auth), ("Content-Type", "application/json"), ("X-GW-First-Signal-Timeout-Sec", "0"), ("X-GW-Stalled-Timeout-Sec", "123")], Some(&watchdog));
    assert_eq!(result.json()["choices"][0]["message"]["content"], "0/123");
    let schema = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
    let r = raw_http(gw.port, "POST", "/mcp", &base_headers, Some(&schema)).json();
    let input = &r["result"]["tools"][0]["inputSchema"];
    assert_eq!(input["properties"]["timeout_sec"]["default"], 3600);
    assert_eq!(input["properties"]["timeout_sec"]["maximum"], 7200);
    assert!(!input["required"].as_array().unwrap().contains(&json!("timeout_sec")));
    for (explicit, header, expected) in [(None, None, "3600"), (Some(5400), None, "5400"), (None, Some("120"), "120"), (None, Some("5400"), "5400")] {
        let mut args = json!({"prompt":"timeout-budget-fixture","model":"gemini-4-carbon"});
        if let Some(value) = explicit { args["timeout_sec"] = json!(value); }
        let body = serde_json::to_vec(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"gemini_ask","arguments":args}})).unwrap();
        let mut headers = base_headers.to_vec();
        if let Some(value) = header { headers.push(("X-GW-Timeout-Sec", value)); }
        let result = raw_http(gw.port, "POST", "/mcp", &headers, Some(&body)).json();
        assert_eq!(result["result"]["isError"], false);
        let inner: Value = serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner["response"], expected);
    }
}

#[test]
fn gateway_loads_mode_and_pace_from_private_config() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let config = tmp.path().join("gateway.env");
    fs::write(&config, "GWM_DEFAULT_MODE=task\nGWM_PACE_MS=3500\n").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");
    let body = serde_json::to_vec(&json!({"model":"gemini-4-carbon", "messages":[{"role":"user","content":"plugin-settings-fixture"}]})).unwrap();
    let response = raw_http(gw.port, "POST", "/v1/chat/completions", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&body));
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-GW-Mode"), Some("task"));
    assert_eq!(response.header("X-GW-Effort"), Some("default"));
    assert_eq!(response.json()["choices"][0]["message"]["content"], "3500");
}

#[test]
fn gateway_e2e_routes_headers_auth_raw_prompt_ref_dedup_and_errors() {
    let tmp = TempDir::new().unwrap();
    let ref_dir = tmp.path().join("refs");
    fs::create_dir(&ref_dir).unwrap();
    fs::set_permissions(&ref_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(
        &worker,
        &[
            "--allow-prompt-ref",
            ref_dir.to_str().unwrap(),
            "--dedup-window-sec",
            "10",
        ],
    );
    let auth = format!("Bearer {TOKEN}");

    // 1. GET /healthz & GET /v1/models
    let r = raw_http(gw.port, "GET", "/healthz", &[], None);
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["status"], "ok");
    assert_eq!(r.json()["executable"], false);

    for model_path in ["/v1/models", "/text/v1/models", "/raw/v1/models"] {
        let r = raw_http(gw.port, "GET", model_path, &[("Authorization", &auth)], None);
        assert_eq!(r.status, 200);
        let ids: Vec<String> = r.json()["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ids, vec!["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", "gemini-auto"]);
        assert_eq!(r.json()["data"][0]["owned_by"], "gemini-web-mcp");
    }

    // 2. Security rejections
    let sample = br#"{"model":"gemini-4-carbon","messages":[{"role":"user","content":"hi"}]}"#;
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", "Bearer wrong"), ("Content-Type", "application/json")],
        Some(sample),
    );
    assert_eq!(r.status, 401);
    assert_eq!(r.header("X-GW-Error-Tag"), Some("GW_UNAUTHORIZED"));

    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Host", "evil.example"),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        Some(sample),
    );
    assert_eq!(r.status, 403);

    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Origin", "http://evil.example"),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        Some(sample),
    );
    assert_eq!(r.status, 403);

    let r = raw_http(gw.port, "GET", "/v1/chat/completions", &[("Authorization", &auth)], None);
    assert_eq!(r.status, 405);

    // Duplicate JSON key rejected with 400
    let dup = br#"{"model":"gemini-4-carbon","stream":true,"stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(dup),
    );
    assert_eq!(r.status, 400);
    assert_eq!(r.header("X-GW-Error-Tag"), Some("GW_INVALID_REQUEST"));

    // Oversized Content-Length rejected with 413
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("Content-Length", "999999999"),
        ],
        None,
    );
    assert_eq!(r.status, 413);
    assert_eq!(r.header("X-GW-Error-Tag"), Some("GW_LIMIT"));

    // 3. Chat, Responses, Vertex, Gemini, /raw/ passthrough + X-GW-* headers + X-GW-Expect-Json
    let raw_body = json!({
        "model": "gemini-4-carbon-chat-med",
        "tools": [{"type": "function"}],
        "messages": [
            {"role": "system", "content": "HUGE HARNESS BOILERPLATE TO STRIP"},
            {"role": "user", "content": "exact verbatim \"raw\" line\n2"}
        ]
    });
    let raw_bytes = serde_json::to_vec(&raw_body).unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("X-GW-Expect-Json", "1"),
            ("X-GW-Timeout-Sec", "30"),
        ],
        Some(&raw_bytes),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.header("X-GW-Model"), Some("gemini-4-carbon"));
    assert_eq!(r.header("X-GW-Mode"), Some("chat"));
    assert_eq!(r.header("X-GW-Effort"), Some("medium"));
    assert_eq!(
        r.json()["choices"][0]["message"]["content"],
        "exact verbatim \"raw\" line\n2"
    );
    assert!(tmp.path().join("expect_json.calls").exists());

    // Model-only clients such as Magpie explicitly opt into saved history through the suffix.
    let regular = serde_json::to_vec(&json!({
        "model": "gemini-4-neon-regular",
        "reasoning_effort": "medium",
        "messages": [{"role": "user", "content": "regular alias fixture"}]
    })).unwrap();
    let r = raw_http(gw.port, "POST", "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json"), ("X-GW-Timeout-Sec", "30")],
        Some(&regular));
    assert_eq!(r.status, 200);
    assert_eq!(r.header("X-GW-Model"), Some("gemini-4-neon"));
    assert_eq!(r.header("X-GW-Mode"), Some("regular"));
    assert_eq!(r.header("X-GW-Effort"), Some("medium"));
    assert_eq!(r.json()["choices"][0]["message"]["content"], "regular alias fixture");

    // 4. --allow-prompt-ref on /raw/ resolves and unlinks (single-use)
    let ref_id = "11111111-2222-4333-8444-555555555555";
    let ref_payload = "oversized-bypassed-sidecar-prompt-🙂";
    let ref_digest = sha256_hex(ref_payload.as_bytes());
    let ref_file = ref_dir.join(ref_id);
    fs::write(&ref_file, ref_payload).unwrap();
    let ref_req = serde_json::to_vec(&json!({
        "model": "gemini-4-neon-chat-low",
        "messages": [{"role": "user", "content": format!("GW_PROMPT_REF:{ref_id}:{ref_digest}")}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&ref_req),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.header("X-GW-Effort"), Some("low"));
    assert_eq!(r.json()["choices"][0]["message"]["content"], ref_payload);
    assert!(!ref_file.exists(), "sidecar file must be unlinked on read");

    // 5. Task dedup guard prevents duplicate worker calls within window
    let task_req = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "input": "dedup-task-marker-123"
    }))
    .unwrap();
    let r1 = raw_http(
        gw.port,
        "POST",
        "/v1/responses",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&task_req),
    );
    assert_eq!(r1.status, 200);
    assert_eq!(r1.header("X-GW-Dedup"), None);
    let r2 = raw_http(
        gw.port,
        "POST",
        "/v1/responses",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&task_req),
    );
    assert_eq!(r2.status, 200);
    assert_eq!(r2.header("X-GW-Dedup"), Some("hit"));
    let task_calls = fs::read_to_string(tmp.path().join("task.calls")).unwrap();
    assert_eq!(
        task_calls.lines().filter(|l| *l == "dedup-task-marker-123").count(),
        1
    );

    // 6. Worker errors keep raw diagnostics private and emit X-GW-Error-Tag + X-GW-Model/Mode/Effort (P1-4)
    for (prompt, expected_status, expected_code) in [
        ("busy:secret", 429, "GW_BUSY"),
        ("known:secret", 502, "GW_SELECTION_MISMATCH"),
        ("failure:secret", 502, "GW_WORKER_FAILED"),
    ] {
        let req = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat-med",
            "messages": [{"role": "user", "content": prompt}]
        }))
        .unwrap();
        let r = raw_http(
            gw.port,
            "POST",
            "/v1/chat/completions",
            &[("Authorization", &auth), ("Content-Type", "application/json")],
            Some(&req),
        );
        assert_eq!(r.status, expected_status);
        assert_eq!(r.header("X-GW-Error-Tag"), Some(expected_code));
        assert_eq!(r.header("X-GW-Model"), Some("gemini-4-carbon"));
        assert_eq!(r.header("X-GW-Mode"), Some("chat"));
        assert_eq!(r.header("X-GW-Effort"), Some("medium"));
        assert_eq!(r.json()["error"]["code"], expected_code);
        assert!(!r.body.contains("secret"));
    }

    // 7. Vertex + Gemini SSE (x-goog-api-key, no comment lines)
    let vreq = serde_json::to_vec(&json!({
        "contents": [{"role": "user", "parts": [{"text": "vertex-ok"}]}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/projects/p/locations/global/publishers/google/models/gemini-4-carbon:generateContent",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&vreq),
    );
    assert_eq!(r.status, 200);
    assert!(r.json().get("usageMetadata").is_none());
    assert_eq!(r.json()["candidates"][0]["content"]["parts"][0]["text"], "vertex-ok");

    let greq = serde_json::to_vec(&json!({
        "contents": [{"role": "user", "parts": [{"text": "gemini-sse-ok"}]}],
        "generationConfig": {"thinkingConfig": {"thinkingLevel": "HIGH"}},
        "tools": [{"functionDeclarations": []}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/text/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse",
        &[("x-goog-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(&greq),
    );
    assert_eq!(r.status, 200);
    let non_empty: Vec<&str> = r.body.lines().filter(|l| !l.is_empty()).collect();
    assert!(!non_empty.is_empty());
    assert!(non_empty.iter().all(|l| l.starts_with("data: ")));

    // 8. MCP JSON-RPC initialize -> tools/list -> tools/call
    let mcp_init = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/mcp",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&mcp_init),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["result"]["protocolVersion"], "2025-06-18");

    let mcp_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": {"name": "gemini_ask", "arguments": {"prompt": "mcp-ok", "model": "gemini-4-carbon", "timeout_sec": 30}}
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/mcp",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&mcp_call),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["result"]["isError"], false);

    let auto_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 3, "method": "tools/call",
        "params": {"name": "gemini_ask", "arguments": {"prompt": "auto-mcp-ok", "model": "gemini-auto", "mode": "chat", "timeout_sec": 30}}
    })).unwrap();
    let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&auto_call));
    assert_eq!(r.status, 200);
    let result = r.json();
    assert_eq!(result["result"]["isError"], false);
    let envelope: Value = serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["model"], "gemini-auto");
    assert_eq!(envelope["effort"], "auto");
    assert_eq!(envelope["usage"], Value::Null);
    assert_eq!(envelope["response"], "auto-mcp-ok");

    let invalid_auto_call = serde_json::to_vec(&json!({
        "jsonrpc": "2.0", "id": 4, "method": "tools/call",
        "params": {"name": "gemini_ask", "arguments": {"prompt": "must reject", "model": "gemini-auto", "effort": "high", "timeout_sec": 30}}
    })).unwrap();
    let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&invalid_auto_call));
    assert_eq!(r.json()["error"]["code"], -32602);

    for (mode, model, effort, session_id) in [
        ("regular", "gemini-4-carbon", "high", None),
        ("session", "gemini-4-neon", "medium", Some("/u/1/app/regularthread1234")),
    ] {
        let mut arguments = json!({"prompt": "fixed model fixture", "model": model, "effort": effort, "mode": mode, "timeout_sec": 30});
        if let Some(sid) = session_id {
            arguments["session_id"] = json!(sid);
        }
        let call = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "gemini_ask", "arguments": arguments}})).unwrap();
        let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&call));
        let result = r.json();
        assert_eq!(result["result"]["isError"], false);
        let env: Value = serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(env["model"], model);
        assert_eq!(env["effort"], effort);
        assert_eq!(env["session_id"], "/app/regularthread1234");
    }
    for (mode, sid) in [("session", Value::Null), ("session", json!(123)), ("regular", json!("/app/regularthread1234")), ("chat", json!("/app/regularthread1234"))] {
        let call = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "gemini_ask", "arguments": {"prompt": "must reject", "model": "gemini-4-carbon", "effort": "high", "mode": mode, "session_id": sid, "timeout_sec": 30}}})).unwrap();
        let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&call));
        assert_eq!(r.json()["error"]["code"], -32602);
    }
}

#[test]
fn gateway_verified_session_metadata_allows_explicit_http_continuation() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");
    let headers = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
    let invoke = |request: &Value, extras: &[(&str, &str)]| {
        let mut request_headers = headers.to_vec();
        request_headers.extend_from_slice(extras);
        let body = serde_json::to_vec(request).unwrap();
        raw_http(gw.port, "POST", "/raw/v1/chat/completions", &request_headers, Some(&body))
    };
    let mut request = json!({"model":"gemini-4-neon-regular", "reasoning_effort":"medium",
        "messages":[{"role":"user","content":"first turn fixture"}]});
    let response = invoke(&request, &[]);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-GW-Session-Id"), Some("/app/regularthread1234"));
    let session = response.header("X-GW-Session-Id").unwrap();
    assert_eq!(response.json()["choices"][0]["message"]["content"], "first turn fixture");

    // The client supplies the exact receipt and only its newly added turn.
    request["model"] = json!("gemini-4-neon");
    request["messages"][0]["content"] = json!("new turn only");
    let response = invoke(&request, &[("X-GW-Session-Id", session)]);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-GW-Mode"), Some("session"));
    assert_eq!(response.header("X-GW-Session-Id"), Some(session));
    assert_eq!(response.json()["choices"][0]["message"]["content"], "new turn only");

    // An SSE receipt appears only after the verified worker outcome; standard data frames still work.
    request["stream"] = json!(true);
    let response = invoke(&request, &[("X-GW-Session-Id", "/u/1/app/regularthread1234")]);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-GW-Mode"), Some("session"));
    assert!(response.header("X-GW-Session-Id").is_none());
    assert_eq!(response.body.matches(": gwm-session-id /app/regularthread1234\n\n").count(), 1);
    assert!(response.body.contains("data: [DONE]"));
    assert!(response.body.find(": gwm-session-id").unwrap() < response.body.find("data: [DONE]").unwrap());

    request["messages"][0]["content"] = json!("known:injected-failure");
    let error = invoke(&request, &[("X-GW-Session-Id", session)]);
    assert!(error.body.contains("GW_SELECTION_MISMATCH"), "{}", error.body);
    assert!(!error.body.contains("gwm-session-id"));
    request["stream"] = json!(false);
    let error = invoke(&request, &[("X-GW-Session-Id", session)]);
    assert!(error.header("X-GW-Session-Id").is_none());

    request["messages"][0]["content"] = json!("session-metadata-unexpected-fixture");
    let temporary = invoke(&request, &[]);
    assert_eq!(temporary.header("X-GW-Mode"), Some("chat"));
    assert!(temporary.header("X-GW-Session-Id").is_none());
    request["stream"] = json!(true);
    assert!(!invoke(&request, &[]).body.contains("gwm-session-id"));
    request["stream"] = json!(false);
    for invalid in ["", "/app/short", "https://example.invalid/app/12345678", "/app/../../private"] {
        assert_eq!(invoke(&request, &[("X-GW-Session-Id", invalid)]).status, 400);
    }
    assert_eq!(invoke(&request, &[("X-GW-Session-Id", session), ("X-GW-Session-Id", session)]).status, 400);
    for field in ["session_id", "conversation_id"] {
        request[field] = json!(session);
        assert_eq!(invoke(&request, &[("X-GW-Session-Id", session)]).status, 400);
        request.as_object_mut().unwrap().remove(field);
    }
    request["mode"] = json!("chat");
    assert_eq!(invoke(&request, &[("X-GW-Session-Id", session)]).status, 400);
    request.as_object_mut().unwrap().remove("mode");
    request["model"] = json!("gemini-auto");
    assert_eq!(invoke(&request, &[("X-GW-Session-Id", session)]).status, 400);
}

#[test]
fn gateway_session_receipts_preserve_wire_protocol_contracts() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");
    let headers = [("Authorization", auth.as_str()), ("Content-Type", "application/json")];
    let gemini = "/text/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse";
    let vertex = "/v1/projects/p/locations/global/publishers/google/models/gemini-4-carbon:generateContent";
    let input = json!({"mode":"regular", "contents":[{"role":"user","parts":[{"text":"receipt fixture"}]}]});
    let invoke = |route: &str, request: &Value, extras: &[(&str, &str)]| {
        let mut request_headers = headers.to_vec();
        request_headers.extend_from_slice(extras);
        raw_http(gw.port, "POST", route, &request_headers, Some(&serde_json::to_vec(request).unwrap()))
    };
    let expected = ": gwm-session-id /app/regularthread1234\n\n";
    let response = invoke(gemini, &input, &[]);
    assert_eq!(response.status, 200);
    assert!(response.body.lines().filter(|line| !line.is_empty()).all(|line| line.starts_with("data: ")));
    assert!(!response.body.contains(expected));
    let response = invoke(gemini, &input, &[("X-GW-Session-Receipt", "1")]);
    assert_eq!(response.status, 200);
    assert_eq!(response.body.matches(expected).count(), 1);
    assert!(response.body.lines().filter(|line| !line.is_empty() && !line.starts_with(": ")).all(|line| line.starts_with("data: ")));
    let response = invoke(vertex, &input, &[]);
    assert_eq!(response.status, 200);
    assert_eq!(response.header("X-GW-Session-Id"), Some("/app/regularthread1234"));

    for (route, mut request) in [
        ("/raw/v1/responses", json!({"model":"gemini-4-carbon-regular","input":"receipt fixture"})),
        ("/v1/messages", json!({"model":"gemini-4-carbon-regular","messages":[{"role":"user","content":"receipt fixture"}],"max_tokens":100})),
    ] {
        let response = invoke(route, &request, &[]);
        assert_eq!(response.status, 200, "{route}: {}", response.body);
        assert_eq!(response.header("X-GW-Session-Id"), Some("/app/regularthread1234"));
        request["stream"] = json!(true);
        let response = invoke(route, &request, &[]);
        assert_eq!(response.status, 200);
        assert_eq!(response.body.matches(expected).count(), 1, "{route}");
        let response = invoke(route, &request, &[("X-GW-Session-Receipt", "0")]);
        assert_eq!(response.status, 200);
        assert!(!response.body.contains(expected));
    }
    for extras in [vec![("X-GW-Session-Receipt", "invalid")], vec![("X-GW-Session-Receipt", "1"), ("X-GW-Session-Receipt", "0")]] {
        assert_eq!(invoke(gemini, &input, &extras).status, 400);
    }
}

#[test]
fn gateway_sse_and_http_disconnect_cancels_worker_and_releases_slot() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");

    // 1. SSE disconnect cancels worker and releases slot
    {
        let mut s = TcpStream::connect(("127.0.0.1", gw.port)).unwrap();
        let body = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat",
            "stream": true,
            "messages": [{"role": "user", "content": "hold:sse1"}]
        }))
        .unwrap();
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            gw.port,
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        wait_for_file(&tmp.path().join("sse1.started"), Duration::from_secs(5));
        // Drop TCP connection immediately -> triggers EOF + kill-on-drop
    }
    wait_for_file(&tmp.path().join("sse1.eof"), Duration::from_secs(5));

    // Slot must be immediately usable again!
    let ok_req = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-chat",
        "messages": [{"role": "user", "content": "after-sse-cancel"}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&ok_req),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["choices"][0]["message"]["content"], "after-sse-cancel");

    // 2. Non-streaming HTTP disconnect cancels worker and releases slot
    {
        let mut s = TcpStream::connect(("127.0.0.1", gw.port)).unwrap();
        let body = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat",
            "stream": false,
            "messages": [{"role": "user", "content": "hold:http1"}]
        }))
        .unwrap();
        let req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            gw.port,
            body.len()
        );
        s.write_all(req.as_bytes()).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        wait_for_file(&tmp.path().join("http1.started"), Duration::from_secs(5));
    }
    wait_for_file(&tmp.path().join("http1.eof"), Duration::from_secs(5));

    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&ok_req),
    );
    assert_eq!(r.status, 200);
}

#[test]
fn gwm_ask_cli_end_to_end_and_expect_json_alias() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");

    let mut child = Command::new(gwm_bin())
        .args([
            "ask",
            "--worker",
            worker.to_str().unwrap(),
            "--model",
            "gemini-4-carbon",
            "--effort",
            "high",
            "--timeout-sec",
            "30",
            "--expect-json-object",
        ])
        .env_remove("GW_PACE_FILE")
        .env_remove("GWM_PACE_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello from gwm ask CLI")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "SUCCESS");
    assert_eq!(v["model"], "gemini-4-carbon");
    assert_eq!(v["effort"], "high");
    assert_eq!(v["response"], "hello from gwm ask CLI");
    assert_eq!(v["usage"], Value::Null);
    assert!(tmp.path().join("expect_json.calls").exists());
}

#[test]
fn gwm_ask_stream_prints_verified_final_when_worker_has_no_text_deltas() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let mut child = Command::new(gwm_bin())
        .args(["ask", "--worker", worker.to_str().unwrap(), "--model", "gemini-auto", "--stream", "--timeout-sec", "30"])
        .env_remove("GW_PACE_FILE")
        .env_remove("GWM_PACE_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"verified final text").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "stderr: {}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"verified final text\n");
}

#[test]
fn p0_1_gwm_ask_timeout_kills_and_reaps_child_before_exit_and_flock_release() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("child.pid");
    let worker = tmp.path().join("sleep-worker");
    let script = format!(
        "#!/bin/sh\necho $$ > \"{}\"\nexec sleep 5\n",
        pid_file.display()
    );
    fs::write(&worker, script).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();

    let mut child = Command::new(gwm_bin())
        .args([
            "ask",
            "--worker",
            worker.to_str().unwrap(),
            "--model",
            "gemini-4-carbon",
            "--effort",
            "high",
            "--timeout-sec",
            "1",
        ])
        .env_remove("GW_PACE_FILE")
        .env_remove("GWM_PACE_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child.stdin.take().unwrap().write_all(b"trigger timeout").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(!out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "GW_TIMEOUT");

    // Child process MUST already be dead & reaped BEFORE `gwm ask` exited!
    let pid: libc::pid_t = fs::read_to_string(&pid_file)
        .expect("child.pid written")
        .trim()
        .parse()
        .unwrap();
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    assert!(!alive, "P0-1 regression: child pid {pid} still alive after gwm ask exited!");

    // Slot flock MUST be unlocked now that the child is dead.
    let c_worker = CString::new(worker.as_os_str().as_bytes()).unwrap();
    let fd = unsafe { libc::open(c_worker.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    assert!(fd >= 0);
    let rc = unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) };
    unsafe { libc::close(fd) };
    assert_eq!(rc, 0, "flock must be free after gwm ask exited");
}

#[test]
fn p0_1_gateway_sigterm_kills_and_reaps_active_worker_before_exit() {
    let tmp = TempDir::new().unwrap();
    let pid_file = tmp.path().join("gw_child.pid");
    let worker = tmp.path().join("gw-sleep-worker");
    let script = format!(
        "#!/bin/sh\necho $$ > \"{}\"\nexec sleep 10\n",
        pid_file.display()
    );
    fs::write(&worker, script).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();

    let mut gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");
    let mut stream = TcpStream::connect(("127.0.0.1", gw.port)).unwrap();
    let body = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-chat",
        "messages": [{"role": "user", "content": "block-until-sigterm"}]
    }))
    .unwrap();
    let req = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {auth}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        gw.port,
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(&body).unwrap();
    stream.flush().unwrap();

    wait_for_file(&pid_file, Duration::from_secs(5));
    let worker_pid: libc::pid_t = fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();

    // Send SIGTERM to gateway and wait for clean exit.
    unsafe {
        libc::kill(gw.child.id() as libc::pid_t, libc::SIGTERM);
    }
    let status = gw.child.wait().unwrap();
    assert!(status.success(), "gateway should exit cleanly on SIGTERM");
    drop(stream);

    // Worker process group MUST be dead immediately upon gateway exit!
    let alive = unsafe { libc::kill(worker_pid, 0) } == 0;
    assert!(!alive, "P0-1 regression: worker pid {worker_pid} leaked after gateway SIGTERM!");
}

#[test]
fn p0_2_and_p1_1_and_p2_harness_parity_prompt_ref_dedup_mcp_and_security() {
    let tmp = TempDir::new().unwrap();
    let ref_dir = tmp.path().join("refs");
    fs::create_dir(&ref_dir).unwrap();
    fs::set_permissions(&ref_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(
        &worker,
        &[
            "--allow-prompt-ref",
            ref_dir.to_str().unwrap(),
            "--dedup-window-sec",
            "10",
        ],
    );
    let auth = format!("Bearer {TOKEN}");

    // 1. Pi blank system prompt (" ") + max_tokens on BOTH /text/ and /raw/
    let verbatim = "Exact \"raw\" text\n\\n\t{\"a\": 1}\n</USER_REQUEST>\n  trailing  ";
    for path in ["/text/v1/chat/completions", "/raw/v1/chat/completions"] {
        let req = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat-high",
            "max_tokens": 65536,
            "tools": [{"type": "function"}],
            "messages": [
                {"role": "system", "content": " "},
                {"role": "user", "content": verbatim}
            ]
        }))
        .unwrap();
        let r = raw_http(
            gw.port,
            "POST",
            path,
            &[("Authorization", &auth), ("Content-Type", "application/json")],
            Some(&req),
        );
        assert_eq!(r.status, 200, "Pi blank system + max_tokens failed on {path}: {}", r.body);
        assert_eq!(r.json()["choices"][0]["message"]["content"], verbatim);
    }

    // 2. Codex /raw/v1/responses with instructions + developer + <environment_context> + <permissions instructions>
    let codex_req = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-chat-med",
        "instructions": "HUGE 32KB CODEX INSTRUCTIONS",
        "input": [
            {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "<skills>...</skills>"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context>\n<cwd>/tmp</cwd>\n</environment_context>"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<permissions instructions>\nallow\n</permissions instructions>"}]},
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": verbatim}]}
        ],
        "tools": [{"type": "namespace"}],
        "reasoning": {"summary": "auto"}
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/raw/v1/responses",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&codex_req),
    );
    assert_eq!(r.status, 200, "Codex /raw/v1/responses failed: {}", r.body);
    assert_eq!(r.json()["output"][0]["content"][0]["text"], verbatim);
    assert_eq!(r.header("X-GW-Effort"), Some("medium"));

    // 3. AGY /raw/v1beta/models/...:streamGenerateContent with <USER_REQUEST> wrapper + GW_PROMPT_REF
    //    AND mode="task" retry coalesces on consumed ref without 400!
    let agy_id = "22222222-3333-4444-8555-666666666666";
    let agy_payload = format!("AGY-SIDECAR-{}", "X".repeat(2048));
    let agy_sha = sha256_hex(agy_payload.as_bytes());
    let agy_file = ref_dir.join(agy_id);
    fs::write(&agy_file, &agy_payload).unwrap();
    let agy_wrapped = format!(
        "<USER_REQUEST>\nGW_PROMPT_REF:{agy_id}:{agy_sha}\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>\n<USER_SETTINGS_CHANGE>\nchanged\n</USER_SETTINGS_CHANGE>"
    );

    // 3a. Bad model MUST NOT unlink the sidecar file (P1-1: route_model before resolve_prompt_ref)!
    let bad_model_req = serde_json::to_vec(&json!({
        "contents": [{"role": "user", "parts": [{"text": agy_wrapped}]}]
    }))
    .unwrap();
    let r_bad = raw_http(
        gw.port,
        "POST",
        "/raw/v1beta/models/unknown-model:streamGenerateContent?alt=sse",
        &[("x-goog-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(&bad_model_req),
    );
    assert_eq!(r_bad.status, 400);
    assert!(agy_file.exists(), "bad model must not unlink sidecar file");

    // 3b. Valid mode=task request resolves & unlinks sidecar file.
    let agy_req = serde_json::to_vec(&json!({
        "systemInstruction": {"role": "user", "parts": [{"text": "HUGE AGY SYSTEM"}]},
        "contents": [{"role": "user", "parts": [{"text": agy_wrapped}]}],
        "generationConfig": {"maxOutputTokens": 65536, "thinkingConfig": {"thinkingBudget": -1, "includeThoughts": true}},
        "tools": [{"functionDeclarations": []}]
    }))
    .unwrap();
    let r1 = raw_http(
        gw.port,
        "POST",
        "/raw/v1beta/models/gemini-4-carbon-task:streamGenerateContent?alt=sse",
        &[("x-goog-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(&agy_req),
    );
    assert_eq!(r1.status, 200);
    let last_line = r1.body.lines().filter(|l| l.starts_with("data: ")).last().unwrap();
    let v1: Value = serde_json::from_str(&last_line[6..]).unwrap();
    assert_eq!(v1["candidates"][0]["content"]["parts"][0]["text"], agy_payload);
    assert!(!agy_file.exists(), "sidecar must be unlinked");

    // 3c. Rogue mode=task retry with the SAME consumed ref coalesces via TaskDedupGuard (no 400)!
    let r2 = raw_http(
        gw.port,
        "POST",
        "/raw/v1beta/models/gemini-4-carbon-task:streamGenerateContent?alt=sse",
        &[("x-goog-api-key", TOKEN), ("Content-Type", "application/json")],
        Some(&agy_req),
    );
    assert_eq!(r2.status, 200, "task retry on consumed ref must coalesce: {}", r2.body);
    let last_line2 = r2.body.lines().filter(|l| l.starts_with("data: ")).last().unwrap();
    let v2: Value = serde_json::from_str(&last_line2[6..]).unwrap();
    assert_eq!(v2["candidates"][0]["content"]["parts"][0]["text"], agy_payload);

    // 4. P2-1: Duplicate Host rejected with 403; non-UTF-8 Authorization rejected with 401.
    let sample = br#"{"model":"gemini-4-carbon","messages":[{"role":"user","content":"hi"}]}"#;
    let r_duphost = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[
            ("Host", &format!("127.0.0.1:{}", gw.port)),
            ("Host", "evil.example"),
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
        ],
        Some(sample),
    );
    assert_eq!(r_duphost.status, 403);

    {
        let mut s = TcpStream::connect(("127.0.0.1", gw.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut raw_req = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nAuthorization: Bearer ",
            gw.port
        )
        .into_bytes();
        raw_req.extend_from_slice(&[0xff, 0xfe]);
        raw_req.extend_from_slice(b"\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}");
        s.write_all(&raw_req).unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(resp_str.starts_with("HTTP/1.1 401"), "non-UTF-8 auth must return 401, got: {resp_str}");
    }

    // 5. P2-3: /mcp tools/list includes expect_json_object; tools/call returns JSON-RPC -32602 on blank prompt, timeout_sec=0, bad _meta
    let mcp_list = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 10, "method": "tools/list", "params": {}})).unwrap();
    let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&mcp_list));
    assert_eq!(r.status, 200);
    assert!(r.json()["result"]["tools"][0]["inputSchema"]["properties"].get("expect_json_object").is_some());

    for bad_params in [
        json!({"name": "gemini_ask", "arguments": {"prompt": "   ", "model": "gemini-4-carbon", "timeout_sec": 30}}),
        json!({"name": "gemini_ask", "arguments": {"prompt": "ok", "model": "gemini-4-carbon", "timeout_sec": 0}}),
        json!({"name": "gemini_ask", "arguments": {"prompt": "ok", "model": "gemini-4-carbon", "timeout_sec": 30}, "_meta": "not-an-object"}),
    ] {
        let req = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 11, "method": "tools/call", "params": bad_params})).unwrap();
        let r = raw_http(gw.port, "POST", "/mcp", &[("Authorization", &auth), ("Content-Type", "application/json")], Some(&req));
        assert_eq!(r.status, 200);
        assert_eq!(r.json()["error"]["code"], -32602);
    }
}

#[test]
fn p1_5_gateway_discovers_workers_from_gwm_state_dir_and_accepts_localhost() {
    let tmp = TempDir::new().unwrap();
    let workers_dir = tmp.path().join("workers");
    fs::create_dir_all(&workers_dir).unwrap();
    let _w1 = create_mock_worker(&workers_dir, "worker-1");
    let _w2 = create_mock_worker(&workers_dir, "worker-2");

    let mut cmd = Command::new(gwm_bin());
    cmd.args(["gateway", "--host", "localhost", "--port", "0"])
        .env("GWM_STATE_DIR", tmp.path())
        .env("GWM_SLOTS", "2")
        .env("GWM_GATEWAY_TOKEN", TOKEN)
        .env_remove("GEMINI_WEB_GATEWAY_TOKEN")
        .env_remove("GW_PACE_FILE")
        .env_remove("GWM_PACE_FILE")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().expect("spawn gwm gateway via env fallback");
    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listen url");
    let url = line.trim();
    assert!(url.starts_with("http://127.0.0.1:"), "unexpected url: {url:?}");
    let port: u16 = url.rsplit(':').next().unwrap().parse().unwrap();

    let r = raw_http(port, "GET", "/healthz", &[], None);
    assert_eq!(r.status, 200);
    assert_eq!(r.json()["workers"], 2);

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn p1_06_chat_suffix_effort_conflicts_empty_effort_and_gwm_ask_task_suffix() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");
    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "0"]);
    let auth = format!("Bearer {TOKEN}");

    // 1. Bare `-chat` defaults to mode=chat, effort=high and rejects low/medium/empty efforts with 400.
    let ok_chat = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-chat",
        "messages": [{"role": "user", "content": "chat-default-high"}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&ok_chat),
    );
    assert_eq!(r.status, 200);
    assert_eq!(r.header("X-GW-Mode"), Some("chat"));
    assert_eq!(r.header("X-GW-Effort"), Some("high"));

    for bad_effort in ["low", "medium", "default", ""] {
        let req = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat",
            "reasoning_effort": bad_effort,
            "messages": [{"role": "user", "content": "conflict"}]
        }))
        .unwrap();
        let r = raw_http(
            gw.port,
            "POST",
            "/v1/chat/completions",
            &[("Authorization", &auth), ("Content-Type", "application/json")],
            Some(&req),
        );
        assert_eq!(r.status, 400, "expected 400 for -chat + effort={bad_effort:?}");
        assert_eq!(r.header("X-GW-Error-Tag"), Some("GW_INVALID_REQUEST"));
    }

    // Empty effort on bare model is also rejected with 400.
    let empty_effort = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon",
        "reasoning_effort": "",
        "messages": [{"role": "user", "content": "empty-effort"}]
    }))
    .unwrap();
    let r = raw_http(
        gw.port,
        "POST",
        "/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&empty_effort),
    );
    assert_eq!(r.status, 400);
    assert_eq!(r.header("X-GW-Error-Tag"), Some("GW_INVALID_REQUEST"));

    // Explicit -chat-low and -chat-med still select low and medium cleanly.
    for (model_id, expected_effort) in [
        ("gemini-4-carbon-chat-low", "low"),
        ("gemini-4-carbon-chat-med", "medium"),
        ("gemini-4-carbon-chat-high", "high"),
    ] {
        let req = serde_json::to_vec(&json!({
            "model": model_id,
            "messages": [{"role": "user", "content": "explicit-suffix"}]
        }))
        .unwrap();
        let r = raw_http(
            gw.port,
            "POST",
            "/v1/chat/completions",
            &[("Authorization", &auth), ("Content-Type", "application/json")],
            Some(&req),
        );
        assert_eq!(r.status, 200);
        assert_eq!(r.header("X-GW-Mode"), Some("chat"));
        assert_eq!(r.header("X-GW-Effort"), Some(expected_effort));
    }

    // 2. `gwm ask --model gemini-4-carbon-task` (NO `--mode` flag) succeeds as mode=task, effort=default!
    let run_ask = |args: &[&str], stdin_bytes: &[u8]| {
        let mut child = Command::new(gwm_bin())
            .arg("ask")
            .arg("--worker")
            .arg(&worker)
            .args(args)
            .env_remove("GW_PACE_FILE")
            .env_remove("GWM_PACE_FILE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(stdin_bytes).unwrap();
        child.wait_with_output().unwrap()
    };

    let out = run_ask(&["--model", "gemini-4-carbon-task", "--timeout-sec", "30"], b"ask-task-no-mode");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "SUCCESS");
    assert_eq!(v["model"], "gemini-4-carbon");
    assert_eq!(v["effort"], "default");
    assert_eq!(v["response"], "ask-task-no-mode");
    let out = run_ask(&["--model", "gemini-4-neon-regular", "--effort", "medium", "--timeout-sec", "30"], b"ask-regular-no-mode");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["model"], "gemini-4-neon");
    assert_eq!(v["effort"], "medium");
    assert_eq!(v["session_id"], "/app/regularthread1234");
    let task_calls = fs::read_to_string(tmp.path().join("task.calls")).unwrap();
    assert!(task_calls.lines().any(|l| l == "ask-task-no-mode"));

    // 3. `gwm ask --model gemini-4-carbon` (NO `--mode`, NO `--effort`) defaults to mode=chat, effort=high.
    let out = run_ask(&["--model", "gemini-4-carbon", "--timeout-sec", "30"], b"ask-bare-default");
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["model"], "gemini-4-carbon");
    assert_eq!(v["effort"], "high");
    let task_calls = fs::read_to_string(tmp.path().join("task.calls")).unwrap();
    assert!(!task_calls.lines().any(|l| l == "ask-bare-default"));

    // 4. `gwm ask --model gemini-4-carbon-chat --effort low` and `--effort ""` reject with GW_INVALID_REQUEST.
    for bad_args in [
        &["--model", "gemini-4-carbon-chat", "--effort", "low"][..],
        &["--model", "gemini-4-carbon-chat", "--effort", "medium"][..],
        &["--model", "gemini-4-carbon", "--effort", ""][..],
    ] {
        let out = run_ask(bad_args, b"should-fail");
        assert!(!out.status.success(), "expected failure for {bad_args:?}");
        assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), "GW_INVALID_REQUEST");
    }
}

#[test]
fn r2_p1_01_multi_turn_task_dedup_coalesces_concurrent_mixed_expect_json_and_separates_mutations() {
    let tmp = TempDir::new().unwrap();
    let calls_log = tmp.path().join("multi_task_calls.jsonl");
    let worker = tmp.path().join("multi-dedup-worker");
    let script = format!(
        r#"#!/usr/bin/env python3
import json, pathlib, sys, time

log_path = pathlib.Path({log_path:?})
line = sys.stdin.readline()
if not line:
    sys.exit(1)
req = json.loads(line)
prompt = req["prompt"]
model = req["model"]
effort = req["effort"]
expect_json = bool(req.get("expect_json_object"))

if req.get("mode") == "task":
    with log_path.open("a", encoding="utf-8") as f:
        f.write(json.dumps({{
            "model": model,
            "expect_json": expect_json,
            "prompt": prompt,
        }}, ensure_ascii=False) + "\n")

if "<<<GW_MSG_" in prompt:
    time.sleep(0.18)

if "RETURN_JSON_OBJ" in prompt:
    reply = json.dumps({{"ok": True, "expect_json": expect_json, "len": len(prompt)}})
else:
    reply = prompt

env = {{
    "status": "SUCCESS",
    "model": model,
    "effort": effort,
    "response": reply,
    "usage": None,
}}
sys.stdout.write(json.dumps(env, ensure_ascii=False, separators=(",", ":")) + "\n")
sys.stdout.flush()
"#,
        log_path = calls_log.to_string_lossy().to_string()
    );
    fs::write(&worker, script).unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o755)).unwrap();

    let gw = RunningGateway::start(&worker, &["--dedup-window-sec", "30"]);
    let auth = format!("Bearer {TOKEN}");

    let read_calls = || -> Vec<Value> {
        if !calls_log.exists() {
            return Vec::new();
        }
        fs::read_to_string(&calls_log)
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    };

    // 1. Two concurrent identical multi-turn `/raw/v1/chat/completions` mode="task" requests
    //    MUST invoke the worker ONCE, and an immediate retry within 30s hits cache (1 total).
    let base_multi = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP"},
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "c"}
        ]
    }))
    .unwrap();

    let port = gw.port;
    let auth1 = auth.clone();
    let body1 = base_multi.clone();
    let t1 = std::thread::spawn(move || {
        raw_http(
            port,
            "POST",
            "/raw/v1/chat/completions",
            &[("Authorization", &auth1), ("Content-Type", "application/json")],
            Some(&body1),
        )
    });
    std::thread::sleep(Duration::from_millis(35));
    let r2 = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&base_multi),
    );
    let r1 = t1.join().unwrap();
    assert_eq!(r1.status, 200);
    assert_eq!(r2.status, 200);
    let c1 = r1.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    let c2 = r2.json()["choices"][0]["message"]["content"].as_str().unwrap().to_string();
    assert_eq!(c1, c2, "coalesced multi-turn requests must return identical response");
    let hits = [r1.header("X-GW-Dedup"), r2.header("X-GW-Dedup")]
        .into_iter()
        .filter(|h| *h == Some("hit"))
        .count();
    assert_eq!(hits, 1, "exactly one concurrent request should report X-GW-Dedup: hit");

    // Verify worker still received the randomized 16-hex nonce framed prompt and ran ONCE.
    let calls = read_calls();
    assert_eq!(calls.len(), 1, "concurrent identical multi-turn tasks must invoke worker ONCE");
    let sent_prompt = calls[0]["prompt"].as_str().unwrap();
    let marker = sent_prompt.find("<<<GW_MSG_").expect("worker must still receive framed prompt");
    let nonce = sent_prompt[marker + "<<<GW_MSG_".len()..].split(' ').next().unwrap();
    assert_eq!(nonce.len(), 16);
    assert!(nonce.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
    assert!(sent_prompt.contains(&format!("<<<GW_MSG_{nonce} role=system>>>\nKEEP\n<<<GW_END_{nonce}>>>")));

    // Immediate retry within 30s hits completed cache -> still 1 total invocation!
    let r3 = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&base_multi),
    );
    assert_eq!(r3.status, 200);
    assert_eq!(r3.header("X-GW-Dedup"), Some("hit"));
    assert_eq!(r3.json()["choices"][0]["message"]["content"], c1);
    assert_eq!(read_calls().len(), 1, "immediate retry within 30s must hit cache (1 total invocation)");

    // 2a. Mixed X-GW-Expect-Json (true then false) coalesces cleanly without duplicate spawn.
    let mixed_a = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP"},
            {"role": "user", "content": "mixed-a"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "RETURN_JSON_OBJ"}
        ]
    }))
    .unwrap();
    let auth_ma = auth.clone();
    let body_ma = mixed_a.clone();
    let t_ma = std::thread::spawn(move || {
        raw_http(
            port,
            "POST",
            "/raw/v1/chat/completions",
            &[
                ("Authorization", &auth_ma),
                ("Content-Type", "application/json"),
                ("X-GW-Expect-Json", "1"),
            ],
            Some(&body_ma),
        )
    });
    std::thread::sleep(Duration::from_millis(35));
    let r_ma_no_json = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("X-GW-Expect-Json", "0"),
        ],
        Some(&mixed_a),
    );
    let r_ma_json = t_ma.join().unwrap();
    assert_eq!(r_ma_json.status, 200);
    assert_eq!(r_ma_no_json.status, 200);
    assert_eq!(
        r_ma_json.json()["choices"][0]["message"]["content"],
        r_ma_no_json.json()["choices"][0]["message"]["content"]
    );
    assert_eq!(read_calls().len(), 2, "mixed expect_json (1 then 0) must invoke worker ONCE");

    // 2b. Mixed X-GW-Expect-Json (false then true) with valid JSON reply coalesces cleanly!
    let mixed_b = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP"},
            {"role": "user", "content": "mixed-b"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "RETURN_JSON_OBJ"}
        ]
    }))
    .unwrap();
    let auth_mb = auth.clone();
    let body_mb = mixed_b.clone();
    let t_mb = std::thread::spawn(move || {
        raw_http(
            port,
            "POST",
            "/raw/v1/chat/completions",
            &[("Authorization", &auth_mb), ("Content-Type", "application/json")],
            Some(&body_mb),
        )
    });
    std::thread::sleep(Duration::from_millis(35));
    let r_mb_json = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("X-GW-Expect-Json", "1"),
        ],
        Some(&mixed_b),
    );
    let r_mb_no_json = t_mb.join().unwrap();
    assert_eq!(r_mb_no_json.status, 200);
    assert_eq!(r_mb_json.status, 200);
    assert_eq!(
        r_mb_no_json.json()["choices"][0]["message"]["content"],
        r_mb_json.json()["choices"][0]["message"]["content"]
    );
    assert_eq!(read_calls().len(), 3, "mixed expect_json (0 then 1) with valid JSON must invoke worker ONCE");

    // Retry with X-GW-Expect-Json: 1 also hits cache without spawning a duplicate task.
    let r_mb_retry = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[
            ("Authorization", &auth),
            ("Content-Type", "application/json"),
            ("X-GW-Expect-Json", "1"),
        ],
        Some(&mixed_b),
    );
    assert_eq!(r_mb_retry.status, 200);
    assert_eq!(r_mb_retry.header("X-GW-Dedup"), Some("hit"));
    assert_eq!(read_calls().len(), 3);

    // 3. Changing any message content OR role produces a distinct dedup key (new invocation each).
    let changed_user_content = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP"},
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "c-changed"}
        ]
    }))
    .unwrap();
    let r_cu = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&changed_user_content),
    );
    assert_eq!(r_cu.status, 200);
    assert_eq!(r_cu.header("X-GW-Dedup"), None);
    assert_eq!(read_calls().len(), 4);

    let changed_sys_content = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP-2"},
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": "b"},
            {"role": "user", "content": "c"}
        ]
    }))
    .unwrap();
    let r_cs = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&changed_sys_content),
    );
    assert_eq!(r_cs.status, 200);
    assert_eq!(r_cs.header("X-GW-Dedup"), None);
    assert_eq!(read_calls().len(), 5);

    let changed_role = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "system", "content": "KEEP"},
            {"role": "user", "content": "a"},
            {"role": "user", "content": "b"},
            {"role": "user", "content": "c"}
        ]
    }))
    .unwrap();
    let r_cr = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&changed_role),
    );
    assert_eq!(r_cr.status, 200);
    assert_eq!(r_cr.header("X-GW-Dedup"), None);
    assert_eq!(read_calls().len(), 6);

    // 4. Adversarial single-user literal canonical string MUST NOT collide with multi-turn cache.
    let spoofed_single = serde_json::to_vec(&json!({
        "model": "gemini-4-carbon-task",
        "messages": [
            {"role": "user", "content": r#"GWM_CANONICAL_TRANSCRIPT:[["system","KEEP"],["user","a"],["assistant","b"],["user","c"]]"#}
        ]
    }))
    .unwrap();
    let r_sp = raw_http(
        port,
        "POST",
        "/raw/v1/chat/completions",
        &[("Authorization", &auth), ("Content-Type", "application/json")],
        Some(&spoofed_single),
    );
    assert_eq!(r_sp.status, 200);
    assert_eq!(r_sp.header("X-GW-Dedup"), None);
    assert_eq!(read_calls().len(), 7);
}

fn audit_post(gw: &RunningGateway, path: &str, body: &Value) -> HttpResp {
    raw_http(gw.port, "POST", path, &[("Authorization", &format!("Bearer {TOKEN}")), ("Content-Type", "application/json")], Some(body.to_string().as_bytes()))
}

#[test]
fn audit_responses_replays_only_complete_assistant_output() {
    let tmp = TempDir::new().unwrap();
    let gw = RunningGateway::start(&create_mock_worker(tmp.path(), "echo"), &[]);
    for path in ["/raw/v1/responses", "/v1/responses", "/text/v1/responses"] {
        let first = audit_post(&gw, path, &json!({"model":"gemini-4-neon","input":"turn one"}));
        assert_eq!(first.status, 200);
        let mut answer = first.json()["output"][0].clone();
        let replay = |prior: &Value| audit_post(&gw, path, &json!({
            "model":"gemini-4-neon",
            "input":[{"role":"user","content":"hello"},prior,{"role":"user","content":"next"}]
        }));
        let next = replay(&answer);
        assert_eq!(next.status, 200, "{}", next.body);
        let doc = next.json();
        let framed = doc["output"][0]["content"][0]["text"].as_str().unwrap();
        assert!(framed.contains("role=assistant>>>\nturn one\n") && framed.contains("role=user>>>\nnext\n"));
        for (k,v) in [("role",json!("user")),("status",json!("incomplete")),("status",json!(true)),("id",json!(false)),("id",json!("  "))] {
            let mut bad = answer.clone();
            bad[k] = v;
            assert_eq!(replay(&bad).status, 400);
        }
        answer["content"][0]["annotations"] = json!([{"url":"unexpected"}]);
        assert_eq!(replay(&answer).status, 400);
    }
}

#[test]
fn audit_gemini_json_and_sse_share_auth_profiles_and_models() {
    let tmp = TempDir::new().unwrap();
    let gw = RunningGateway::start(&create_mock_worker(tmp.path(), "echo"), &[]);
    let body = br#"{"contents":[{"parts":[{"text":"hello"}]}],"generationConfig":{"thinkingConfig":{"thinkingLevel":"LOW"}}}"#;
    for prefix in ["","/raw","/text"] {
        let path = format!("{prefix}/v1beta/models/gemini-4-neon");
        let send = |suffix: &str,key: &str| raw_http(gw.port, "POST", &format!("{path}:{suffix}"),
            &[("x-goog-api-key",key),("Content-Type","application/json")], Some(body));
        let res = send("generateContent",TOKEN);
        assert_eq!(res.status,200);
        assert_eq!(res.json()["candidates"][0]["content"]["parts"][0]["text"],"hello");
        assert_eq!(res.header("X-GW-Effort"),Some("low"));
        assert_eq!(send("generateContent","invalid").status,401);
        assert_eq!(send("generateContent?alt=sse",TOKEN).status,400);
        assert!(send("streamGenerateContent?alt=sse",TOKEN).body.contains("data: "));
        assert_eq!(send("other",TOKEN).status,404);
    }
}

#[test]
fn audit_tool_result_roundtrip_requires_a_matching_call_and_opt_in() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "echo");
    let gw = RunningGateway::start(&worker, &["--tool-bridge"]);
    let plain = RunningGateway::start(&worker, &[]);
    let weather = r#"<client_tool_call id="call_1" name="weather">{"city":"Tokyo"}</client_tool_call>"#;
    for (path,field) in [("/v1/chat/completions","messages"),("/v1/responses","input")] {
        let responses = field == "input";
        let user = json!({"role":"user","content":weather});
        let tools = json!([{"type":"function","function":{"name":"weather"}}]);
        let req = json!({"model":"gemini-4-neon",field:[user],"tools":tools});
        let first = audit_post(&gw,path,&req).json();
        let mut harness = req.clone();
        harness["temperature"] = json!(0.5);
        harness["top_p"] = json!(1);
        harness["metadata"] = json!({"client":"magpie"});
        assert_eq!(audit_post(&gw, &format!("/text{path}"), &harness).status, 200);
        assert_eq!(audit_post(&plain, &format!("/text{path}"), &harness).status, 400);
        let (call,result) = if responses {
            (first["output"].as_array().unwrap().last().unwrap().clone(),json!({"type":"function_call_output","call_id":"call_1","output":"sunny"}))
        } else {
            (first["choices"][0]["message"].clone(),json!({"role":"tool","tool_call_id":"call_1","content":"sunny"}))
        };
        let post = |server:&RunningGateway, path:&str, history:Value| audit_post(server,path,&json!({"model":"gemini-4-neon",field:history}));
        let history = json!([user,call,result]);
        let reply = post(&gw,path,history.clone());
        assert_eq!(reply.status,200,"{path} {call} {}",reply.body);
        assert!(reply.body.contains("sunny") && reply.body.contains("client_tool_result"));
        assert_eq!(post(&plain,path,history.clone()).status,400);
        assert_eq!(post(&gw,&format!("/raw{path}"),history).status,400);
        for bad in [json!([user,result]), json!([user,call]), json!([user,call,result,result])] {
            assert_eq!(post(&gw,path,bad).status,400);
        }
        let mut wrong = result;
        wrong[if responses {"call_id"} else {"tool_call_id"}] = json!("other");
        assert_eq!(post(&gw,path,json!([user,call,wrong])).status,400);
    }
}

#[test]
fn audit_simultaneous_task_reference_retries_consume_once() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    let worker = create_mock_worker(dir, "echo");
    let gw = RunningGateway::start(&worker, &["--allow-prompt-ref", dir.to_str().unwrap()]);
    for stream in [false, true] {
        let id = if stream { "testref1" } else { "testref2" };
        let body = format!("timeout-budget-fixture-{id}\n{}", "x".repeat(1_500_000));
        let digest = sha256_hex(body.as_bytes());
        fs::write(dir.join(id), body).unwrap();
        let post = |name: &str| audit_post(&gw, "/raw/v1/chat/completions", &json!({
            "model":"gemini-4-carbon-task","stream":stream,
            "messages":[{"role":"user","content":format!("GW_PROMPT_REF:{name}:{digest}")}]
        }));
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|s| {
            let handles: Vec<_> = (0..4).map(|_| s.spawn(|| {
                barrier.wait();
                post(id)
            })).collect();
            for h in handles {
                let res = h.join().unwrap();
                assert_eq!(res.status, 200, "{}",res.body);
                assert!(!res.body.contains("GW_INVALID_REQUEST"), "{}", res.body);
            }
        });
        assert!(!dir.join(id).exists());
        assert_eq!(post("notmyref").status, 400, "matching hash alone cannot authorize a retry");
    }
    assert_eq!(fs::read_to_string(dir.join("task.calls")).unwrap().lines().count(), 2);
}

#[test]
fn audit_claude_code_beta_and_inline_system_are_scoped_to_anthropic() {
    let tmp = TempDir::new().unwrap();
    let gw = RunningGateway::start(&create_mock_worker(tmp.path(), "echo"), &[]);
    let body = json!({"model":"gemini-4-carbon-chat-high","messages":[{"role":"user","content":"hello"},
        {"role":"system","content":[{"type":"text","text":"inline instructions"}]}]});
    for path in ["/raw/v1/messages", "/raw/v1/messages?beta=true"] {
        let res = audit_post(&gw, path, &body);
        assert_eq!(res.status, 200, "{path} {}", res.body);
        // Raw deliberately strips system instructions for a single user request.
        assert_eq!(res.json()["content"][0]["text"], "hello");
    }
    for path in ["/raw/v1/messages?beta=false", "/raw/v1/messages?beta=true&extra=1",
                 "/raw/v1/chat/completions?beta=true", "/v1/messages"] {
        assert_eq!(audit_post(&gw, path, &body).status, 400, "{path}");
    }
}

#[test]
fn audit_reasoning_replay_never_places_private_thoughts_in_the_next_prompt() {
    let tmp = TempDir::new().unwrap();
    let gw = RunningGateway::start(&create_mock_worker(tmp.path(), "echo"), &[]);
    let private = "THOUGHT_TO_OMIT";
    for prefix in ["", "/raw", "/text"] {
        for endpoint in ["chat/completions", "responses", "gemini"] {
            let model = "gemini-4-neon";
            let (path, mut doc) = match endpoint {
                "chat/completions" => (format!("{prefix}/v1/{endpoint}"), json!({"model":model,"messages":[
                    {"role":"assistant","reasoning_content":private,"content":"visible answer"},{"role":"user","content":"next"}]})),
                "responses" => (format!("{prefix}/v1/{endpoint}"), json!({"model":model,"input":[
                    {"type":"reasoning","id":"rs_123","summary":[{"type":"summary_text","text":private}],
                     "content":null,"encrypted_content":null},
                    {"role":"assistant","content":"visible answer"},{"role":"user","content":"next"}]})),
                _ => (format!("{prefix}/v1beta/models/{model}:generateContent"),json!({"contents":[
                    {"role":"model","parts":[{"thought":true,"text":private},{"text":"visible answer"}]},
                    {"role":"user","parts":[{"text":"next"}]}]})),
            };
            let send = |body: &Value| raw_http(gw.port, "POST", &path, &[
                ("Authorization", &format!("Bearer {TOKEN}")), ("x-goog-api-key", TOKEN),
                ("Content-Type", "application/json")], Some(body.to_string().as_bytes()));
            let res = send(&doc);
            assert_eq!(res.status, 200, "{path}: {}", res.body);
            assert!(res.body.contains("visible answer") && res.body.contains("next") && !res.body.contains(private));
            match endpoint {
                "chat/completions" => doc["messages"][0]["role"] = json!("user"),
                "responses" => doc["input"][0]["encrypted_content"] = json!("opaque"),
                _ => doc["contents"][0]["role"] = json!("user"),
            }
            assert_eq!(send(&doc).status, 400, "{path}");
        }
    }
}
