# Security Policy

## 1. Threat Model & Loopback-Only Boundary

`gwm` (`gemini-web-mcp`) is strictly designed as a **single-user, loopback-only local bridge**.

- **Hard Loopback Binding**: Both the HTTP/SSE Gateway (`gwm-gateway` / Rust `gwm gateway`) and the Chrome DevTools Protocol (CDP) driver (`worker.mjs`) enforce loopback-only endpoints (`127.0.0.1`, `localhost`, or `::1`). Non-loopback bind hosts or CDP URLs are rejected at startup.
- **Anti-CSRF & DNS Rebinding Protection**: Every HTTP request is checked against an explicit `Host` allowlist (`127.0.0.1:<port>`, `localhost:<port>`, `[::1]:<port>`), and any request carrying a browser `Origin` header is rejected with `403`.
- **Constant-Time Authentication**: All inference and catalog routes require a `32+` character ASCII bearer token validated with `hmac.compare_digest` (`Authorization: Bearer <token>` or `x-goog-api-key` on Gemini routes).
- **Never Expose Publicly**: Do not bind `gwm` to `0.0.0.0` or reverse-proxy it onto a public network. For remote browser hosts, always tunnel over authenticated SSH (`BatchMode=yes`, `IdentitiesOnly=yes`, `StrictHostKeyChecking=yes`).

## 2. No-Cookie-Extraction Rule

`gwm` **never** reads, decrypts, exports, or stores Google account cookies, passwords, or session tokens.

- Authentication is performed interactively by the human operator inside a dedicated Chromium profile (coordinated via the cooperative login lease lock at `/run/gemini-console/approved`).
- `worker.mjs` only navigates isolated tabs (`about:blank#gw-mcp-<uuid>` -> `https://gemini.google.com/app`), verifies authentication state from visible DOM indicators, and aborts with `GW_NOT_AUTHENTICATED` if signed out.
- The Magpie plugin (`gwm-magpie-plugin`, default local sidecar port `14330`) health probe (`GW-MCP-03`) inspects only `/json/version` and read-only `/proc/locks` slot lock state — it never attaches WebSockets to or inspects active task tabs.

## 3. Data Retention & Local Storage Hygiene

- **Temporary Chat vs. Native Tasks**:
  - `mode="chat"` (`-chat`, `-high`, `-chat-high`, `-chat-med`, `-chat-low`) enables Gemini Web **Temporary Chat** before sending prompts. Per Google's Gemini Web policy, temporary chats may still be retained by Google for up to **72 hours** for abuse prevention and service operation.
  - `mode="task"` (`-task` or bare model names on HTTP routes) uses Gemini Web **Native Tasks**, which **persist in your Gemini conversation history** on Google's servers.
- **Never Send Secrets**: Treat Gemini Web as an external untrusted third-party service. Do not send API keys, private keys, credentials, or regulated PII.
- **Private Local State**: `gwm-py init` enforces `0700` permissions on `GWM_STATE_DIR` and `GWM_CONFIG_DIR` and `0600` on `gateway.env` and `pace`.
- **Prompt-Ref Sidecar (`--allow-prompt-ref` / `GWM_PROMPT_REF_DIR`)**: Opt-in only on trusted `/raw/` routes, configured via either the `--allow-prompt-ref <dir>` CLI flag or the `GWM_PROMPT_REF_DIR` environment variable (the CLI flag takes precedence, and the feature stays disabled when neither is set). The directory itself is validated without symlink dereferencing (`O_NOFOLLOW`, `0700`, owned by `os.getuid()`). Every sidecar file is opened with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK`, verified to be a regular file (`S_ISREG`), owned by `os.getuid()`, single-linked (`st_nlink == 1`), `<= 2 MiB`, verified against its SHA-256 digest, and unlinked immediately upon read. When neither `--allow-prompt-ref` nor `GWM_PROMPT_REF_DIR` is set, bare `GW_PROMPT_REF:...` payloads fail closed with `400 GW_INVALID_REQUEST`.
- **No Unapproved Tool Execution**: `gwm` never executes local shell commands or file edits derived from model output. Optional `--function-tools` mode translates declared schemas for client-side approval only; `gemini_delegate` restricts inputs to explicit `0700` `inbox/` regular files (`<= 128 KiB`, no symlinks, no NUL bytes).

## 4. Honest Accounting

`gwm` strictly reports `usage: null` because Gemini Web does not expose authoritative token counts. It never fabricates or estimates fake billing tokens.

## 5. Unofficial Automation & Google Terms of Service Disclaimer

- `gwm` is an **independent, unofficial open-source project** and is not affiliated with, endorsed by, or supported by Google LLC.
- Automating a web interface may conflict with Google's Terms of Service or trigger anti-abuse defenses, CAPTCHA challenges (`/sorry/`), or HTTP 429 / account quota limits (`GW_WEB_LIMIT`).
- `gwm` **never** solves or bypasses CAPTCHAs or anti-bot challenges; when rate-limited, it immediately fails with `GW_WEB_LIMIT` and triggers a shared 60-second monotonic cooldown across all slots via `GWM_PACE_FILE` / `GW_PACE_FILE`.
- You are solely responsible for ensuring your usage complies with applicable terms, organizational policies, and rate limits.

## 6. Reporting Vulnerabilities

If you discover a security issue (such as a loopback bypass, symlink traversal, prompt-ref validation bug, or credential leak), please report it privately to the maintainers rather than opening a public issue. Include reproduction steps, affected component (`python`, `node`, `rust`, or `magpie-plugin`), and impact assessment.
