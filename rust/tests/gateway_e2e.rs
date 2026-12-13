//! End-to-end HTTP gateway & CLI (`agm ask`) integration tests using synthetic workers.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tempfile::TempDir;

use agm::protocol::sha256_hex;

const TOKEN: &str = "synthetic-e2e-bearer-token-32chars-0001";

fn agm_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_agm"))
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
if "GEMINI_WEB_GATEWAY_TOKEN" in os.environ:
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
        let mut cmd = Command::new(agm_bin());
        cmd.arg("gateway")
            .arg("--worker")
            .arg(worker)
            .arg("--port")
            .arg("0")
            .args(extra_args)
            .env("GEMINI_WEB_GATEWAY_TOKEN", TOKEN)
            .env_remove("GW_PACE_FILE")
            .env_remove("AGM_PACE_FILE")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("spawn agm gateway");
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
    stream.write_all(req.as_bytes()).unwrap();
    if let Some(b) = body {
        stream.write_all(b).unwrap();
    }
    stream.flush().unwrap();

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

    let r = raw_http(gw.port, "GET", "/v1/models", &[("Authorization", &auth)], None);
    assert_eq!(r.status, 200);
    let ids: Vec<String> = r.json()["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&"gemini-4-carbon-task".to_string()));
    assert!(ids.contains(&"gemini-4-carbon-chat-med".to_string()));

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

    // 6. Worker errors keep raw diagnostics private and emit X-GW-Error-Tag
    for (prompt, expected_status, expected_code) in [
        ("busy:secret", 429, "GW_BUSY"),
        ("known:secret", 502, "GW_SELECTION_MISMATCH"),
        ("failure:secret", 502, "GW_WORKER_FAILED"),
    ] {
        let req = serde_json::to_vec(&json!({
            "model": "gemini-4-carbon-chat",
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
fn agm_ask_cli_end_to_end() {
    let tmp = TempDir::new().unwrap();
    let worker = create_mock_worker(tmp.path(), "worker-1");

    let mut child = Command::new(agm_bin())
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
        ])
        .env_remove("GW_PACE_FILE")
        .env_remove("AGM_PACE_FILE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"hello from agm ask CLI")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["status"], "SUCCESS");
    assert_eq!(v["model"], "gemini-4-carbon");
    assert_eq!(v["effort"], "high");
    assert_eq!(v["response"], "hello from agm ask CLI");
    assert_eq!(v["usage"], Value::Null);
}
