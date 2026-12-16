# `@arnoldluo/gemini-web-mcp` — `gemini-web-mcp` for Magpie

> **Unofficial / 非官方声明**：Unofficial Google Gemini Web bridge — automating Google's consumer web app carries account risk, which is the user's own responsibility. / 非官方 Google Gemini 网页端桥接工具，自动化消费级网页存在账号风险，需自行承担。
> **Platforms / 支持平台**：**macOS (`arm64` / `x64`)** and **Linux (`x64` / `arm64`)** only — **Windows is not supported** / 暂不支持 Windows。
> **Maintainer & Source / 维护者与源码**：npm publisher `arnoldluo` and GitHub owner `ronert2640` are the same maintainer. Source & CI provenance: [https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp).

<p align="center">
  <img src="./docs/architecture.svg" alt="gemini-web-mcp Architecture" width="100%" />
</p>

```text
[ Google Gemini Web ]  <── loopback CDP 127.0.0.1:29329 ──>  [ bundled gwm binary ]  <── loopback 127.0.0.1:14330 ──>  [ Magpie / Claude Code / Codex / Pi / OpenCode ]
  Real Chrome sign-in                                          5 concurrent tabs · lazy startup                         Temporary Chat default (3 models) & opt-in -task
  No cookie extraction · account risk is yours                 Long prompts (>24KB) via single-file upload              All prompts stay local · token-gated web console
```

---

## Modes & Gemini History / 模式与历史记录说明

Exposes 3 clean models (`gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`):

- **Temporary Chat (default, not saved in Gemini history)**: all 3 models default to Temporary Chat and follow client thinking effort (`reasoning_effort`, defaulting to `high` for `carbon`/`neon` and `low` for `hydrogen`).
- **Gemini Tasks (opt-in, saved in Gemini history)**: explicit `-task` model ids (e.g. `gemini-4-carbon-task`), or `default_mode: "task"`, run as Gemini Tasks and are saved in your Gemini history. Legacy `-chat*` / `-high` aliases remain accepted by `gwm` for existing scripts.

---

## Differences from Existing Gemini Web Plugins / 与已收录同渠道插件的区别

Shares the same Google Gemini Web account quota pool as `@magpie-community/opencode-gemini-web-auth` and `gemini-mcp-bridge`:

| Dimension / 对比维度 | `@magpie-community/opencode-gemini-web-auth` (`gemini-web`) | `gemini-mcp-bridge` | `@arnoldluo/gemini-web-mcp` (`gemini-web-mcp`) |
| :--- | :--- | :--- | :--- |
| **Sign-in & endpoint / 登录与端点** | Browser cookies / guest calling Gemini `StreamGenerate` HTTP endpoint | Real Chrome over CDP (`127.0.0.1:29229`), Node/JS driver | Real Chrome over CDP (`127.0.0.1:29329`, no port clash), bundled `gwm` binary, interactive Web Login popup + `auth.usage()` expiry check + `Clear Google Sign-In` |
| **Concurrency & modes / 并发与模式** | Temporary chat only | Single-tab chat saved in Gemini history | **5 concurrent tabs**; the 3 models default to Temporary Chat (not saved in history) following client thinking effort, while opt-in `-task` runs as Gemini Tasks (saved in history); long prompts (`>24KB`) upload as a single `.txt` attachment with automatic chunking fallback |
| **Prompt transport / 提示词传输** | Direct HTTP to Google | Optional MCP mode sends prompts via a public `trycloudflare.com` URL | **All prompts stay local on `127.0.0.1:14330`** (opt-in `cloudflared` in CLI is only for headless sign-in, never for prompt delivery) |
| **Local UI / 本地界面** | None | Magpie sidebar page + console on `127.0.0.1:14328` | Token-gated local web console at `http://127.0.0.1:14330/` (no Magpie sidebar page, no extra Magpie permissions) |
| **Platforms / 支持平台** | Cross-platform | Cross-platform | **macOS (`arm64`/`x64`) & Linux (`x64`/`arm64`) only (no Windows)** |

---

## Quick Start / 快速上手

1. Install `@arnoldluo/gemini-web-mcp` from the Magpie plugin marketplace (bundles the `gwm` binary for macOS and Linux).
2. In Magpie, go to **Providers → gemini-web-mcp → Sign in** and choose **Interactive Web Login** to sign in inside Chrome.
3. Select any `gemini-web-mcp/gemini-4-*` model. Session expiry is reported via `auth.usage()`, and you can clear or switch accounts from the **Usage → gemini-web-mcp** card (**Clear Google Sign-In**), or use `--authuser <N>` / `gwm login --add-account` in the CLI for Google multi-account profiles (`/u/<N>/app`).

---

## Privacy & Security / 隐私与安全

- Runs strictly on loopback (`127.0.0.1:14330` gateway + token-gated web console, `127.0.0.1:29329` Chromium CDP). Starts lazily only after sign-in or first request (writes no state file, binds no port, and runs no probes before sign-in).
- Requests no extra Magpie permissions and reads no browser cookies; local state is stored with mode `0600`.

## Source & Development / 源码与本地构建

- **Repository**：[https://github.com/ronert2640/gemini_web_mcp](https://github.com/ronert2640/gemini_web_mcp) (maintainer `ronert2640` / npm `arnoldluo`)
- **Issues**：[https://github.com/ronert2640/gemini_web_mcp/issues](https://github.com/ronert2640/gemini_web_mcp/issues)

```bash
node --test test/*.test.mjs
npm run pack:local
```
