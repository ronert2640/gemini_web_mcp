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

## Testing

```bash
node --test test/*.test.mjs
```
