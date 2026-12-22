---
name: gwm
description: Use your Gemini Web subscription (Gemini 4 Carbon, Neon, Hydrogen) inside Antigravity via the single-binary Rust gwm MCP server and bundled gwm-worker subagent.
---

# GWM (Gemini Web MCP) for Antigravity

Use this skill when the user wants to call Gemini Web models (`gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`) from Antigravity, delegate heavy reviews to `gwm-worker`, or diagnose `gwm` setup/login issues.

## 1. Prerequisites Check

Ensure the single-binary Rust `gwm` CLI is installed on `PATH` (`~/.local/bin/gwm` or `/usr/local/bin/gwm`) and Chrome is signed in:

```bash
gwm init && gwm up
gwm login               # local desktop; headless/remote Linux: gwm login --tunnel
gwm doctor --probe-ui   # verify authenticated=true and live selectors
```

## 2. Delegating Work via `gwm-worker`

Prefer delegating long reviews or independent audits to the bundled **`gwm-worker`** subagent (defined in `agents/gwm-worker.md`) so the primary conversation stays lean:

- **Fast checks / quick summaries**: `gemini-4-hydrogen` (`effort: "low"` or `"high"`, `mode: "chat"`).
- **Deep architecture / security audits**: `gemini-4-carbon` or `gemini-4-neon` (`effort: "high"`, `mode: "chat"`, timeout defaults to `3600` seconds).
- **Long-running native Gemini Tasks**: `mode: "task"`, `effort: "default"` (persists in Gemini Web history; never auto-retried).

## 3. Troubleshooting `GW_*` Errors

| Error | Cause | Action |
| :--- | :--- | :--- |
| `GW_NOT_AUTHENTICATED` | Chrome profile not signed in or session expired | Run `gwm login` (or `gwm login --tunnel` on headless Linux) |
| `GW_BROWSER_UNAVAILABLE` | Dedicated Chrome CDP (`127.0.0.1:29229`) unreachable | Run `gwm up && gwm doctor --probe-ui` |
| `GW_BUSY` | All slots occupied or interactive login lease active | Wait briefly and retry once |
| `GW_WEB_LIMIT` | Upstream HTTP 429 / quota banner (60s shared cooldown) | Wait 60s before retrying; lower `GWM_SLOTS` |
