# `gwm-magpie-plugin` — Thin Magpie Adapter for Rust `gwm`

Native Node/ESM Magpie plugin (`>=0.1.1340`, Node `>=22`) providing the Magpie provider manifest, sidebar Console UI (`127.0.0.1:14330`), and dual transport (`local` supervised Rust `gwm gateway` or `remote` SSH-tunneled `gwm gateway` forwarding).

All Chrome DevTools Protocol automation, cooperative `flock` slot pooling, live incremental SSE streaming, Anthropic `/v1/messages`, OpenAI Chat/Responses, Gemini SSE, `GW-MCP-03` health probing, and `--tool-bridge` synthesis are delegated directly to the single-binary Rust `gwm` executable — zero duplicated JS protocol/CDP logic.

## Magpie Configuration

```json
{
  "plugins": [
    {
      "spec": "/path/to/gemini_web_mcp/magpie-plugin",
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

## Standalone Console Proxy Mode

```bash
node server.mjs
```

Set `GWM_BIN=/path/to/gwm` if `gwm` is not in `~/.local/bin/gwm`, `./target/release/gwm`, or `PATH`.

## Why `gwm-magpie-plugin` (Difference vs `magpie-gemini-web`)

- **Real Chrome manual sign-in, zero cookie extraction**: Unlike `magpie-gemini-web` (reverse-engineered API / pasted cookies), `gwm-magpie-plugin` drives a dedicated local Chrome profile over loopback-only CDP using the bundled single-binary Rust `gwm` engine — no cookie reading or private API reverse engineering.
- **Built-in 1-click Web Login & live session expiry monitor**: Click **Sign in** in Magpie (or **弹出网页登录** in the Console UI / Provider Status panel) to pop open the temporary Google login page, auto-bind on close, and immediately warn when upstream returns `GW_NOT_AUTHENTICATED` or periodic probes detect expiry.
- **Bundled all-platform Rust binary**: Packaged with `bin/gwm-<platform>-<arch>` (Linux x64/arm64, macOS arm64/x64) so installing from the Magpie marketplace works offline with zero extra installs.
- **Shared quota notice**: Shares the same Google Gemini Web subscription quota pool as other Gemini Web providers.
- **Security & privacy disclosure**: Local console listens only on `127.0.0.1:14330`, requests only `providers:list`, never reads Magpie credential files or browser cookies, and writes state only to its own `0600` data directory.

## Testing & Local Packaging

```bash
node --test test/*.test.mjs
npm run pack:local   # bundles local Rust gwm binary into bin/ and creates .tgz
```
