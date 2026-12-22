# GWM Plugin for Antigravity (`agy`)

Native Antigravity plugin packaging the single-binary Rust **`gwm mcp`** server, the bundled **`gwm-worker`** subagent, safety rules, and the **`gwm`** skill into one installable bundle — zero Node.js or Python runtime required.

## 1. Install `gwm` Binary (One Time)

```bash
git clone https://github.com/ronert2640/gemini_web_mcp.git && cd gemini_web_mcp
./install.sh && gwm init && gwm up
gwm login          # headless/remote Linux: gwm login --tunnel
```

Make sure `gwm` (`~/.local/bin/gwm` or `/usr/local/bin/gwm`) is in your `PATH`.

`gemini_ask` also accepts `model="gemini-auto"`, `effort="auto"`, and `mode="chat"` for explicit automatic selection in Gemini Web. The website chooses the underlying model and effort.

For manual model and thinking-level selection, use `mode="regular"` with the requested fixed `model` and `effort` (`low`, `medium`, or `high`). This explicitly creates a saved Gemini conversation and returns a `session_id` for subsequent `mode="session"` calls. The request fails if the visible selection cannot be verified.

Regular calls recover an interrupted window within the request's total timeout by reopening the verified saved conversation and retrieving the response read-only. Submitted prompts are not replayed.

## 2. Install This Plugin in Antigravity (One Command)

```bash
# Install directly from GitHub:
agy plugin install https://github.com/ronert2640/gemini_web_mcp/tree/main/extensions/antigravity

# Or install from a local clone:
agy plugin install ./extensions/antigravity
```

## What Gets Installed

| Path | Purpose |
| :--- | :--- |
| `plugin.json` | Antigravity plugin manifest (`gwm`) |
| `mcp_config.json` | Mounts `gwm mcp` over stdio (`gemini_ask` tool) |
| `agents/gwm-worker.md` | Bundled `gwm-worker` subagent for offloading heavy reviews & synthesis to Gemini Web |
| `rules/AGENTS.md` | Concise delegation & untrusted-output safety rules |
| `skills/gwm/SKILL.md` | Progressive-disclosure usage & `GW_*` troubleshooting skill |
