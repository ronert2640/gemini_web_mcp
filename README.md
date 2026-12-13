# `agm` (`antigravity-gemini-web`)

[English](README.md) | [简体中文](README.zh-CN.md) | [Security Policy](SECURITY.md) | [MIT License](LICENSE)

**Loopback-only MCP bridge, lossless LLM harness gateway, Rust performance core, native Magpie plugin, and multi-slot Chromium CDP driver for Gemini Web.**

`agm` lets local AI coding harnesses (`Codex`, `Pi`, `AGY`, `Magpie`, and `MCP` hosts) drive an authenticated local or SSH-tunneled Chromium browser on Gemini Web with strict safety boundaries, deterministic verification, cooperative multi-slot concurrency, and zero fake token accounting (`usage: null`).

---

## Ecosystem Architecture

| Component | Path | Language | Purpose |
| :--- | :--- | :--- | :--- |
| **Python MCP & Lossless Gateway** | `agm/src/agm/` | Python 3.11+ & Node 22 ESM | `agm-mcp` (`gemini_ask`, `gemini_task_*`), `agm-agents` (`gemini_delegate` 5-role parallel), `agm-gateway` (`/v1/*`, `/text/*`, `/raw/*`, `--allow-prompt-ref`), `agm-py` (`init` / `doctor`). |
| **Rust Performance Core** | `agm/rust/` | Rust (async loopback) | Drop-in high-throughput `agm gateway` & zero-cold-start `agm ask` CLI matching Python gateway semantics with 10x–100x+ host-side speedup and minimal RSS. |
| **Native Magpie Plugin (Option A)** | `agm/magpie-plugin/` | Node.js 22 ESM | First-class Magpie provider (`local` direct CDP or `remote` gateway forwarding), cooperative `flock` slot pool, Console UI, and `GW-MCP-03` tab isolation. |
| **Templates & Systemd Units** | `agm/templates/` | Bash / systemd | Hardened, sanitized templates for local Xvfb Chromium, remote SSH slot workers, cooperative `run-next.sh`, and user/system systemd units. |

### Key Capabilities

- **Lossless Harness Parity (`/raw/` + Prompt-Ref Sidecar)**: Strips harness boilerplate on single-user turns for byte-for-byte prompt passthrough, replaces JSON-escaped multi-turn history with random-nonce delimiter framing (`<<<GW_MSG_{nonce} role=...>>>`), and supports opt-in `--allow-prompt-ref <dir>` (`GW_PROMPT_REF:<id>:<sha256>`) to bypass AGY's 192 KB inline prompt limit using `O_NOFOLLOW`, UID checks, SHA-256 verification, and unlink-on-read.
- **Explicit Mode & Effort Routing**: Supports `gemini-4-carbon`, `gemini-4-neon`, and `gemini-4-hydrogen` with AGY-safe explicit suffixes (`-task`, `-high`, `-chat`, `-chat-high`, `-chat-med`, `-chat-low`), `X-GW-Model` / `X-GW-Mode` / `X-GW-Effort` / `X-GW-Error-Tag` headers, `X-GW-Expect-Json: 1`, clamped `X-GW-Timeout-Sec`, and short-window `mode="task"` duplicate-retry protection.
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

    subgraph Control["Loopback Control Plane (127.0.0.1 Only)"]
        GW["agm-gateway / Rust agm gateway (/v1, /text, /raw, /mcp)"]
        REF["Prompt-Ref Sidecar (0700 dir, SHA-256, unlink)"]
        MCP["agm-mcp & agm-agents (gemini_ask, gemini_delegate)"]
        MPLUG["agm-magpie-plugin (Option A Native ESM)"]
    end

    subgraph Pool["Cooperative Slot Pool (1..12 Slots)"]
        SLOTS["flock Slot Inodes + AGM_PACE_FILE Cooldown"]
        LAUNCH["Local worker-N or SSH BatchMode Launchers"]
    end

    subgraph Browser["Dedicated Chromium Host (Local Xvfb or Remote VPS)"]
        WRAP["run-next.sh (Shared Lock + Slot Lock + Login Lease)"]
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
    MPLUG --> SLOTS
    SLOTS --> LAUNCH
    LAUNCH --> WRAP
    WRAP --> DRIVER
    DRIVER --> CDP
    CDP --> TEMP
    CDP --> TASK
```

### 2. Multi-Slot Cooperative `flock` + `GW_PACE_FILE` Cooldown & Login Lease Flow

```mermaid
sequenceDiagram
    participant Client as "Client / Gateway / MCP"
    participant SlotPool as "Slot Pool (worker-1..N flock)"
    participant PaceFile as "AGM_PACE_FILE / GW_PACE_FILE"
    participant Lease as "Login Lease & Browser Lock"
    participant Chrome as "Chromium Worker (worker.mjs)"

    Client->>SlotPool: "Acquire free slot (LOCK_EX | LOCK_NB)"
    SlotPool->>PaceFile: "Check monotonic admission timestamp"
    alt "Within cooldown window (2s / 8s / 60s)"
        PaceFile-->>SlotPool: "Defer admission (sleep 50ms)"
    else "Admitted"
        PaceFile-->>SlotPool: "Advance stamp (+2s nominal)"
        SlotPool->>Lease: "Launch worker-N -> run-next.sh"
        alt "Human interactive login lease active"
            Lease-->>SlotPool: "Exit 75 (GW_BUSY)"
            SlotPool->>PaceFile: "Write +2s backoff"
            SlotPool-->>Client: "Return GW_BUSY (HTTP 429)"
        else "Shared browser lock + exclusive slot lock acquired"
            Lease->>Chrome: "Run isolated CDP window (AGM_SLOT=N)"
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
cd agm
python3 -m pip install -e .

# 2. Bootstrap private 0700 state dir, 0600 bearer token, and 5 worker slots
agm-py init --slots 5 --port 8765

# 3. Start dedicated loopback Chromium under Xvfb
cp templates/browser-local.sh.example ~/.local/bin/agm-browser-local.sh
chmod 0700 ~/.local/bin/agm-browser-local.sh
~/.local/bin/agm-browser-local.sh &

# 4. Sign in once to https://gemini.google.com/app inside that dedicated Chrome profile
#    (e.g. via local desktop session or VNC/SSH X11 forwarding). Never extract cookies.

# 5. Verify configuration, permissions, Node runtime, and loopback CDP
agm-py doctor

# 6. Start the loopback HTTP/SSE gateway (or Rust `agm gateway`)
set -a; source ~/.config/agm/gateway.env; set +a
agm-gateway --allow-prompt-ref "$AGM_PROMPT_REF_DIR"
```

### Path B: Remote SSH / VPS Browser Host

1. On the **remote browser host**:
   - Install Node.js 22 and Chromium + Xvfb.
   - Copy `src/agm/worker.mjs`, `src/agm/page.mjs`, `src/agm/selectors.json`, and `templates/run-next.sh.example` to `/usr/local/lib/agm/`.
   - Install `templates/systemd/agm-browser.service.example` and complete the interactive Google login inside the dedicated browser profile.
2. On your **local workstation**:
   - Run `agm-py init --slots 5`.
   - Replace `~/.local/state/agm/workers/worker-1` .. `worker-5` with copies of `templates/worker.sh.example` (each MUST be a distinct regular file so each slot has a unique inode for `flock`), setting `AGM_REMOTE_USER`, `AGM_REMOTE_HOST`, and `AGM_SSH_KEY`.
   - Start `agm-gateway` locally using `templates/systemd/agm-gateway.service.example`.

---

## Harness Integration Snippets

All examples target the loopback `/raw` profile for zero-overhead verbatim passthrough.

### 1. Codex CLI (OpenAI Responses API)

```bash
set -a; source ~/.config/agm/gateway.env; set +a
codex exec --skip-git-repo-check --ephemeral --sandbox read-only \
  -c 'model_provider="agm"' \
  -c 'model_providers.agm={name="AGM",base_url="http://127.0.0.1:8765/raw/v1",wire_api="responses",request_max_retries=0,stream_max_retries=0,env_key="AGM_GATEWAY_TOKEN"}' \
  -c 'model_context_window=1000000' \
  -c 'model_auto_compact_token_limit=900000' \
  -m gemini-4-carbon-chat-high -
```

### 2. Pi Agent (`models.json`)

```json
{
  "providers": {
    "agm": {
      "api": "openai-completions",
      "baseUrl": "http://127.0.0.1:8765/raw/v1",
      "apiKey": "REPLACE_WITH_AGM_GATEWAY_TOKEN",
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

Invoke Pi cleanly without system prompt bloat:
```bash
pi --no-extensions --no-skills --no-mcp --no-session --no-context-files --no-tools \
  --system-prompt " " --model agm/gemini-4-carbon-chat-high -p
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
GEMINI_API_KEY="$AGM_GATEWAY_TOKEN" \
GOOGLE_GEMINI_BASE_URL="http://127.0.0.1:8765/raw" \
agy --settings ./settings.json --mode plan --model gemini-4-carbon-chat-high
```

For prompts exceeding AGY's 192 KB inline limit, write the prompt to `$AGM_PROMPT_REF_DIR/<32-hex-id>` (`chmod 0600`) and send the 80-byte pointer `GW_PROMPT_REF:<id>:<sha256>` via `/raw/`.

### 4. Magpie Native Plugin (Option A)

Install or link `agm/magpie-plugin/` into Magpie's plugin directory. Configure mode `local` (direct loopback CDP with cooperative `flock` slots) or `remote` (forwarding to `http://127.0.0.1:8765` with Bearer token). See `agm/magpie-plugin/README.md` for full manifest options.

### 5. MCP Host Configuration (`agm-mcp` & `agm-agents`)

```json
{
  "mcpServers": {
    "agm": {
      "command": "agm-mcp",
      "args": ["--serve"],
      "env": {
        "AGM_STATE_DIR": "/home/user/.local/state/agm",
        "AGM_SLOTS": "5"
      }
    },
    "agm-agents": {
      "command": "agm-agents",
      "env": {
        "AGM_STATE_DIR": "/home/user/.local/state/agm",
        "AGM_SLOTS": "5"
      }
    }
  }
}
```

---

## Configuration & Environment Variables

| Variable | Default | Description |
| :--- | :--- | :--- |
| `AGM_CDP_URL` | `http://127.0.0.1:29229` | Loopback-only Chrome DevTools Protocol HTTP endpoint. Non-loopback hosts are rejected. |
| `AGM_STATE_DIR` | `~/.local/state/agm` | Private (`0700`) runtime state root containing `workers/`, `inbox/`, `outbox/`, `tasks/`, `pace`, and `prompt-ref/`. |
| `AGM_CONFIG_DIR` | `~/.config/agm` | Private (`0700`) configuration directory holding `gateway.env` (`0600`). |
| `AGM_GATEWAY_HOST` | `127.0.0.1` | Loopback bind address (`127.0.0.1`, `localhost`, or `::1`). Non-loopback addresses are rejected. |
| `AGM_GATEWAY_PORT` | `8765` | Loopback HTTP/SSE gateway listening port (`1..65535`). |
| `AGM_GATEWAY_TOKEN` | *(required)* | `32+` char ASCII printable bearer token (fallback alias: `GEMINI_WEB_GATEWAY_TOKEN`). |
| `AGM_SLOTS` | `5` | Number of independent parallel worker slots (`1..12`). |
| `AGM_PACE_FILE` | `$AGM_STATE_DIR/pace` | Shared `0600` monotonic pacing & cooldown file (fallback alias: `GW_PACE_FILE`). |
| `AGM_PROXY_URL` | *(empty)* | Optional `http://` / `https://` / `socks5://` proxy URL passed to local Chromium. |
| `AGM_TIMEOUT_SEC` | `600` | Default per-request timeout in seconds (`1..7200`), overrideable downward via `X-GW-Timeout-Sec`. |
| `AGM_PROMPT_REF_DIR` | *(unset)* | Opt-in private `0700` directory enabling `GW_PROMPT_REF:<id>:<sha256>` sidecar resolution on `/raw/`. |
| `AGM_SELECTORS_FILE` | *(bundled)* | Optional override path to a custom `selectors.json` manifest (EN + zh-CN). |
| `AGM_SLOT` | `1` | Active worker window slot index (`1..12`, fallback alias: `GW_SLOT`). |
| `AGM_NODE_BIN` | `node` | Path to Node.js `>= 20` (recommended `22+`) binary used by `agm-py init` and `doctor`. |

---

## `GW_*` Error Code Troubleshooting Table

| Error Code | Typical HTTP | Meaning & Root Cause | Remediation |
| :--- | :---: | :--- | :--- |
| `GW_UNAUTHORIZED` | 401 | Missing or mismatched Bearer / `x-goog-api-key` token. | Verify `AGM_GATEWAY_TOKEN` matches `gateway.env` (`chmod 0600`). |
| `GW_INVALID_REQUEST` | 400 / 403 | Schema error, non-loopback Host/Origin, bad model suffix, invalid prompt-ref, or bad worker permissions. | Check model suffix (`-task`, `-chat-high`, etc.), remove `Origin` header, ensure `0700`/`0600` permissions. |
| `GW_INVALID_RESPONSE` | 502 | Worker returned malformed JSON, mismatched model/effort, non-null `usage`, or invalid function call envelope. | Inspect worker version parity (`selectors.json` / `worker.mjs`) and retry. |
| `GW_PROTOCOL_ERROR` | 502 | Malformed JSON-RPC 2.0 frame or MCP initialization sequence violation. | Ensure `initialize` -> `notifications/initialized` precedes `tools/call`. |
| `GW_WORKER_FAILED` | 502 | Worker exited non-zero without a recognized single error tag. | Run `agm-py doctor` and check Node.js 22 runtime / SSH connectivity. |
| `GW_LIMIT` | 413 / 429 | Request exceeds 2 MiB prompt limit, active concurrency cap reached, or durable job table full (512 total / 16 active). | Reduce payload size, use `--allow-prompt-ref`, or forget completed durable jobs. |
| `GW_TIMEOUT` | 504 | Request exceeded `timeout_sec` or `X-GW-Timeout-Sec` deadline. | Increase `timeout_sec` (up to `7200` for deep Tasks) or check browser stalls. |
| `GW_CANCELLED` | 499 / 502 | Client disconnected, MCP `notifications/cancelled`, or `SIGTERM` received. | Expected on client abort; worker automatically clears drafts and closes its tab. |
| `GW_BUSY` | 409 / 429 | Slot lock busy, interactive login lease active (exit 75), or duplicate `mode="task"` retry within dedup window. | Wait for login lease to finish or allow backoff/dedup window to clear. |
| `GW_BROWSER_UNAVAILABLE` | 502 | Chromium CDP endpoint unreachable, crashed, or WebSocket disconnected. | Verify `agm-browser.service` is running on `127.0.0.1:29229` via `agm-py doctor`. |
| `GW_UNSAFE_PAGE` | 502 | Tab navigated away from `https://gemini.google.com/app` (or unexpected query/turn count). | Close stray tabs in the dedicated Chrome profile; never reuse the profile for manual browsing. |
| `GW_NOT_AUTHENTICATED` | 502 | Google sign-in button or `accounts.google.com` redirect detected (4 consecutive checks). | Acquire the login lease and sign in interactively inside the dedicated browser profile. |
| `GW_FRESH_CHAT_REQUIRED` | 502 | Newly opened `/app` tab already contained prior queries, responses, or non-empty editor text. | Ensure Chromium opens fresh `/app` sessions without restoring previous tabs. |
| `GW_SELECTION_UNAVAILABLE` | 502 | Model picker or thinking-level submenu could not be opened or matched. | Update `selectors.json` if Gemini Web UI labels changed; ensure EN or zh-CN UI locale. |
| `GW_SELECTION_MISMATCH` | 502 | Verified mode button readback did not match requested model/effort. | Confirm the account has access to the requested model tier (`Carbon`/`Neon`/`Hydrogen`). |
| `GW_UNSAFE_UI` | 502 | Unexpected modal dialog, tool approval card, or permission prompt appeared. | Dismiss dialogs in the dedicated profile; `agm` refuses to auto-approve browser tools. |
| `GW_PROMPT_MISMATCH` | 502 | Editor text or recorded `user-query` DOM did not match the submitted payload verbatim. | Transient DOM glitch; automatically retried in chat mode or check for special control characters. |
| `GW_TEMPORARY_UNAVAILABLE` | 502 | Temporary Chat toggle or header could not be confirmed within 12s. | Verify Temporary Chat is enabled for the account and UI selectors match. |
| `GW_TASK_UNAVAILABLE` | 502 | Native Tasks segmented toggle was absent, disabled, or conflicted with Temporary Chat. | Verify account eligibility for Gemini Native Tasks or switch to `-chat-high`. |
| `GW_TASK_INCOMPLETE` | 502 | Task send button did not submit within 20s. | Retry once after confirming the task was not created in Gemini history. |
| `GW_TASK_PERMISSION` | 502 | Native Task paused waiting for interactive user approval ("Take control" / "Allow"). | Inspect task in Gemini Web; `agm` never auto-approves tool execution prompts. |
| `GW_TASK_REMOTE_UNKNOWN` | — | Local durable job was cancelled after a persistent Native Task was already submitted. | Check Gemini Web history to verify whether the remote task completed. |
| `GW_WEB_LIMIT` | 502 | Google rate limit, quota banner, or `/sorry/` page encountered. Triggers 60s shared cooldown. | Wait for cooldown and reduce concurrency (`AGM_SLOTS`) or request rate. |
| `GW_WEB_BLOCKED` | 502 | Response blocked by upstream safety filters. | Rephrase prompt; not retried automatically. |
| `GW_WEB_REFUSAL` | 502 | Model emitted a known refusal template. | Adjust prompt; not retried automatically. |
| `GW_WEB_NETWORK` | 502 | Upstream network/load error banner in Gemini Web (8s cooldown, retried up to 5x in chat). | Check host internet or `AGM_PROXY_URL` stability. |
| `GW_WEB_BANNER` | 502 | Generic Gemini Web error toast/banner (8s cooldown, retried up to 5x in chat). | Transient upstream fault; inspect browser if persistent. |
| `GW_WEB_GENERATION` | 502 | Model emitted upstream generation error or failed `expect_json_object` check (retried up to 5x in chat). | Retry or simplify prompt structure. |
| `GW_WEB_ERROR` | 502 | Short response body matched an upstream error message (8s cooldown). | Check Gemini Web status and account health. |
| `GW_WEB_IDLE` | 502 | Page startup exceeded 60s or non-generating chat turn stalled for 45s. | Check Chromium CPU/RAM, proxy latency, or Xvfb health. |
| `GW_RESPONSE_INCOMPLETE` | 502 | Empty response, >512 KiB response, or failed final JSON object check after retries. | Request a more concise output or inspect response formatting. |
| `GW_FRAGMENT_UNACKNOWLEDGED` | 502 | Multi-chunk (>24k chars) prompt did not receive exact `GEMINI_ACK_<uuid>_<n>` acknowledgement. | Retry or shorten prompt; tasks (`mode=task`) do not chunk. |
| `GW_CLEANUP_FAILED` | 502 | Created CDP tab did not disappear from `/json/list` within 12s. | Check Chromium process health; restart browser service if hung. |
| `GW_INTERNAL_ERROR` | 502 | Unexpected internal error or unreadable `selectors.json`. | Run `agm-py doctor` and verify package integrity. |

---

## Testing & Development

```bash
# Python unit, CLI, gateway, and hygiene tests (offline-safe)
cd agm
pytest tests/ -v

# Node.js worker & page unit tests
node --test tests/*.test.mjs

# Rust core tests (if Rust toolchain installed)
cargo test --manifest-path rust/Cargo.toml --release
```
