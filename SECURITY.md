# Security Policy

## 1. Threat Model & Loopback-Only Boundary

`gwm` (`gemini-web-mcp`) is strictly designed as a **single-user, loopback-only local bridge** compiled into a single Rust binary (`gwm`).

- **Hard Loopback Binding**: Both the HTTP/SSE Gateway (`gwm gateway`) and the native Rust Chrome DevTools Protocol (CDP) engine (`gwm worker` / in-process `LocalCdpPool`) enforce loopback-only endpoints (`127.0.0.1`, `localhost`, or `::1`). Non-loopback bind hosts or CDP URLs are rejected at startup.
- **Anti-CSRF & DNS Rebinding Protection**: Every HTTP request is checked against an explicit `Host` allowlist (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`), and any request carrying a browser `Origin` header is rejected with `403`.
- **Constant-Time Authentication**: All inference and catalog routes require a `32+` character ASCII bearer token validated via fixed-length SHA-256 constant-time comparison (`subtle::ConstantTimeEq`) via `Authorization: Bearer <token>`, `x-api-key` (Anthropic routes), or `x-goog-api-key` (Gemini routes).
- **Never Expose Publicly by Default**: Do not bind `gwm gateway` to `0.0.0.0` or reverse-proxy it onto a public network. For remote browser hosts, tunnel over authenticated SSH (`BatchMode=yes`, `IdentitiesOnly=yes`, `StrictHostKeyChecking=yes`) using `templates/worker.sh.example` + `templates/run-next.sh.example`.
- **Opt-In Hardened Remote MCP (`gwm remote-mcp`)**: If you explicitly expose MCP over a loopback tunnel (e.g., Tailscale/Cloudflare Tunnel/SSH), `gwm remote-mcp` enforces a 192-bit stealth path prefix checked first via fixed-length SHA-256 constant-time compare (returning empty `404` on all wrong paths before `Origin`/auth checks to prevent path-existence oracles), rejects browser `Origin` headers on the valid endpoint (`403`), enforces stateless HMAC-SHA256 TTL/scope/IP-bound `gwm1.` tokens, keys 5-failure/15-minute bounded per-IP Fail2Ban strictly on verified TCP peer IP (never trusting spoofable `X-Forwarded-For`), and runs an automatic idle watchdog.
- **Magpie Web login** uses the host’s sandboxed plugin service proxy. Only the dedicated login process on the configured loopback port accepts the sandbox’s opaque `Origin: null` for a WebSocket carrying the exact session token. The plugin writes a short-lived mode-0600 `page/session.js` for the frame, removes it on completion or cancellation, and excludes it from the package. Treat the Magpie plugin page URL as sensitive. The login service has no model or browser debugging routes.
- **Temporary Web Login Bridge (`gwm login --web` / `--tunnel`)**: Optional 15-minute auto-expiring interactive CDP screencast page protected by a one-time 192-bit cryptographic URL token, strict `Host` validation, mandatory same-host `Origin` verification on WebSocket upgrades (CSWSH defense), and bind restriction to loopback or explicit RFC1918/Tailscale/ULA addresses (rejecting `0.0.0.0` and public IPs). Magpie Web uses its existing port for sign-in. Public HTTPS login is the default for headless Linux CLI sessions; when using Cloudflare Quick Tunnel, `gwm` auto-downloads the official SHA-256-verified `cloudflared` binary into `$GWM_STATE_DIR/bin/cloudflared`, binds the local server strictly to `127.0.0.1`, allowlists ONLY the single ephemeral `*.trycloudflare.com` hostname for that session, verifies HTTPS reachability of the exact session page before returning the link, renders a phone-scannable terminal QR code, and kills the `cloudflared` process group via RAII immediately on login completion, timeout, or `SIGINT`/`SIGTERM`. An operator-configured HTTPS reverse proxy may instead use `GWM_LOGIN_PUBLIC_ORIGIN` and `GWM_LOGIN_WEB_PORT` to forward only the token-gated login and WebSocket paths while preserving Host/Origin; the private listener closes when the session ends.

## 2. No-Cookie-Extraction Rule

`gwm` **never** reads, decrypts, exports, or stores Google account cookies, Keychain secrets, passwords, or session tokens.

- Authentication is performed interactively by the human operator inside a dedicated Chromium profile (`gwm login`, coordinated via the cooperative login lease at `/run/gemini-console/approved` on Linux or `~/.local/state/gwm/login.lease` on macOS, plus exclusive `alpha-mcp.lock`).
- Native CDP automation (`rust/src/cdp.rs`) only navigates isolated tabs (`about:blank#gw-mcp-<uuid>` -> `https://gemini.google.com/app`), passively observes top-level document / `StreamGenerate` HTTP 429 and top-level sign-in redirects via `Network.enable` (never inspecting `Cookie` or `Set-Cookie` headers), verifies authentication state from visible DOM indicators, and aborts with `GW_NOT_AUTHENTICATED` if signed out.
- Health probes (`GET /health`, `GET /healthz`, and the Magpie plugin `gemini-web-mcp` on port `14330`) enforce **GW-MCP-03**: they inspect only `GET /json/version` and read-only `/proc/locks` slot lock state — never calling `/json/list`, attaching WebSockets to, or inspecting active task tabs.

## 3. Data Retention & Local Storage Hygiene

- **Temporary Chat, Regular Conversations, Native Tasks and Session Reuse**:
  - `mode="chat"` (`-chat`, `-high`, `-chat-high`, `-chat-med`, `-chat-low`) enables Gemini Web **Temporary Chat** before sending prompts. Per Google's Gemini Web policy, temporary chats may still be retained by Google for up to **72 hours** for abuse prevention and service operation.
  - `mode="task"` (`-task` or an explicit task default for fixed models) uses Gemini Web **Native Tasks**, which **persist in your Gemini conversation history** on Google's servers and are **never retried automatically** on transient errors.
  - Explicit `mode="regular"` or a `-regular` model alias creates a regular Gemini Web conversation saved in Gemini history. It requires a verified fixed-model and manual thinking-level selection and returns the bound conversation's `session_id`. Transient failures may restart a fresh window before the first send. After a send is attempted, recovery may only reopen the exact verified thread read-only within the original timeout and verify the submitted visible queries, selection and saved answer. Submitted turns are never automatically replayed.
  - `gemini-auto` explicitly selects Auto in Temporary Chat. The website decides the underlying model and effort. Fixed-model requests require the displayed selection to remain verifiable.
  - `mode="session"` (opt-in via `session_id` / `conversation_id` validated against `^/app/[a-zA-Z0-9_-]{8,128}$`) reuses an explicit persisted Gemini Web thread path. HTTP callers can also provide the verified `X-GW-Session-Id` receipt. It is returned only for successful regular or session requests. Native workers sharing a lock directory hold an exclusive thread lock through submission and target cleanup, rejecting overlapping writes with `GW_BUSY`.
- **Never Send Secrets**: Treat Gemini Web as an external untrusted third-party service. Do not send API keys, private keys, credentials, or regulated PII.
- **Private Local State**: `gwm init` enforces `0700` permissions on `GWM_STATE_DIR` and `GWM_CONFIG_DIR` and `0600` on `gateway.env`, `pace`, and durable task state (`tasks.json` + `tasks.lock`).
- **Prompt-Ref Sidecar (`--allow-prompt-ref` / `GWM_PROMPT_REF_DIR`)**: Opt-in only on trusted `/raw/` routes. The directory is validated without symlink dereferencing (`O_NOFOLLOW`, `0700`, owned by `getuid()`). Every sidecar file is opened with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, verified to be a regular file (`S_ISREG`), owned by `getuid()`, single-linked (`st_nlink == 1`), `<= 2 MiB`, verified against its SHA-256 digest, and unlinked immediately upon read. Fails closed with `400 GW_INVALID_REQUEST` when disabled.
- **No Unapproved Tool Execution (`EXECUTABLE = false`)**: `gwm` never executes local shell commands or file edits derived from model output. Optional `--tool-bridge` mode translates declared OpenAI/Anthropic schemas into `<client_tool_call>` XML for **client-side user approval only**; `gwm agents` (`gemini_delegate`) restricts inputs to explicit `0700` `inbox/` regular files (`O_NOFOLLOW`, `st_nlink == 1`, `<= 128 KiB`, zero NUL bytes).

## 4. Honest Accounting

`gwm` strictly reports `usage: null` (and `input_tokens: null` on Anthropic `POST /v1/messages/count_tokens`, with zero `usageMetadata` on Gemini routes) because Gemini Web does not expose authoritative token counts. It never fabricates or estimates fake billing tokens.

## 5. Unofficial Automation & Google Terms of Service Disclaimer

- `gwm` is an **independent, unofficial open-source project** and is not affiliated with, endorsed by, or supported by Google LLC.
- Automating a web interface may conflict with Google's Terms of Service or trigger anti-abuse defenses, CAPTCHA challenges (`/sorry/`), or HTTP 429 / account quota limits (`GW_WEB_LIMIT`).
- `gwm` **never** solves or bypasses CAPTCHAs or anti-bot challenges; when rate-limited (via passive `Network.enable` HTTP 429 or DOM banner), it immediately fails with `GW_WEB_LIMIT` and triggers a shared 60-second monotonic cooldown across all slots via `GWM_PACE_FILE` / `GW_PACE_FILE`. A confirmed top-level Gemini HTTP 403 returns `GW_WEB_BLOCKED` and stops automatic retries.
- You are solely responsible for ensuring your usage complies with applicable terms, organizational policies, and rate limits.

## 6. Reporting Vulnerabilities

If you discover a security issue (such as a loopback bypass, symlink traversal, prompt-ref validation bug, or credential leak), please report it privately to the maintainers rather than opening a public issue. Include reproduction steps, affected component (`rust` or `magpie-plugin`), and impact assessment.
