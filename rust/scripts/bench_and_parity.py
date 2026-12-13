#!/usr/bin/env python3
"""Side-by-side differential parity test and before/after benchmark:
Python `scripts/gemini_web_mcp/{gateway.py,bridge.py}` vs Rust `gwm/rust/target/release/gwm`.

Runs 100% offline against identical synthetic workers (never calls live Chromium/GCP).
"""
import asyncio
import fcntl
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from http.client import HTTPConnection
from pathlib import Path
from urllib.parse import urlsplit

import aiohttp

RUST_DIR = Path(__file__).resolve().parents[1]
GWM_DIR = Path(__file__).resolve().parents[2]
GWM_BIN = RUST_DIR / "target/release/gwm"
_MONOREPO_MCP = (
    Path(__file__).resolve().parents[3] / "scripts/gemini_web_mcp"
    if len(Path(__file__).resolve().parents) > 3
    else None
)
if (
    _MONOREPO_MCP is not None
    and (_MONOREPO_MCP / "gateway.py").exists()
    and (_MONOREPO_MCP / "bridge.py").exists()
):
    STANDALONE_GWM = False
    PY_SRC_DIR = _MONOREPO_MCP
    GATEWAY_PY = _MONOREPO_MCP / "gateway.py"
    BRIDGE_PY = _MONOREPO_MCP / "bridge.py"
else:
    STANDALONE_GWM = True
    PY_SRC_DIR = GWM_DIR / "src"
    GATEWAY_PY = PY_SRC_DIR / "gwm/gateway.py"
    BRIDGE_PY = PY_SRC_DIR / "gwm/bridge.py"
TOKEN = "synthetic-parity-benchmark-bearer-32chars-01"


def py_subprocess_env(base_env: dict[str, str]) -> dict[str, str]:
    env = dict(base_env)
    if STANDALONE_GWM:
        existing = env.get("PYTHONPATH", "")
        env["PYTHONPATH"] = f"{PY_SRC_DIR}:{existing}" if existing else str(PY_SRC_DIR)
    return env


def py_gateway_cmd(*args: str) -> list[str]:
    if STANDALONE_GWM:
        return [sys.executable, "-m", "gwm.gateway", *args]
    return [sys.executable, "-I", str(GATEWAY_PY), *args]


def py_bridge_cmd(*args: str) -> list[str]:
    if STANDALONE_GWM:
        return [sys.executable, "-m", "gwm.bridge", *args]
    return [sys.executable, str(BRIDGE_PY), *args]

FAST_MOCK_WORKER_C = r'''
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static char *find_str_field(const char *buf, const char *key, char *out, size_t out_sz) {
    char pat[64];
    snprintf(pat, sizeof(pat), "\"%s\":\"", key);
    const char *p = strstr(buf, pat);
    if (!p) {
        snprintf(pat, sizeof(pat), "\"%s\": \"", key);
        p = strstr(buf, pat);
    }
    if (!p) return NULL;
    p += strlen(pat);
    size_t i = 0;
    while (p[i] && p[i] != '"' && i + 1 < out_sz) {
        out[i] = p[i];
        i++;
    }
    out[i] = '\0';
    return out;
}

int main(void) {
    size_t cap = 4 * 1024 * 1024;
    char *buf = (char *)malloc(cap);
    if (!buf) return 1;
    size_t len = 0;
    int c;
    while ((c = getchar()) != EOF) {
        if (len + 1 >= cap) {
            cap *= 2;
            buf = (char *)realloc(buf, cap);
            if (!buf) return 1;
        }
        buf[len++] = (char)c;
        if (c == '\n') break;
    }
    buf[len] = '\0';
    if (len == 0) { free(buf); return 1; }

    char model[64] = "gemini-4-carbon";
    char effort[32] = "default";
    find_str_field(buf, "model", model, sizeof(model));
    find_str_field(buf, "effort", effort, sizeof(effort));

    const char *resp_size_env = getenv("MOCK_RESPONSE_BYTES");
    size_t resp_len = resp_size_env ? (size_t)atol(resp_size_env) : 256;
    if (resp_len < 16) resp_len = 16;
    if (resp_len > 262144) resp_len = 262144;

    char *resp = (char *)malloc(resp_len + 1);
    if (!resp) { free(buf); return 1; }
    const char *pattern = "BENCH_OK_0123456789abcdef_";
    size_t plen = strlen(pattern);
    for (size_t i = 0; i < resp_len; i++) {
        resp[i] = pattern[i % plen];
    }
    resp[resp_len] = '\0';

    printf("{\"status\":\"SUCCESS\",\"model\":\"%s\",\"effort\":\"%s\",\"response\":\"%s\",\"usage\":null}\n",
           model, effort, resp);
    fflush(stdout);
    free(resp);
    free(buf);
    return 0;
}
'''

PARITY_WORKER_PY = '''#!{python_exe}
import hashlib, json, os, pathlib, sys

state = pathlib.Path(os.environ["PARITY_STATE_DIR"])
line = sys.stdin.readline()
if not line:
    sys.exit(1)
req = json.loads(line)
prompt = req["prompt"]
model = req["model"]
effort = req["effort"]

if prompt.startswith("busy:"):
    sys.exit(75)
if prompt.startswith("known:"):
    sys.stderr.write("selection_mismatch\\nprivate-diag\\n")
    sys.exit(1)
if prompt.startswith("failure:"):
    sys.stderr.write("private-failure-diag\\n")
    sys.exit(1)
if prompt.startswith("hold:"):
    tag = prompt.split(":", 1)[1].strip()
    (state / f"{tag}.started").write_text("1")
    sys.stdin.read()
    (state / f"{tag}.eof").write_text("1")
    sys.exit(1)

# Echo exact prompt if <= 400 KiB, else echo SHA-256 + byte length so 1.5 MiB fits 512 KiB response limit!
if len(prompt.encode("utf-8")) <= 400 * 1024:
    reply = prompt
else:
    h = hashlib.sha256(prompt.encode("utf-8")).hexdigest()
    reply = f"SHA256:{h}:BYTES:{len(prompt.encode('utf-8'))}"

env = {
    "status": "SUCCESS",
    "model": model,
    "effort": effort,
    "response": reply,
    "usage": None,
}
sys.stdout.write(json.dumps(env, ensure_ascii=False, separators=(",", ":")) + "\\n")
sys.stdout.flush()
'''


def read_rss_kb(pid: int) -> tuple[int, int]:
    rss = hwm = 0
    try:
        for line in Path(f"/proc/{pid}/status").read_text().splitlines():
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1])
            elif line.startswith("VmHWM:"):
                hwm = int(line.split()[1])
    except OSError:
        pass
    return rss, hwm


def pct(values: list[float], p: float) -> float:
    s = sorted(values)
    if not s:
        return 0.0
    k = (len(s) - 1) * (p / 100.0)
    f = int(k)
    c = min(f + 1, len(s) - 1)
    return s[f] + (s[c] - s[f]) * (k - f)


def compile_fast_workers(tmpdir: Path, count: int = 5) -> list[str]:
    src = tmpdir / "mock_worker.c"
    src.write_text(FAST_MOCK_WORKER_C)
    base_bin = tmpdir / "fast-worker-1"
    subprocess.run(["cc", "-O2", "-o", str(base_bin), str(src)], check=True)
    os.chmod(base_bin, 0o755)
    paths = [str(base_bin)]
    for i in range(2, count + 1):
        dst = tmpdir / f"fast-worker-{i}"
        shutil.copy2(base_bin, dst)
        os.chmod(dst, 0o755)
        paths.append(str(dst))
    return paths


def start_gateway(cmd: list[str], extra_env: dict[str, str]) -> tuple[subprocess.Popen, int]:
    env = {k: v for k, v in os.environ.items() if k not in ("GW_PACE_FILE", "GWM_PACE_FILE")}
    env["GEMINI_WEB_GATEWAY_TOKEN"] = TOKEN
    env.update(extra_env)
    proc = subprocess.Popen(cmd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    line = proc.stdout.readline().decode().strip()
    assert line.startswith("http://"), f"startup failed: {line!r} err={proc.stderr.read().decode()}"
    return proc, urlsplit(line).port


def stop_proc(proc: subprocess.Popen):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait(timeout=5)


def http_req(port: int, path: str, body=None, headers=None, method="POST"):
    if body is not None and not isinstance(body, bytes):
        body = json.dumps(body, ensure_ascii=False).encode("utf-8")
    conn = HTTPConnection("127.0.0.1", port, timeout=15)
    try:
        hdrs = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        if headers:
            hdrs.update(headers)
        conn.request(method, path, body, headers=hdrs)
        resp = conn.getresponse()
        raw = resp.read()
        return resp.status, dict(resp.getheaders()), raw
    finally:
        conn.close()


def parse_sse_chat(raw: bytes) -> tuple[str, str, bool]:
    lines = raw.decode("utf-8").splitlines()
    events = [l[6:] for l in lines if l.startswith("data: ")]
    done = events[-1] == "[DONE]"
    text = []
    finish = ""
    for ev in events[:-1]:
        obj = json.loads(ev)
        assert obj["usage"] is None
        ch = obj["choices"][0]
        if "content" in ch["delta"]:
            text.append(ch["delta"]["content"])
        if ch["finish_reason"]:
            finish = ch["finish_reason"]
    return "".join(text), finish, done


def parse_sse_responses(raw: bytes) -> tuple[str, list[int], str]:
    lines = raw.decode("utf-8").splitlines()
    events = [json.loads(l[6:]) for l in lines if l.startswith("data: ")]
    seqs = [e["sequence_number"] for e in events]
    deltas = [e["delta"] for e in events if e.get("type") == "response.output_text.delta"]
    last_type = events[-1]["type"]
    assert events[-1]["response"]["usage"] is None
    return "".join(deltas), seqs, last_type


def wait_for(path: Path, timeout: float = 5.0):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if path.exists():
            return
        time.sleep(0.015)
    raise TimeoutError(f"timed out waiting for {path}")


def run_differential_parity(tmpdir: Path) -> dict:
    """Send identical payloads to Python gateway.py and Rust gwm gateway; assert equivalence."""
    state_py = tmpdir / "state_py"
    state_rs = tmpdir / "state_rs"
    ref_dir = tmpdir / "prompt_refs"
    state_py.mkdir()
    state_rs.mkdir()
    ref_dir.mkdir(mode=0o700)
    os.chmod(ref_dir, 0o700)

    worker = tmpdir / "parity_worker.py"
    worker.write_text(PARITY_WORKER_PY.replace("{python_exe}", sys.executable))
    os.chmod(worker, 0o755)

    py_proc, py_port = start_gateway(
        py_gateway_cmd(
            "--worker", str(worker), "--port", "0",
            "--allow-prompt-ref", str(ref_dir), "--task-dedup-sec", "0",
        ),
        py_subprocess_env({"PARITY_STATE_DIR": str(state_py)}),
    )
    rs_proc, rs_port = start_gateway(
        [
            str(GWM_BIN), "gateway", "--worker", str(worker), "--port", "0",
            "--allow-prompt-ref", str(ref_dir), "--dedup-window-sec", "0",
        ],
        {"PARITY_STATE_DIR": str(state_rs)},
    )

    checks = []
    try:
        # 1. Payload sizes: 10 KB, 256 KB, 1.5 MiB across Chat, Responses, Vertex, Gemini SSE
        for label, size_bytes in [
            ("10KB", 10 * 1024),
            ("256KB", 256 * 1024),
            ("1.5MiB", int(1.5 * 1024 * 1024)),
        ]:
            payload = ("跨行🙂\"quoted\"_" * (size_bytes // 18 + 1))[:size_bytes]
            # Chat non-streaming
            body = {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": payload}]}
            sp, _, rp = http_req(py_port, "/v1/chat/completions", body)
            sr, hdr_r, rr = http_req(rs_port, "/v1/chat/completions", body)
            assert sp == sr == 200
            jp, jr = json.loads(rp), json.loads(rr)
            assert jp["usage"] is None and jr["usage"] is None
            assert jp["model"] == jr["model"] == "gemini-4-carbon"
            assert jp["choices"][0]["message"] == jr["choices"][0]["message"]
            assert hdr_r.get("x-gw-model") == "gemini-4-carbon"
            assert hdr_r.get("x-gw-mode") == "task"
            assert hdr_r.get("x-gw-effort") == "default"
            checks.append(f"chat_json_{label}")

            # Chat SSE streaming
            sbody = {**body, "stream": True}
            sp, _, rp = http_req(py_port, "/v1/chat/completions", sbody)
            sr, _, rr = http_req(rs_port, "/v1/chat/completions", sbody)
            assert sp == sr == 200
            assert parse_sse_chat(rp) == parse_sse_chat(rr)
            checks.append(f"chat_sse_{label}")

            # Responses non-streaming
            rbody = {"model": "gemini-4-neon", "input": payload}
            sp, _, rp = http_req(py_port, "/v1/responses", rbody)
            sr, _, rr = http_req(rs_port, "/v1/responses", rbody)
            assert sp == sr == 200
            jp, jr = json.loads(rp), json.loads(rr)
            assert jp["usage"] is None and jr["usage"] is None
            assert jp["output"][0]["content"][0]["text"] == jr["output"][0]["content"][0]["text"]
            checks.append(f"responses_json_{label}")

            # Responses SSE streaming
            rsbody = {**rbody, "stream": True}
            sp, _, rp = http_req(py_port, "/v1/responses", rsbody)
            sr, _, rr = http_req(rs_port, "/v1/responses", rsbody)
            assert sp == sr == 200
            assert parse_sse_responses(rp) == parse_sse_responses(rr)
            checks.append(f"responses_sse_{label}")

            # Vertex generateContent
            vpath = "/v1/projects/p/locations/global/publishers/google/models/gemini-4-carbon:generateContent"
            vbody = {"contents": [{"role": "user", "parts": [{"text": payload}]}]}
            sp, _, rp = http_req(py_port, vpath, vbody)
            sr, _, rr = http_req(rs_port, vpath, vbody)
            assert sp == sr == 200
            jp, jr = json.loads(rp), json.loads(rr)
            assert "usageMetadata" not in jp and "usageMetadata" not in jr
            assert jp["candidates"][0]["content"] == jr["candidates"][0]["content"]
            checks.append(f"vertex_json_{label}")

            # Gemini streamGenerateContent (?alt=sse + x-goog-api-key)
            gpath = "/text/v1beta/models/gemini-4-carbon:streamGenerateContent?alt=sse"
            gbody = {
                "contents": [{"role": "user", "parts": [{"text": payload}]}],
                "generationConfig": {"thinkingConfig": {"thinkingLevel": "HIGH"}},
                "tools": [{"functionDeclarations": []}],
            }
            ghdrs = {"Authorization": "", "x-goog-api-key": TOKEN}
            # Send without Authorization header so x-goog-api-key path is tested
            def req_goog(port):
                c = HTTPConnection("127.0.0.1", port, timeout=15)
                try:
                    c.request("POST", gpath, json.dumps(gbody, ensure_ascii=False).encode(),
                              {"x-goog-api-key": TOKEN, "Content-Type": "application/json"})
                    r = c.getresponse()
                    return r.status, r.read()
                finally:
                    c.close()
            sp, rp = req_goog(py_port)
            sr, rr = req_goog(rs_port)
            assert sp == sr == 200
            lp = [l for l in rp.decode().splitlines() if l]
            lr = [l for l in rr.decode().splitlines() if l]
            assert all(l.startswith("data: ") for l in lp) and all(l.startswith("data: ") for l in lr)
            assert json.loads(lp[-1][6:]) == json.loads(lr[-1][6:])
            checks.append(f"gemini_sse_{label}")

        # 2. Error & security parity matrix
        error_cases = [
            ("bad_token", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "hi"}]}, {"Authorization": "Bearer nope"}, 401, "GW_UNAUTHORIZED"),
            ("bad_host", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "hi"}]}, {"Host": "evil.invalid"}, 403, "GW_INVALID_REQUEST"),
            ("origin", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "hi"}]}, {"Origin": "http://evil.invalid"}, 403, "GW_INVALID_REQUEST"),
            ("dup_key", "POST", "/v1/chat/completions", b'{"stream":true,"stream":false,"model":"gemini-4-carbon","messages":[{"role":"user","content":"hi"}]}', {}, 400, "GW_INVALID_REQUEST"),
            ("empty_effort", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "reasoning_effort": "", "messages": [{"role": "user", "content": "hi"}]}, {}, 400, "GW_INVALID_REQUEST"),
            ("chat_low_conflict", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon-chat", "reasoning_effort": "low", "messages": [{"role": "user", "content": "hi"}]}, {}, 400, "GW_INVALID_REQUEST"),
            ("chat_med_conflict", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon-chat", "reasoning_effort": "medium", "messages": [{"role": "user", "content": "hi"}]}, {}, 400, "GW_INVALID_REQUEST"),
            ("busy_75", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "busy:x"}]}, {}, 429, "GW_BUSY"),
            ("known_tag", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "known:x"}]}, {}, 502, "GW_SELECTION_MISMATCH"),
            ("worker_fail", "POST", "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "failure:x"}]}, {}, 502, "GW_WORKER_FAILED"),
        ]
        for cname, method, path, body, hdrs, exp_status, exp_code in error_cases:
            sp, hdr_p, rp = http_req(py_port, path, body, headers=hdrs, method=method)
            sr, hdr_r, rr = http_req(rs_port, path, body, headers=hdrs, method=method)
            assert sp == sr == exp_status, f"{cname}: py={sp} rs={sr} exp={exp_status}"
            assert json.loads(rp)["error"]["code"] == json.loads(rr)["error"]["code"] == exp_code
            hdr_r_lc = {k.lower(): v for k, v in hdr_r.items()}
            hdr_p_lc = {k.lower(): v for k, v in hdr_p.items()}
            assert hdr_r_lc.get("x-gw-error-tag") == exp_code
            if cname in ("busy_75", "known_tag", "worker_fail"):
                for h in ("x-gw-model", "x-gw-mode", "x-gw-effort"):
                    assert hdr_r_lc.get(h) == hdr_p_lc.get(h), f"{cname} header {h} mismatch"
            assert b"private-" not in rr
            checks.append(f"error_{cname}")

        # 3. Cancellation parity (HTTP disconnect on both gateways)
        for label, port, st_dir in [("py", py_port, state_py), ("rs", rs_port, state_rs)]:
            c = HTTPConnection("127.0.0.1", port, timeout=10)
            try:
                c.request("POST", "/v1/chat/completions",
                          json.dumps({"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "hold:disc"}]}).encode(),
                          {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
                wait_for(st_dir / "disc.started")
            finally:
                c.close()
            wait_for(st_dir / "disc.eof")
            st, _, _ = http_req(port, "/v1/chat/completions", {"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "ok-after"}]})
            assert st == 200
            checks.append(f"cancel_http_{label}")

        # 4. Harness=MCP /raw/ & /text/ parity (Pi blank system + max_tokens, Codex env block, AGY <USER_REQUEST>, /v1/models 21)
        for mpath in ("/v1/models", "/text/v1/models", "/raw/v1/models"):
            sp, _, rp = http_req(py_port, mpath, method="GET")
            sr, _, rr = http_req(rs_port, mpath, method="GET")
            assert sp == sr == 200
            py_ids = [m["id"] for m in json.loads(rp)["data"]]
            rs_ids = [m["id"] for m in json.loads(rr)["data"]]
            if STANDALONE_GWM:
                assert set(py_ids) == set(rs_ids)
            else:
                assert py_ids == rs_ids
            assert len(rs_ids) == 21
        checks.append("models_catalog_21")

        pi_body = {
            "model": "gemini-4-carbon-chat-high",
            "max_tokens": 65536,
            "tools": [{"type": "function"}],
            "messages": [{"role": "system", "content": " "}, {"role": "user", "content": "pi-hello"}],
        }
        for ppath in ("/text/v1/chat/completions", "/raw/v1/chat/completions"):
            sp, _, rp = http_req(py_port, ppath, pi_body)
            sr, _, rr = http_req(rs_port, ppath, pi_body)
            assert sp == sr == 200
            assert json.loads(rp)["choices"][0]["message"]["content"] == json.loads(rr)["choices"][0]["message"]["content"] == "pi-hello"
        checks.append("harness_pi_blank_system_and_max_tokens")

        codex_body = {
            "model": "gemini-4-carbon-chat-med",
            "instructions": "HUGE CODEX INSTRUCTIONS",
            "input": [
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "<skills/>"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "<environment_context><cwd>/tmp</cwd></environment_context>"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "codex-verbatim"}]},
            ],
        }
        sp, _, rp = http_req(py_port, "/raw/v1/responses", codex_body)
        sr, _, rr = http_req(rs_port, "/raw/v1/responses", codex_body)
        assert sp == sr == 200
        assert json.loads(rp)["output"][0]["content"][0]["text"] == json.loads(rr)["output"][0]["content"][0]["text"] == "codex-verbatim"
        checks.append("harness_codex_raw_env_strip")

        agy_wrapped = "<USER_REQUEST>\nagy-verbatim\n</USER_REQUEST>\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"
        agy_body = {
            "systemInstruction": {"role": "user", "parts": [{"text": "HUGE AGY"}]},
            "contents": [{"role": "user", "parts": [{"text": agy_wrapped}]}],
            "generationConfig": {"maxOutputTokens": 65536, "thinkingConfig": {"thinkingBudget": -1}},
        }
        def req_agy(port):
            c = HTTPConnection("127.0.0.1", port, timeout=15)
            try:
                c.request("POST", "/raw/v1beta/models/gemini-4-carbon-chat-low:streamGenerateContent?alt=sse",
                          json.dumps(agy_body, ensure_ascii=False).encode(),
                          {"x-goog-api-key": TOKEN, "Content-Type": "application/json"})
                r = c.getresponse()
                return r.status, r.read()
            finally:
                c.close()
        sp, rp = req_agy(py_port)
        sr, rr = req_agy(rs_port)
        assert sp == sr == 200
        lp = [l for l in rp.decode().splitlines() if l.startswith("data: ")]
        lr = [l for l in rr.decode().splitlines() if l.startswith("data: ")]
        assert json.loads(lp[-1][6:]) == json.loads(lr[-1][6:])
        assert json.loads(lr[-1][6:])["candidates"][0]["content"]["parts"][0]["text"] == "agy-verbatim\n</USER_REQUEST>"
        checks.append("harness_agy_raw_unwrap")

        # 5. Rust `/raw/` + prompt-ref sidecar 1.5 MiB verification
        big_raw = "Z" * (1500 * 1024)
        big_sha = hashlib.sha256(big_raw.encode()).hexdigest()
        ref_id = "99999999-8888-4777-8666-555555555555"
        (ref_dir / ref_id).write_text(big_raw)
        sr, hdr_r, rr = http_req(
            rs_port,
            "/raw/v1/chat/completions",
            {
                "model": "gemini-4-carbon-chat-high",
                "messages": [
                    {"role": "system", "content": "HARNESS BOILERPLATE"},
                    {"role": "user", "content": f"GW_PROMPT_REF:{ref_id}:{big_sha}"},
                ],
            },
        )
        assert sr == 200
        assert json.loads(rr)["choices"][0]["message"]["content"] == f"SHA256:{big_sha}:BYTES:{len(big_raw)}"
        assert not (ref_dir / ref_id).exists()
        assert hdr_r.get("x-gw-mode") == "chat" and hdr_r.get("x-gw-effort") == "high"
        checks.append("rust_raw_prompt_ref_1.5MiB")

        return {"status": "PASS", "checks_passed": len(checks), "checks": checks}
    finally:
        stop_proc(py_proc)
        stop_proc(rs_proc)


def bench_cli_pair(worker_path: str) -> dict:
    out = {"python_bridge": {}, "rust_gwm_ask": {}}
    for label, size_bytes, py_iters, rs_iters in [
        ("10KB", 10 * 1024, 12, 60),
        ("256KB", 256 * 1024, 12, 50),
        ("1.5MiB", int(1.5 * 1024 * 1024), 8, 30),
    ]:
        payload = ("A" * (size_bytes - 16) + " END_MARKER_XYZ").encode("utf-8")
        env = {k: v for k, v in os.environ.items() if k not in ("GW_PACE_FILE", "GWM_PACE_FILE")}
        env["MOCK_RESPONSE_BYTES"] = "256"

        for impl_key, cmd, iters, cmd_env in [
            ("python_bridge", py_bridge_cmd("--worker", worker_path,
                                            "--model", "gemini-4-carbon", "--effort", "high", "--timeout-sec", "30"),
             py_iters, py_subprocess_env(env)),
            ("rust_gwm_ask", [str(GWM_BIN), "ask", "--worker", worker_path,
                              "--model", "gemini-4-carbon", "--effort", "high", "--timeout-sec", "30"],
             rs_iters, env),
        ]:
            # warmup
            for _ in range(2):
                p = subprocess.run(cmd, input=payload, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=cmd_env, check=True)
                assert b'"SUCCESS"' in p.stdout
            lats = []
            for _ in range(iters):
                t0 = time.perf_counter()
                p = subprocess.run(cmd, input=payload, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=cmd_env, check=True)
                lats.append((time.perf_counter() - t0) * 1000.0)
                assert b'"SUCCESS"' in p.stdout
            out[impl_key][label] = {
                "iters": iters,
                "p50_ms": round(pct(lats, 50), 3),
                "p95_ms": round(pct(lats, 95), 3),
                "p99_ms": round(pct(lats, 99), 3),
                "mean_ms": round(statistics.mean(lats), 3),
            }
    return out


async def bench_one_gateway(cmd: list[str], is_rust: bool, extra_env: dict[str, str] | None = None) -> dict:
    gw_env = {"MOCK_RESPONSE_BYTES": "4096"}
    if extra_env:
        gw_env.update(extra_env)
    proc, port = start_gateway(cmd, gw_env)
    try:
        base_url = f"http://127.0.0.1:{port}"
        headers = {"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"}
        idle_rss, idle_hwm = read_rss_kb(proc.pid)
        results = {"idle_rss_kb": idle_rss, "idle_hwm_kb": idle_hwm, "cases": {}}

        connector = aiohttp.TCPConnector(limit=64)
        async with aiohttp.ClientSession(connector=connector) as session:
            # warmup
            for _ in range(5):
                async with session.post(
                    f"{base_url}/v1/chat/completions",
                    headers=headers,
                    data=json.dumps({"model": "gemini-4-carbon", "messages": [{"role": "user", "content": "warmup"}]}),
                ) as r:
                    assert r.status == 200
                    await r.read()

            specs = [
                ("10KB_json_c1", 10 * 1024, False, 1, 80),
                ("10KB_json_c5", 10 * 1024, False, 5, 150),
                ("10KB_sse_c1", 10 * 1024, True, 1, 60),
                ("256KB_json_c1", 256 * 1024, False, 1, 50),
                ("256KB_json_c5", 256 * 1024, False, 5, 100),
                ("256KB_sse_c1", 256 * 1024, True, 1, 50),
                ("1.5MiB_json_c1", int(1.5 * 1024 * 1024), False, 1, 25),
                ("1.5MiB_json_c5", int(1.5 * 1024 * 1024), False, 5, 40),
                ("1.5MiB_sse_c1", int(1.5 * 1024 * 1024), True, 1, 25),
            ]
            for name, size_bytes, is_stream, conc, total_reqs in specs:
                body_bytes = json.dumps({
                    "model": "gemini-4-carbon",
                    "stream": is_stream,
                    "messages": [{"role": "user", "content": "P" * size_bytes}],
                }).encode("utf-8")

                lat_ms = []
                sem = asyncio.Semaphore(conc)

                async def one():
                    async with sem:
                        t0 = time.perf_counter()
                        async with session.post(f"{base_url}/v1/chat/completions",
                                                headers=headers, data=body_bytes) as r:
                            raw = await r.read()
                            assert r.status == 200, f"{name}: {r.status} {raw[:200]}"
                        lat_ms.append((time.perf_counter() - t0) * 1000.0)

                t_start = time.perf_counter()
                await asyncio.gather(*(one() for _ in range(total_reqs)))
                elapsed = time.perf_counter() - t_start
                rss, hwm = read_rss_kb(proc.pid)
                results["cases"][name] = {
                    "reqs": total_reqs,
                    "concurrency": conc,
                    "stream": is_stream,
                    "payload_bytes": len(body_bytes),
                    "rps": round(total_reqs / elapsed, 2),
                    "p50_ms": round(pct(lat_ms, 50), 3),
                    "p95_ms": round(pct(lat_ms, 95), 3),
                    "p99_ms": round(pct(lat_ms, 99), 3),
                    "mean_ms": round(statistics.mean(lat_ms), 3),
                    "rss_kb": rss,
                    "hwm_kb": hwm,
                }

            # Pure host HTTP loopback (no subprocess spawn): auth-rejection / healthz RPS
            if is_rust:
                lat_h = []
                t0 = time.perf_counter()
                sem = asyncio.Semaphore(16)
                async def ping_h():
                    async with sem:
                        ts = time.perf_counter()
                        async with session.get(f"{base_url}/healthz") as r:
                            assert r.status == 200
                            await r.read()
                        lat_h.append((time.perf_counter() - ts) * 1000.0)
                await asyncio.gather(*(ping_h() for _ in range(500)))
                el = time.perf_counter() - t0
                results["healthz_c16"] = {
                    "reqs": 500, "rps": round(500 / el, 2),
                    "p50_ms": round(pct(lat_h, 50), 3), "p99_ms": round(pct(lat_h, 99), 3),
                }

            # Pure HTTP loopback auth+validation overhead (no worker spawn: 400 invalid_model on both!)
            bad_body = json.dumps({"model": "unknown-bench", "messages": [{"role": "user", "content": "x"}]}).encode()
            lat_v = []
            sem = asyncio.Semaphore(16)
            t0 = time.perf_counter()
            async def ping_v():
                async with sem:
                    ts = time.perf_counter()
                    async with session.post(f"{base_url}/v1/chat/completions", headers=headers, data=bad_body) as r:
                        assert r.status == 400
                        await r.read()
                    lat_v.append((time.perf_counter() - ts) * 1000.0)
            await asyncio.gather(*(ping_v() for _ in range(500)))
            el = time.perf_counter() - t0
            results["http_loopback_no_spawn_c16"] = {
                "reqs": 500, "rps": round(500 / el, 2),
                "p50_ms": round(pct(lat_v, 50), 3), "p99_ms": round(pct(lat_v, 99), 3),
            }

            # 1.5 MiB HTTP parse + reject (zero worker spawn — isolates pure HTTP + JSON decode + framing overhead!)
            big_bad = json.dumps({"model": "unknown-bench", "messages": [{"role": "user", "content": "B" * int(1.5 * 1024 * 1024)}]}).encode()
            lat_b = []
            sem = asyncio.Semaphore(5)
            t0 = time.perf_counter()
            async def ping_b():
                async with sem:
                    ts = time.perf_counter()
                    async with session.post(f"{base_url}/v1/chat/completions", headers=headers, data=big_bad) as r:
                        assert r.status == 400
                        await r.read()
                    lat_b.append((time.perf_counter() - ts) * 1000.0)
            await asyncio.gather(*(ping_b() for _ in range(30)))
            el = time.perf_counter() - t0
            rss_end, hwm_end = read_rss_kb(proc.pid)
            results["http_1.5MiB_parse_no_spawn_c5"] = {
                "reqs": 30, "rps": round(30 / el, 2),
                "p50_ms": round(pct(lat_b, 50), 3), "p95_ms": round(pct(lat_b, 95), 3),
                "p99_ms": round(pct(lat_b, 99), 3),
                "rss_kb": rss_end, "hwm_kb": hwm_end,
            }

        return results
    finally:
        stop_proc(proc)


def bench_micro_python(tmpdir: Path) -> dict:
    sys.path.insert(0, str(PY_SRC_DIR))
    if STANDALONE_GWM:
        from gwm import bridge as b, gateway as g
    else:
        import bridge as b
        import gateway as g

    out = {}
    for label, size_bytes, iters in [
        ("10KB", 10 * 1024, 200),
        ("256KB", 256 * 1024, 100),
        ("1.5MiB", int(1.5 * 1024 * 1024), 30),
    ]:
        text_payload = "x" * (size_bytes - 32) + "\nmulti-line-end"
        chat_json = json.dumps({
            "model": "gemini-4-carbon",
            "messages": [
                {"role": "system", "content": "You are a helpful assistant."},
                {"role": "user", "content": text_payload},
            ]
        }).encode("utf-8")

        t0 = time.perf_counter()
        for _ in range(iters):
            body = b.decode(chat_json)
            _ = g.openai_request(body, False)
        decode_frame_ms = (time.perf_counter() - t0) * 1000.0 / iters

        raw_bytes = text_payload.encode("utf-8")
        t0 = time.perf_counter()
        for _ in range(iters):
            hashlib.sha256(raw_bytes).hexdigest()
        sha_ms = (time.perf_counter() - t0) * 1000.0 / iters

        resp_len = 256 * 1024 if label == "1.5MiB" else 64 * 1024
        resp_env = {"status": "SUCCESS", "model": "gemini-4-carbon", "effort": "default",
                    "response": "R" * resp_len, "usage": None}
        sse_iters = 50
        t0 = time.perf_counter()
        for _ in range(sse_iters):
            rendered = g.render("chat", resp_env)
            buf = []
            for ev in g.frames("chat", rendered):
                d = ev if isinstance(ev, str) else b.encode(ev)
                buf.append(f"data: {d}\n\n".encode())
            _ = b"".join(buf)
        sse_ms = (time.perf_counter() - t0) * 1000.0 / sse_iters

        out[label] = {
            "decode_and_frame_ms": round(decode_frame_ms, 4),
            "sha256_ms": round(sha_ms, 4),
            "sse_chunk_ms": round(sse_ms, 4),
            "sse_resp_bytes": resp_len,
        }

    pace_file = tmpdir / "pace"
    os.environ["GW_PACE_FILE"] = str(pace_file)
    slot_file = tmpdir / "slot-lock"
    slot_file.write_text("x")
    fake_t = [1000.0]

    def fake_clock():
        fake_t[0] += 3.0
        return fake_t[0]

    n_ops = 1000
    t0 = time.perf_counter()
    for _ in range(n_ops):
        fd = os.open(slot_file, os.O_RDONLY | os.O_CLOEXEC)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            ok = b.admit(clock=fake_clock)
            assert ok
        finally:
            os.close(fd)
    flock_pace_us = (time.perf_counter() - t0) * 1e6 / n_ops
    os.environ.pop("GW_PACE_FILE", None)
    out["flock_plus_pace_admit_us"] = round(flock_pace_us, 2)
    return out


def main():
    assert GWM_BIN.exists(), f"missing release binary: {GWM_BIN}"
    # 1. Run Rust microbench
    rust_micro_raw = subprocess.run(
        ["cargo", "run", "--release", "--offline", "--quiet", "--example", "microbench"],
        cwd=str(RUST_DIR),
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=True,
    ).stdout.decode()
    rust_micro = json.loads(rust_micro_raw)

    with tempfile.TemporaryDirectory(prefix="gwm-parity-bench-") as td:
        tmpdir = Path(td)
        py_micro = bench_micro_python(tmpdir)
        parity = run_differential_parity(tmpdir)
        fast_workers = compile_fast_workers(tmpdir, 5)
        cli_cmp = bench_cli_pair(fast_workers[0])

        py_cmd = py_gateway_cmd("--port", "0", "--task-dedup-sec", "0")
        rs_cmd = [str(GWM_BIN), "gateway", "--port", "0", "--dedup-window-sec", "0"]
        for w in fast_workers:
            py_cmd.extend(["--worker", w])
            rs_cmd.extend(["--worker", w])

        gw_py = asyncio.run(bench_one_gateway(py_cmd, is_rust=False, extra_env=py_subprocess_env({})))
        gw_rs = asyncio.run(bench_one_gateway(rs_cmd, is_rust=True))

        report = {
            "differential_parity": parity,
            "micro_python": py_micro,
            "micro_rust": rust_micro,
            "cli": cli_cmp,
            "gateway_python": gw_py,
            "gateway_rust": gw_rs,
        }
        raw_out = os.environ.get("GWM_BENCH_OUT", "").strip()
        if raw_out:
            out_path = Path(raw_out)
            out_path.parent.mkdir(parents=True, exist_ok=True)
            out_path.write_text(json.dumps(report, indent=2))
        print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
