# `gwm` (`gemini-web-mcp`)

[English](README.md) | [简体中文](README.zh-CN.md) | [Security Policy](SECURITY.md) | [MIT License](LICENSE)

**Loopback-only MCP bridge, lossless LLM harness gateway, Rust performance core, native Magpie plugin, and multi-slot Chromium CDP driver for Gemini Web.**

`gwm` (`gemini_web_mcp`) lets local AI coding harnesses (`Codex`, `Pi`, `AGY`, `Magpie`, and `MCP` hosts) drive an authenticated local or SSH-tunneled Chromium browser on Gemini Web with strict safety boundaries, deterministic verification, cooperative multi-slot concurrency, and zero fake token accounting (`usage: null`).

---

## Ecosystem Architecture

| Component | Path | Language | Purpose |
| :--- | :--- | :--- | :--- |
| **Python MCP & Lossless Gateway** | `gwm/src/gwm/` | Python 3.11+ & Node 22 ESM | `gwm-mcp` (`gemini_ask`, `gemini_task_*`), `gwm-agents` (`gemini_delegate` `1..12`-role parallel), `gwm-gateway` (`/v1/*`, `/text/*`, `/raw/*`, `--allow-prompt-ref`), `gwm-py` (`init` / `doctor`). |
| **Rust Performance Core** | `gwm/rust/` | Rust (async loopback) | Drop-in high-throughput `gwm gateway` (`GWM_STATE_DIR`/`GWM_SLOTS` env fallback + `127.0.0.1`/`localhost`/`::1` loopback) & zero-cold-start `gwm ask` CLI matching Python gateway semantics with reproduced benchmarks up to 44.4× CLI dispatch, 5.77× large-payload HTTP parsing, and 9.98× lower idle RSS. |
| **Native Magpie Plugin (Option A)** | `gwm/magpie-plugin/` | Node.js 22 ESM | First-class Magpie provider (`GwmPlugin`, default sidecar port `14330`, `local` direct CDP or `remote` gateway forwarding), cooperative `flock` slot pool, Console UI, and `GW-MCP-03` tab isolation. |
| **Templates & Systemd Units** | `gwm/templates/` | Bash / systemd | Hardened, sanitized templates for local Xvfb Chromium, remote SSH slot workers, cooperative `run-next.sh`, and user/system systemd units. |

### Key Capabilities

- **Lossless Harness Parity (`/raw/` + `/text/` + Prompt-Ref Sidecar)**: Strips harness boilerplate (including blank Pi system prompts, Codex `<environment_context>` blocks, and AGY `<USER_REQUEST>` wrappers) on single-user turns for byte-for-byte prompt passthrough, replaces JSON-escaped multi-turn history with collision-free random-nonce delimiter framing (`<<<GW_MSG_{nonce} role=...>>>`), exposes `/v1/models`, `/text/v1/models`, and `/raw/v1/models`, and supports opt-in `--allow-prompt-ref <dir>` (`GW_PROMPT_REF:<id>:<sha256>`) to bypass AGY's 192 KB inline prompt limit using `O_NOFOLLOW`, UID/0700 checks, SHA-256 verification, and unlink-on-read (failing closed when disabled).
- **Explicit Mode & Effort Routing**: Supports `gemini-4-carbon`, `gemini-4-neon`, and `gemini-4-hydrogen` with AGY-safe explicit suffixes (`-task`, `-high`, `-chat`, `-chat-high`, `-chat-med`, `-chat-low`), `X-GW-Model` / `X-GW-Mode` / `X-GW-Effort` / `X-GW-Error-Tag` headers (including on post-routing errors), strict `X-GW-Expect-Json: 1|0`, clamped `X-GW-Timeout-Sec`, and short-window `mode="task"` in-flight coalescing & idempotent duplicate-retry protection.
- **Verified Browser Automation (`worker.mjs` + `selectors.json`)**: Versioned EN + zh-CN UI selectors, strict fresh-chat verification, Temporary Chat vs. Native Tasks enforcement, 24,000-char UTF-16-safe chunking with UUID acknowledgements, 5x exponential-backoff retry on transient chat failures (never replaying persistent tasks), and 12-second verified window teardown.
- **Honest Accounting & Zero Credential Extraction**: Always emits `usage: null` (never fabricates tokens) and never extracts or decrypts browser cookies.

---

## Architecture Diagrams

### 1. End-to-End Architecture Topology

```mermaid
flowchart LR
    subgraph Clients["Trusted Local Clients & Harnesses"]
        CODEX["Codex CLI (Responses API)"]
        PI["Pi Agent (Chat Completions)"]
        AGY["AGY CLI (Gemini SSE + Prompt-Ref)"]
        MCPHOST["MCP Host (stdio JSON-RPC)"]
        MAGPIE["Magpie IDE / Agent"]
    end

    subgraph Control["Loopback Control Plane (127.0.0.1 / localhost / ::1)"]
        GW["gwm-gateway / Rust gwm gateway (/v1, /text, /raw, /mcp)"]
        REF["Prompt-Ref Sidecar (0700 dir, SHA-256, unlink)"]
        MCP["gwm-mcp & gwm-agents (gemini_ask, gemini_delegate)"]
        MPLUG["gwm-magpie-plugin (GwmPlugin, port 14330)"]
    end

    subgraph Pool["Caller-Side Slot Pool (1..12 Slots)"]
        SLOTS["worker-N flock Inodes + GWM_PACE_FILE Cooldown"]
        LAUNCH["Local worker-N or SSH BatchMode Launchers"]
    end

    subgraph Browser["Dedicated Chromium Host (Local Xvfb or Remote VPS)"]
        LOCKS["Unified Host Locks (alpha-mcp.lock + alpha-mcp-N.lock + Login Lease)"]
        WRAP["run-next.sh (SSH / Gateway Wrapper)"]
        DRIVER["worker.mjs + page.mjs + selectors.json (EN/zh-CN)"]
        CDP["Chromium CDP (127.0.0.1:29229)"]
    end

    subgraph Upstream["Gemini Web"]
        TEMP["Temporary Chat (mode=chat, low/medium/high)"]
        TASK["Native Tasks (mode=task, persistent history)"]
    end

    CODEX --> GW
    PI --> GW
    AGY --> GW
    AGY -. "GW_PROMPT_REF (>180 KB)" .-> REF
    REF -. "O_NOFOLLOW + SHA-256" .-> GW
    MCPHOST --> MCP
    MAGPIE --> MPLUG

    GW --> SLOTS
    MCP --> SLOTS
    MPLUG -. "remote mode" .-> GW
    MPLUG -. "local mode direct flock" .-> LOCKS
    SLOTS --> LAUNCH
    LAUNCH --> WRAP
    WRAP --> LOCKS
    LOCKS --> DRIVER
    DRIVER --> CDP
    CDP --> TEMP
    CDP --> TASK
```

### 2. Multi-Slot Cooperative `flock` + `GWM_PACE_FILE` Cooldown & Login Lease Flow

```mermaid
sequenceDiagram
    participant Client as "Client / Gateway / MCP"
    participant SlotPool as "Slot Pool (worker-1..N flock)"
    participant PaceFile as "GWM_PACE_FILE / GW_PACE_FILE"
    participant Lease as "Login Lease & Browser Lock (alpha-mcp*.lock)"
    participant Chrome as "Chromium Worker (worker.mjs)"

    Client->>SlotPool: "Acquire free slot (LOCK_EX | LOCK_NB)"
    SlotPool->>PaceFile: "Check monotonic admission timestamp"
    alt "Within cooldown window (2s / 8s / 60s)"
        PaceFile-->>SlotPool: "Defer admission (sleep 50ms)"
    else "Admitted"
        PaceFile-->>SlotPool: "Advance stamp (+2s nominal)"
        SlotPool->>Lease: "Launch worker-N -> run-next.sh"
        alt "Human interactive login lease active (/run/gemini-console/approved)"
            Lease-->>SlotPool: "Exit 75 (GW_BUSY)"
            SlotPool->>PaceFile: "Write +2s backoff"
            SlotPool-->>Client: "Return GW_BUSY (HTTP 429)"
        else "Shared browser lock + exclusive slot lock acquired"
            Lease->>Chrome: "Run isolated CDP window (GWM_SLOT=N)"
            alt "Success"
                Chrome-->>Client: "Verified envelope (usage: null)"
            else "GW_WEB_LIMIT (HTTP 429 / quota)"
                Chrome-->>SlotPool: "Fail with web_limit"
                SlotPool->>PaceFile: "Write +60s shared cooldown across all slots"
                SlotPool-->>Client: "Return GW_WEB_LIMIT (HTTP 502)"
            else "Transient web_network / web_generation"
                Chrome-->>SlotPool: "Fail with transient tag"
                SlotPool->>PaceFile: "Write +8s shared cooldown"
                SlotPool-->>Client: "Return GW_WEB_* error tag"
            end
        end
    end
```

### 3. CDP Window Lifecycle, 24k Chunking, 5x Retry & Verified Cleanup State Machine

```mermaid
flowchart TD
    START(["Start Request (stdin JSON line)"]) --> VALIDATE["Validate Request & Loopback CDP URL"]
    VALIDATE --> OPEN["Target.createTarget (about:blank#gw-mcp-uuid)"]
    OPEN --> NAV["Page.navigate -> gemini.google.com/app"]
    NAV --> READY["Poll ready (4x signed-out -> GW_NOT_AUTHENTICATED)"]
    READY --> MODE{"Requested Mode?"}
    MODE -- "chat" --> TEMP["Enable Temporary Chat (12s settle)"]
    MODE -- "task" --> TASK["Select Native Tasks (effort=default only)"]
    TEMP --> CHUNK{"Prompt length > 24,000 UTF-16?"}
    CHUNK -- "Yes (chat only)" --> SPLIT["Split with UUID Ack (GEMINI_ACK_uuid_n)"]
    CHUNK -- "No" --> SINGLE["Single Fragment"]
    TASK --> SINGLE
    SPLIT --> SELECT["Select & Readback Model + Effort"]
    SINGLE --> SELECT
    SELECT --> FILL["Fill Quill Editor & Verify Exact Readback"]
    FILL --> SEND["Click Send & Wait for Query Recording"]
    SEND --> POLL["Poll State (Stop Button, Banners, 2x Stable Body)"]
    POLL --> ACK{"More Chunks?"}
    ACK -- "Yes & Ack Matched" --> SELECT
    ACK -- "No" --> JSONCHK{"expect_json_object?"}
    JSONCHK -- "Valid or Disabled" --> CLEANOK["Verified closeTarget (12s /json/list check)"]
    JSONCHK -- "Invalid JSON" --> RETRYDEC
    POLL -- "Retryable Error" --> RETRYDEC{"mode==chat & retry < 5?"}
    RETRYDEC -- "Yes" --> CLEANRETRY["clearDraft + closeTarget + Exponential Backoff"]
    CLEANRETRY --> OPEN
    RETRYDEC -- "No (or mode==task)" --> CLEANFAIL["clearDraft + Verified closeTarget"]
    CLEANOK --> DONE(["Write JSON Envelope (stdout) & Exit 0"])
    CLEANFAIL --> ERR(["Write Error Tag (stderr) & Exit 1"])
```

---

## 5-Minute Quickstart

### Prerequisites

- Linux (POSIX `flock` and `memfd_create`)
- Python `>= 3.11` with `aiohttp`
- Node.js `>= 22` (native `WebSocket`, `fetch`, `AbortSignal.any`)
- Chromium or Google Chrome (+ `xvfb-run` for headless servers)

### Path A: Local Chrome + Xvfb

```bash
# 1. Install the Python package
cd gwm
python3 -m pip install -e .

# 2. Bootstrap private 0700 state dir, 0600 bearer token, and 5 worker slots
gwm-py init --slots 5 --port 8765

# 3. Start dedicated loopback Chromium under Xvfb
mkdir -p ~/.local/bin
cp templates/browser-local.sh.example ~/.local/bin/gwm-browser-local.sh
chmod 0700 ~/.local/bin/gwm-browser-local.sh
~/.local/bin/gwm-browser-local.sh &

# 4. Sign in once to https://gemini.google.com/app inside that dedicated Chrome profile
#    (e.g. via local desktop session or VNC/SSH X11 forwarding). Never extract cookies.

# 5. Verify configuration, permissions, Node 22 runtime, and loopback CDP
#    (`doctor` automatically reads ~/.config/gwm/gateway.env defaults when env vars are unset)
gwm-py doctor

# 6. Start the loopback HTTP/SSE gateway (or swap for Rust `gwm gateway`, which also reads GWM_STATE_DIR/GWM_SLOTS)
set -a; source ~/.config/gwm/gateway.env; set +a
gwm-gateway --allow-prompt-ref "$GWM_PROMPT_REF_DIR"
```

### Path B: Remote SSH / VPS Browser Host

1. On the **remote browser host**:
   - Install Node.js 22 and Chromium + Xvfb.
   - Copy `src/gwm/worker.mjs`, `src/gwm/page.mjs`, `src/gwm/selectors.json`, and `templates/run-next.sh.example` to `/usr/local/lib/gwm/`.
   - Copy `templates/browser-local.sh.example` to `~/.local/bin/gwm-browser-local.sh` (`chmod 0700`), install `templates/systemd/gwm-browser.service.example`, and complete the interactive Google login inside the dedicated browser profile.
2. On your **local workstation**:
   - Run `gwm-py init --slots 5` (which writes absolute paths into `~/.config/gwm/gateway.env`, required because `systemd` `EnvironmentFile=` does **not** expand `$HOME`).
   - Replace `~/.local/state/gwm/workers/worker-1` .. `worker-5` with copies of `templates/worker.sh.example` (each MUST be a distinct regular file so each slot has a unique inode for `flock`), setting `GWM_REMOTE_USER`, `GWM_REMOTE_HOST`, and `GWM_SSH_KEY`.
   - Start `gwm-gateway` (or Rust `gwm gateway`) locally using `templates/systemd/gwm-gateway.service.example`.

---

## Harness Integration Snippets

All examples target the loopback `/raw` profile for zero-overhead verbatim passthrough (with `/raw/v1/models` and `/text/v1/models` catalog support).

### 1. Codex CLI (OpenAI Responses API)

```bash
set -a; source ~/.config/gwm/gateway.env; set +a
codex exec --skip-git-repo-check --ephemeral --sandbox read-only \
  -c 'model_provider="gwm"' \
  -c 'model_providers.gwm={name="GWM",base_url="http://127.0.0.1:8765/raw/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0,env_key="GWM_GATEWAY_TOKEN"}' \
  -c 'model_context_window=1000000' \
  -c 'model_auto_compact_token_limit=900000' \
  -m gemini-4-carbon-chat-high -
```

### 2. Pi Agent (`models.json`)

```json
{
  "providers": {
    "gwm": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:8765/raw/v1",
      "apiKey": "REPLACE_WITH_GWM_GATEWAY_TOKEN",
      "models": [
        {
          "id": "gemini-4-carbon-chat-high",
          "name": "Gemini 4 Carbon (High)",
          "reasoning": true,
          "contextWindow": 1000000,
          "maxTokens": 65536,
          "compat": { "supportsReasoningEffort": true }
        }
      ]
    }
  }
}
```

Invoke Pi cleanly without system prompt bloat (match `--thinking` to the model suffix: `off` for `-task`, `low` for `-chat-low`, `medium` for `-chat-med`, `high` for `-chat-high`):
```bash
pi --no-extensions --no-skills --no-mcp --no-session --no-context-files --no-tools \
  --system-prompt " " --thinking high --model gwm/gemini-4-carbon-chat-high -p
```

### 3. AGY CLI (Gemini SSE + Prompt-Ref >192 KB Bypass)

```json
{
  "modelProvider": "gemini",
  "model": "gemini-4-carbon-chat-high",
  "customModelsConfig": {
    "customModels": {
      "gemini-4-carbon-chat-high": {
        "apiProvider": "API_PROVIDER_GOOGLE_GEMINI",
        "modelName": "gemini-4-carbon-chat-high",
        "label": "Gemini 4 Carbon (High)"
      }
    }
  }
}
```

```bash
GEMINI_API_KEY="$GWM_GATEWAY_TOKEN" \
GOOGLE_GEMINI_BASE_URL="http://127.0.0.1:8765/raw" \
agy --settings ./settings.json --mode plan --model gemini-4-carbon-chat-high
```

For prompts exceeding AGY's 192 KB inline limit, write the prompt to `$GWM_PROMPT_REF_DIR/<32-hex-id>` (`chmod 0600`) and send the 80-byte pointer `GW_PROMPT_REF:<id>:<sha256>` via `/raw/`.

### 4. Magpie Native Plugin (Option A)

Install or link `gwm/magpie-plugin/` (`GwmPlugin`, default sidecar port `14330`) into Magpie's plugin directory. Configure mode `local` (direct loopback CDP sharing the unified `${XDG_RUNTIME_DIR}/alpha-mcp*.lock` flock files and `/run/gemini-console/approved` login lease with `run-next.sh`) or `remote` (forwarding to `http://127.0.0.1:8765` with Bearer token). See `gwm/magpie-plugin/README.md` for full manifest options.

### 5. MCP Host Configuration (`gwm-mcp` & `gwm-agents`)

```json
{
  "mcpServers": {
    "gwm": {
      "command": "gwm-mcp",
      "args": ["--serve"],
      "env": {
        "GWM_STATE_DIR": "/home/user/.local/state/gwm",
        "GWM_SLOTS": "5"
      }
    },
    "gwm-agents": {
      "command": "gwm-agents",
      "env": {
        "GWM_STATE_DIR": "/home/user/.local/state/gwm",
        "GWM_SLOTS": "5"
      }
    }
  }
}
```

---

## Configuration & Environment Variables

| Variable | Default | Description |
| :--- | :--- | :--- |
| `GWM_CDP_URL` | `http://127.0.0.1:29229` | Loopback-only Chrome DevTools Protocol HTTP endpoint. Non-loopback hosts are rejected. |
| `GWM_STATE_DIR` | `~/.local/state/gwm` | Private (`0700`) runtime state root containing `workers/`, `inbox/`, `outbox/`, `tasks/`, `pace`, and `prompt-ref/`. |
| `GWM_CONFIG_DIR` | `~/.config/gwm` | Private (`0700`) configuration directory holding `gateway.env` (`0600`). |
| `GWM_GATEWAY_HOST` | `127.0.0.1` | Loopback bind address (`127.0.0.1`, `localhost`, or `::1`) for both Python `gwm-gateway` and Rust `gwm gateway`. Non-loopback addresses are rejected. |
| `GWM_GATEWAY_PORT` | `8765` | Loopback HTTP/SSE gateway listening port (`1..65535`). |
| `GWM_GATEWAY_TOKEN` | *(required)* | `32+` char ASCII printable bearer token (fallback alias: `GEMINI_WEB_GATEWAY_TOKEN`). |
| `GWM_SLOTS` | `5` | Number of independent parallel worker slots (`1..12`). |
| `GWM_PACE_FILE` | `$GWM_STATE_DIR/pace` | Shared `0600` monotonic pacing & cooldown file (fallback alias: `GW_PACE_FILE`). |
| `GWM_PROXY_URL` | *(empty)* | Optional `http://` / `https://` / `socks5://` / `socks5h://` proxy URL passed to local Chromium (rejects whitespace & shell metacharacters). |
| `GWM_TIMEOUT_SEC` | `600` | Default per-request timeout in seconds (`1..7200`), overrideable downward via `X-GW-Timeout-Sec`. |
| `GWM_PROMPT_REF_DIR` | *(unset)* | Opt-in private `0700` directory enabling `GW_PROMPT_REF:<id>:<sha256>` sidecar resolution on `/raw/`. |
| `GWM_SELECTORS_FILE` | *(bundled)* | Optional override path to a custom `selectors.json` manifest (EN + zh-CN; forwarded by `run-next.sh`). |
| `GWM_SLOT` | `1` | Active worker window slot index (`1..12`, fallback alias: `GW_SLOT`). |
| `GWM_NODE_BIN` | `node` | Path to Node.js `>= 22` binary used by `gwm-py init` and `doctor`. |

---

## `GW_*` Error Code Troubleshooting Table

| Error Code | Typical HTTP | Meaning & Root Cause | Remediation |
| :--- | :---: | :--- | :--- |
| `GW_UNAUTHORIZED` | 401 | Missing or mismatched Bearer / `x-goog-api-key` token. | Verify `GWM_GATEWAY_TOKEN` matches `gateway.env` (`chmod 0600`). |
| `GW_INVALID_REQUEST` | 400 / 403 | Schema error, non-loopback Host/Origin, bad model suffix, invalid/disabled prompt-ref, or bad worker permissions. | Check model suffix (`-task`, `-chat-high`, etc.), remove `Origin` header, ensure `0700`/`0600` permissions. |
| `GW_INVALID_RESPONSE` | 502 | Worker returned malformed JSON, mismatched model/effort, non-null `usage`, or invalid function call envelope. | Inspect worker version parity (`selectors.json` / `worker.mjs`) and retry. |
| `GW_PROTOCOL_ERROR` | 502 | Malformed JSON-RPC 2.0 frame or MCP initialization sequence violation. | Ensure `initialize` -> `notifications/initialized` precedes `tools/call`. |
| `GW_WORKER_FAILED` | 502 | Worker exited non-zero without a recognized single error tag. | Run `gwm-py doctor` and check Node.js 22 runtime / SSH connectivity. |
| `GW_LIMIT` | 413 / 429 | Request exceeds 2 MiB prompt limit, active concurrency cap reached, or durable job table full (512 total / 16 active). | Reduce payload size, use `--allow-prompt-ref`, or forget completed durable jobs. |
| `GW_TIMEOUT` | 504 | Request exceeded `timeout_sec` or `X-GW-Timeout-Sec` deadline. | Increase `timeout_sec` (up to `7200` for deep Tasks) or check browser stalls. |
| `GW_CANCELLED` | 499 / 502 | Client disconnected, MCP `notifications/cancelled`, or `SIGTERM` received. | Expected on client abort; worker automatically clears drafts and closes its tab. |
| `GW_BUSY` | 429 | Slot lock busy or interactive login lease active (exit 75). | Wait for login lease to finish or allow backoff window to clear. |
| `GW_BROWSER_UNAVAILABLE` | 502 | Chromium CDP endpoint unreachable, crashed, or WebSocket disconnected. | Verify `gwm-browser.service` is running on `127.0.0.1:29229` via `gwm-py doctor`. |
| `GW_UNSAFE_PAGE` | 502 | Tab navigated away from `https://gemini.google.com/app` (or unexpected query/turn count). | Close stray tabs in the dedicated Chrome profile; never reuse the profile for manual browsing. |
| `GW_NOT_AUTHENTICATED` | 502 | Google sign-in button or `accounts.google.com` redirect detected (4 consecutive checks). | Acquire the login lease and sign in interactively inside the dedicated browser profile. |
| `GW_FRESH_CHAT_REQUIRED` | 502 | Newly opened `/app` tab already contained prior queries, responses, or non-empty editor text. | Ensure Chromium opens fresh `/app` sessions without restoring previous tabs. |
| `GW_SELECTION_UNAVAILABLE` | 502 | Model picker or thinking-level submenu could not be opened or matched. | Update `selectors.json` if Gemini Web UI labels changed; ensure EN or zh-CN UI locale. |
| `GW_SELECTION_MISMATCH` | 502 | Verified mode button readback did not match requested model/effort. | Confirm the account has access to the requested model tier (`Carbon`/`Neon`/`Hydrogen`). |
| `GW_UNSAFE_UI` | 502 | Unexpected modal dialog, tool approval card, or permission prompt appeared. | Dismiss dialogs in the dedicated profile; `gwm` refuses to auto-approve browser tools. |
| `GW_PROMPT_MISMATCH` | 502 | Editor text or recorded `user-query` DOM did not match the submitted payload verbatim. | Transient DOM glitch; automatically retried in chat mode or check for special control characters. |
| `GW_TEMPORARY_UNAVAILABLE` | 502 | Temporary Chat toggle or header could not be confirmed within 12s. | Verify Temporary Chat is enabled for the account and UI selectors match. |
| `GW_TASK_UNAVAILABLE` | 502 | Native Tasks segmented toggle was absent, disabled, or conflicted with Temporary Chat. | Verify account eligibility for Gemini Native Tasks or switch to `-chat-high`. |
| `GW_TASK_INCOMPLETE` | 502 | Task send button did not submit within 20s. | Retry once after confirming the task was not created in Gemini history. |
| `GW_TASK_PERMISSION` | 502 | Native Task paused waiting for interactive user approval ("Take control" / "Allow"). | Inspect task in Gemini Web; `gwm` never auto-approves tool execution prompts. |
| `GW_TASK_REMOTE_UNKNOWN` | — | Local durable job was cancelled after a persistent Native Task was already submitted. | Check Gemini Web history to verify whether the remote task completed. |
| `GW_WEB_LIMIT` | 502 | Google rate limit, quota banner, or `/sorry/` page encountered. Triggers 60s shared cooldown. | Wait for cooldown and reduce concurrency (`GWM_SLOTS`) or request rate. |
| `GW_WEB_BLOCKED` | 502 | Response blocked by upstream safety filters. | Rephrase prompt; not retried automatically. |
| `GW_WEB_REFUSAL` | 502 | Model emitted a known refusal template. | Adjust prompt; not retried automatically. |
| `GW_WEB_NETWORK` | 502 | Upstream network/load error banner in Gemini Web (8s cooldown, retried up to 5x in chat). | Check host internet or `GWM_PROXY_URL` stability. |
| `GW_WEB_BANNER` | 502 | Generic Gemini Web error toast/banner (8s cooldown, retried up to 5x in chat). | Transient upstream fault; inspect browser if persistent. |
| `GW_WEB_GENERATION` | 502 | Model emitted upstream generation error or failed `expect_json_object` check (retried up to 5x in chat). | Retry or simplify prompt structure. |
| `GW_WEB_ERROR` | 502 | Short response body matched an upstream error message (8s cooldown). | Check Gemini Web status and account health. |
| `GW_WEB_IDLE` | 502 | Page startup exceeded 60s or non-generating chat turn stalled for 45s. | Check Chromium CPU/RAM, proxy latency, or Xvfb health. |
| `GW_RESPONSE_INCOMPLETE` | 502 | Empty response, >512 KiB response, or failed final JSON object check after retries. | Request a more concise output or inspect response formatting. |
| `GW_FRAGMENT_UNACKNOWLEDGED` | 502 | Multi-chunk (>24k chars) prompt did not receive exact `GEMINI_ACK_<uuid>_<n>` acknowledgement. | Retry or shorten prompt; tasks (`mode=task`) do not chunk. |
| `GW_CLEANUP_FAILED` | 502 | Created CDP tab did not disappear from `/json/list` within 12s. | Check Chromium process health; restart browser service if hung. |
| `GW_INTERNAL_ERROR` | 502 | Unexpected internal error or unreadable `selectors.json`. | Run `gwm-py doctor` and verify package integrity. |

---

## Testing & Development

```bash
# Python unit, CLI, gateway, and hygiene tests (offline-safe)
cd gwm
pytest tests/ -v

# Node.js worker & page unit tests
node --test tests/*.test.mjs

# Rust core tests (if Rust toolchain installed)
cargo test --manifest-path rust/Cargo.toml --release
```
