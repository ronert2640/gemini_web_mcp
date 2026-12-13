# `gwm-magpie-plugin` — Native Magpie Plugin for Gemini Web MCP (`gwm`)

Native Node/ESM Magpie plugin (`>=0.1.1340`, Node `>=22`) bridging Google Gemini Web over Chrome DevTools Protocol (CDP) or forwarding to a remote `gwm` (`gemini-web-mcp`) gateway over an SSH tunnel.

## Key Capabilities

- **Dual Transport (`local` + `remote`)**:
  - **Local CDP Mode**: Drives your local signed-in Chromium/Chrome (`127.0.0.1:29229`) via a **cooperative Linux `flock` multi-slot pool** (`slots: 5` default, configurable `1..12`), eliminating monkey-patching (`magpie-install-lock.mjs`) forever.
  - **Remote Gateway Mode**: Forwards directly to a remote `gwm` gateway URL + Bearer token (e.g. `http://127.0.0.1:8765` or `http://127.0.0.1:8765/raw` over an SSH tunnel).
- **Cooperative Multi-Slot Protocol**:
  - Acquires shared `$XDG_RUNTIME_DIR/alpha-mcp.lock` + exclusive `$XDG_RUNTIME_DIR/alpha-mcp-<slot>.lock` (`1..N`), coexisting cleanly with external `run-next` / `run-23` CLI & MCP workers.
  - Respects `/run/gemini-console/approved` human desktop login leases (waits cleanly while an exclusive lock is held on `alpha-mcp.lock`).
  - Shares `GW_PACE_FILE` Linux `CLOCK_MONOTONIC` launch pacing (`pace_sec`, default `2s`) and 429 (`GW_WEB_LIMIT` `60s`) / transient (`8s`) cooldowns with Python/Rust `gwm` processes.
- **Strict `GW-MCP-03` Tab Isolation & Read-Only Health Probing**:
  - Every worker request runs in its own isolated `about:blank#gw-mcp-<uuid>` window with 12-second verified window close.
  - `/health`, `/healthz`, and the Magpie status panel **ONLY** probe `GET /json/version` and inspect Linux `/proc/locks` read-only (zero `flock` acquisition, zero subprocesses) — they **never** call `/json/list`, attach CDP WebSockets, or inspect active task tabs.
- **Full Model Catalog (21 Entries)**:
  - Base models: `gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`
  - Explicit suffixes for each: bare (uses `default_mode`), `-task`, `-high`, `-chat`, `-chat-high`, `-chat-med`, `-chat-low`
- **Multi-Protocol Lossless Translation**:
  - OpenAI Chat Completions (`/v1/chat/completions`, `/raw/v1/chat/completions`)
  - OpenAI Responses (`/v1/responses`, `/raw/v1/responses`)
  - Anthropic Messages (`/v1/messages`, `/raw/v1/messages`)
  - Gemini `streamGenerateContent` & `generateContent` (`/v1beta/models/{model}:streamGenerateContent`, `/raw/v1beta/models/{model}:streamGenerateContent`)
  - `/raw/` single-user passthrough strips harness system boilerplate, Codex synthetic environment blocks, and AGY `<USER_REQUEST>` wrappers verbatim; multi-turn transcripts use random-nonce delimiters (`<<<GW_MSG_{nonce} role=...>>>`).
  - Verified-completion SSE (`: keepalive\n\n` on Chat/Responses/Anthropic; **suppressed** on Gemini routes).
  - Optional `tool_bridge` mode (off by default).
  - **Honest `usage: null`** everywhere — never fabricates token counts.

## Magpie Configuration

Add the plugin directory to `~/.config/magpie/plugins.json`:

```json
{
  "plugins": [
    {
      "spec": "/path/to/gwm/magpie-plugin",
      "options": {
        "slots": 5,
        "cdp_port": 29229,
        "port": 14330,
        "local_proxy": true,
        "default_mode": "task",
        "pace_sec": 2,
        "tool_bridge": false
      }
    }
  ]
}
```

### Options

| Option | Default | Description |
| --- | --- | --- |
| `slots` | `5` | Cooperative Linux `flock` browser slots (`1..12`) |
| `cdp_port` | `29229` | Local Chrome remote debugging port |
| `port` | `14330` | Loopback sidecar HTTP gateway & Console UI port |
| `local_proxy` | `true` | Run loopback HTTP gateway & Magpie sidebar console |
| `default_mode` | `"task"` | Default execution mode for bare model IDs (`"task"` or `"chat"`) |
| `pace_sec` | `2` | Monotonic launch pacing interval in seconds |
| `tool_bridge` | `false` | Optional XML tool-call prompt bridge for coding agents |

### Remote Gateway Auth (SSH Tunnel)

In Magpie sign-in, select **Remote GWM Gateway (SSH Tunnel + Bearer Token)** and enter:

- Base URL: `http://127.0.0.1:8765` (or `http://127.0.0.1:8765/raw`)
- Bearer Token: your `GEMINI_WEB_GATEWAY_TOKEN`

## Standalone Sidecar Mode

```bash
node server.mjs
```

Environment variables:
- `PORT` (default `14330`)
- `GWM_CDP_PORT` / `GWM_CDP_URL` (default `http://127.0.0.1:29229`)
- `GWM_RUNTIME_DIR` / `XDG_RUNTIME_DIR` (lock directory for `alpha-mcp*.lock`)
- `GW_PACE_FILE` / `GWM_PACE_FILE` (shared monotonic pacing & cooldown file)
- `GWM_MAGPIE_DIR` / `GWM_STATE_DIR` (state directory for `state.json`, `0600`)

## Testing

```bash
node --test test/*.test.mjs
```

Zero live Chrome or network dependencies are required to run the full test suite.
