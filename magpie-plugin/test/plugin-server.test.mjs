import test, { after } from "node:test"
import assert from "node:assert/strict"
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { GwmPlugin } from "../index.mjs"
import { GwmPlugin as OpencodeGwmPlugin } from "../opencode.mjs"
import { DEFAULT_LOCAL_PORT, PROVIDER_ID, VIRTUAL_BASE_URL, bundledBinaryName, findGwmBinary } from "../lib/constants.mjs"
import { buildRemoteTargetUrl, parseAuthConfig, stopLocalService } from "../lib/auth.mjs"
import { startServer } from "../server.mjs"

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-thin-plugin-test-"))
after(async () => {
  await stopLocalService().catch(() => {})
  fs.rmSync(tmpDir, { recursive: true, force: true })
})

function sendRawHttp(port, rawPayload) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ host: "127.0.0.1", port })
    const chunks = []
    socket.on("connect", () => socket.write(rawPayload))
    socket.on("data", (c) => chunks.push(c))
    socket.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")))
    socket.on("error", reject)
  })
}

test("ESM entrypoints export ONLY GwmPlugin and package.json/UI manifest matches port 14330", async () => {
  const indexMod = await import("../index.mjs")
  const opencodeMod = await import("../opencode.mjs")
  assert.deepEqual(Object.keys(indexMod), ["GwmPlugin"])
  assert.deepEqual(Object.keys(opencodeMod), ["GwmPlugin"])
  assert.equal(GwmPlugin, OpencodeGwmPlugin)

  const hooks = await GwmPlugin({}, { disableWatch: true })
  assert.equal(hooks.auth.provider, PROVIDER_ID)

  const pkg = JSON.parse(fs.readFileSync(new URL("../package.json", import.meta.url), "utf8"))
  assert.equal(pkg.name, "gwm-magpie-plugin")
  assert.equal(pkg.magpie.options.port, 14330)
  assert.equal(DEFAULT_LOCAL_PORT, 14330)

  const panelHtml = fs.readFileSync(new URL("../panel/index.html", import.meta.url), "utf8")
  const bootJs = fs.readFileSync(new URL("../page/boot.js", import.meta.url), "utf8")
  assert.ok(panelHtml.includes("14330"))
  assert.ok(panelHtml.includes('data.service !== "gwm-magpie-plugin"'))
  assert.ok(bootJs.includes("const DEFAULT_PORT = 14330"))
  assert.ok(bootJs.includes('const EXPECTED_SERVICE = "gwm-magpie-plugin"'))
})

test("parseAuthConfig and buildRemoteTargetUrl normalize local, remote, /raw, and /v1 paths", () => {
  assert.equal(parseAuthConfig("local").mode, "local")
  assert.equal(parseAuthConfig("").mode, "local")
  assert.deepEqual(parseAuthConfig('{"baseUrl":"http://127.0.0.1:8765/","apiKey":"tok_123"}'), {
    mode: "remote",
    baseUrl: "http://127.0.0.1:8765",
    apiKey: "tok_123",
  })
  assert.equal(
    buildRemoteTargetUrl(`${VIRTUAL_BASE_URL}/chat/completions`, "http://127.0.0.1:8765"),
    "http://127.0.0.1:8765/v1/chat/completions",
  )
  assert.equal(
    buildRemoteTargetUrl(`${VIRTUAL_BASE_URL}/chat/completions`, "http://127.0.0.1:8765/raw"),
    "http://127.0.0.1:8765/raw/v1/chat/completions",
  )
  // Untrusted external origin MUST throw so remote Bearer token is never leaked
  assert.throws(() => buildRemoteTargetUrl("https://evil.example/v1/chat/completions", "http://127.0.0.1:8765"))
})

test("Thin server.mjs proxies API/SSE/health to upstream Rust gwm gateway with Host/Origin/UI-token protection", async () => {
  const upstreamCalls = []
  const mockRustGateway = http.createServer((req, res) => {
    const chunks = []
    req.on("data", (c) => chunks.push(c))
    req.on("end", () => {
      upstreamCalls.push({ method: req.method, url: req.url, auth: req.headers.authorization })
      if (req.url === "/health") {
        res.writeHead(200, { "Content-Type": "application/json" })
        res.end(JSON.stringify({ status: "ok", cdpReachable: true, totalSlots: 5, freeSlots: 5, busySlots: 0 }))
        return
      }
      if (req.url.startsWith("/v1/messages")) {
        res.writeHead(200, { "Content-Type": "application/json" })
        res.end(JSON.stringify({ id: "msg_1", type: "message", content: [{ type: "text", text: "from-rust" }], usage: null }))
        return
      }
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(
        JSON.stringify({
          id: "chatcmpl-1",
          choices: [{ message: { role: "assistant", content: "from-rust-chat" } }],
          usage: null,
        }),
      )
    })
  })
  await new Promise((r) => mockRustGateway.listen(0, "127.0.0.1", r))
  const mockUrl = `http://127.0.0.1:${mockRustGateway.address().port}`

  const dataDir = path.join(tmpDir, "srv-data")
  const svc = await startServer({ port: 0, dataDir, upstreamUrl: mockUrl })
  const base = `http://127.0.0.1:${svc.port}`
  const apiKey = svc.store.get().apiKey

  try {
    // 1. /health merges provider identity + upstream Rust health
    const h = await fetch(`${base}/health`)
    assert.equal(h.status, 200)
    const hJson = await h.json()
    assert.equal(hJson.service, PROVIDER_ID)
    assert.equal(hJson.cdpReachable, true)

    // 2. Host DNS-rebinding & evil Origin rejected with 403
    const badHost = await sendRawHttp(svc.port, "GET /health HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n")
    assert.ok(badHost.startsWith("HTTP/1.1 403"))
    const badOrigin = await fetch(`${base}/v1/models`, {
      headers: { Authorization: `Bearer ${apiKey}`, Origin: "https://evil.example" },
    })
    assert.equal(badOrigin.status, 403)

    // 3. GET / sends clickjacking defenses; /api/ui/* rejects Origin: null and requires X-UI-Token
    const homeRes = await fetch(`${base}/`)
    assert.equal(homeRes.status, 200)
    assert.equal(homeRes.headers.get("x-frame-options"), "SAMEORIGIN")
    assert.equal(homeRes.headers.get("content-security-policy"), "frame-ancestors 'self'")

    // Regression: Magpie sandboxed iframe (`CSP: sandbox allow-scripts`) sends Origin: null
    // CORS preflight OPTIONS without X-UI-Token before GET/POST /api/ui/*; must return 204 + ACAO: null
    // while GET/POST without X-UI-Token still fails closed with 403.
    const preflightUi = await fetch(`${base}/api/ui/status`, {
      method: "OPTIONS",
      headers: {
        Origin: "null",
        "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "content-type, x-ui-token, x-gwm-service-base",
      },
    })
    assert.equal(preflightUi.status, 204)
    assert.equal(preflightUi.headers.get("access-control-allow-origin"), "null")
    assert.ok((preflightUi.headers.get("access-control-allow-headers") || "").includes("X-UI-Token"))

    const nullOriginUi = await fetch(`${base}/api/ui/status`, {
      headers: { Origin: "null" },
    })
    assert.equal(nullOriginUi.status, 403)

    const unauthUi = await fetch(`${base}/api/ui/status`)
    assert.equal(unauthUi.status, 401)
    const authUi = await fetch(`${base}/api/ui/status`, { headers: { "X-UI-Token": svc.store.uiToken } })
    assert.equal(authUi.status, 200)
    assert.equal((await authUi.json()).models.length, 21)

    // 3b. /api/ui/settings rejects non-loopback cdpUrl, accepts loopback, and /api/ui/rotate-key rotates >=32 char key
    const badSettings = await fetch(`${base}/api/ui/settings`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-UI-Token": svc.store.uiToken },
      body: JSON.stringify({ cdpUrl: "http://8.8.8.8:9222" }),
    })
    assert.equal(badSettings.status, 400)

    const okSettings = await fetch(`${base}/api/ui/settings`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-UI-Token": svc.store.uiToken },
      body: JSON.stringify({ cdpUrl: "http://127.0.0.1:29229", slots: 4 }),
    })
    assert.equal(okSettings.status, 200)
    assert.equal((await okSettings.json()).settings.slots, 4)

    const badTestJson = await fetch(`${base}/api/ui/test`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-UI-Token": svc.store.uiToken },
      body: "{not-json",
    })
    assert.equal(badTestJson.status, 400)

    const rotRes = await fetch(`${base}/api/ui/rotate-key`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-UI-Token": svc.store.uiToken },
      body: "{}",
    })
    assert.equal(rotRes.status, 200)
    const rotData = await rotRes.json()
    assert.ok(rotData.apiKey.length >= 32)
    assert.notEqual(rotData.apiKey, apiKey)
    const currentApiKey = rotData.apiKey

    // 4. OpenAI & Anthropic routes forward to upstream Rust gateway and preserve usage: null
    const unauthApi = await fetch(`${base}/v1/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-high", messages: [{ role: "user", content: "hi" }] }),
    })
    assert.equal(unauthApi.status, 401)

    const chatRes = await fetch(`${base}/v1/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${currentApiKey}` },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-high", messages: [{ role: "user", content: "hi" }] }),
    })
    assert.equal(chatRes.status, 200)
    const chatData = await chatRes.json()
    assert.equal(chatData.choices[0].message.content, "from-rust-chat")
    assert.equal(chatData.usage, null)

    const anthRes = await fetch(`${base}/v1/messages`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "x-api-key": currentApiKey },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-high", max_tokens: 100, messages: [{ role: "user", content: "hi" }] }),
    })
    assert.equal(anthRes.status, 200)
    const anthData = await anthRes.json()
    assert.equal(anthData.content[0].text, "from-rust")
    assert.equal(anthData.usage, null)

    // 5. GwmPlugin local & remote modes both forward cleanly, local_proxy:false fails closed, and upstreamCalls observed
    const disabledPlugin = await GwmPlugin({}, { disableWatch: true, dataDir, local_proxy: false })
    const disabledLoaded = await disabledPlugin.auth.loader(() => ({ key: "local" }))
    const disabledRes = await disabledLoaded.fetch(
      new Request(`${VIRTUAL_BASE_URL}/chat/completions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: "gemini-4-carbon-task", messages: [{ role: "user", content: "hi" }] }),
      }),
    )
    assert.equal(disabledRes.status, 503)

    const plugin = await GwmPlugin({}, { disableWatch: true, dataDir, upstreamUrl: mockUrl })
    const models = await plugin.provider.models({})
    assert.equal(Object.keys(models).length, 21)

    const remoteLoaded = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: mockUrl, apiKey: "remote_tok" }),
    }))
    const rRes = await remoteLoaded.fetch(
      new Request(`${VIRTUAL_BASE_URL}/chat/completions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: "gemini-4-carbon-task", messages: [{ role: "user", content: "via remote" }] }),
      }),
    )
    assert.equal(rRes.status, 200)
    assert.equal((await rRes.json()).usage, null)
    assert.ok(upstreamCalls.some((c) => c.url === "/v1/chat/completions"))
    assert.ok(upstreamCalls.some((c) => c.url === "/v1/messages"))
    assert.ok(upstreamCalls.some((c) => c.url === "/health"))

    // Regression: Magpie local provider loader routes /v1/* through lossless /raw/v1/* so
    // Magpie-injected fields (max_tokens, stream_options) never trigger GW_INVALID_REQUEST.
    const localLoaded = await plugin.auth.loader(() => ({ key: "local" }))
    const localRes = await localLoaded.fetch(
      new Request(`${VIRTUAL_BASE_URL}/chat/completions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({
          model: "gemini-4-hydrogen-chat-low",
          max_tokens: 65536,
          stream: true,
          stream_options: { include_usage: true },
          messages: [{ role: "user", content: "via magpie local" }],
        }),
      }),
    )
    assert.equal(localRes.status, 200)
    assert.ok(
      upstreamCalls.some((c) => c.url === "/raw/v1/chat/completions"),
      "local Magpie loader must forward /v1/* to /raw/v1/* on Rust gwm gateway",
    )
  } finally {
    await svc.stop()
    await new Promise((r) => mockRustGateway.close(r))
  }
})

test("Mode 3 bundled binary discovery prefers bin/gwm-<platform>-<arch> and restores +x", () => {
  const tmpBin = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-bin-test-"))
  const binPath = path.join(tmpBin, bundledBinaryName())
  fs.writeFileSync(binPath, "#!/bin/sh\necho ok\n", { mode: 0o644 })
  const prevEnv = process.env.GWM_BIN
  delete process.env.GWM_BIN
  try {
    const resolved = findGwmBinary(null, { binDir: tmpBin })
    assert.equal(resolved, binPath)
    fs.accessSync(binPath, fs.constants.X_OK)
  } finally {
    if (prevEnv !== undefined) process.env.GWM_BIN = prevEnv
    fs.rmSync(tmpBin, { recursive: true, force: true })
  }
})

test("Web Login button, Magpie OAuth auto-binding, and live auth expiry monitoring", async () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-login-e2e-"))
  const dataDir = path.join(tmp, "data")
  const stateFile = path.join(tmp, "auth_state.txt")
  const finishFile = path.join(tmp, "finish_login.flag")
  const argvLog = path.join(tmp, "argv.log")
  fs.writeFileSync(stateFile, "unauthenticated")

  // Real loopback mock login server (HTTP + raw WS upgrade) to verify same-port HTTP/WS proxy
  const mockLoginToken = "a".repeat(48)
  const mockLoginServer = http.createServer((req, res) => {
    if (req.url === `/login/${mockLoginToken}`) {
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" })
      res.end(
        `<!doctype html><script>const TOKEN="${mockLoginToken}";const proto="ws:";const ws = new WebSocket(\`\${proto}//\${location.host}/ws/\${TOKEN}\`);</script><button>关闭链接</button>`,
      )
      return
    }
    res.writeHead(404)
    res.end("not found")
  })
  mockLoginServer.on("upgrade", (req, socket) => {
    if (req.url !== `/ws/${mockLoginToken}`) {
      socket.write("HTTP/1.1 404 Not Found\r\n\r\n")
      socket.destroy()
      return
    }
    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: mock-accept\r\n\r\nPING_FROM_UPSTREAM",
    )
    socket.end()
  })
  await new Promise((r) => mockLoginServer.listen(0, "127.0.0.1", r))
  const mockLoginPort = mockLoginServer.address().port

  const fakeGwm = path.join(tmp, "fake-gwm")
  fs.writeFileSync(
    fakeGwm,
    `#!/usr/bin/env node
const fs = require("fs");
const args = process.argv.slice(2);
const stateFile = ${JSON.stringify(stateFile)};
const finishFile = ${JSON.stringify(finishFile)};
fs.appendFileSync(${JSON.stringify(argvLog)}, JSON.stringify(args) + "\\n");
if (args[0] === "up") {
  process.stdout.write(JSON.stringify({ ok: true }) + "\\n");
  process.exit(0);
}
if (args[0] === "doctor") {
  const st = fs.readFileSync(stateFile, "utf8").trim();
  const authed = st === "authenticated" || st === "authenticated_hydrating";
  const hasEditor = st === "authenticated";
  const out = {
    ok: authed && hasEditor,
    checks: [
      { name: "cdp_probe", ok: true, detail: "reachable (Chrome/159.0)" },
      {
        name: "account_ui_probe",
        ok: authed && hasEditor,
        detail: JSON.stringify({
          authenticated: authed,
          has_editor: hasEditor,
          available_models: authed ? ["gemini-4-carbon", "gemini-4-hydrogen"] : [],
        }),
      },
    ],
  };
  process.stdout.write(JSON.stringify(out) + "\\n");
  process.exit(authed && hasEditor ? 0 : 1);
}
if (args[0] === "login") {
  const token = ${JSON.stringify(mockLoginToken)};
  process.stderr.write("gwm login:\\n  http://127.0.0.1:${mockLoginPort}/login/" + token + "\\n");
  const timer = setInterval(() => {
    if (fs.existsSync(finishFile)) {
      clearInterval(timer);
      fs.writeFileSync(stateFile, "authenticated");
      process.stdout.write(JSON.stringify({
        authenticated: true,
        already_authenticated: false,
        available_models: ["gemini-4-carbon", "gemini-4-hydrogen"],
      }) + "\\n");
      process.exit(0);
    }
  }, 40);
  setTimeout(() => {
    clearInterval(timer);
    process.stdout.write(JSON.stringify({ authenticated: false, cancelled: true }) + "\\n");
    process.exit(0);
  }, 8000);
}
`,
    { mode: 0o755 },
  )

  let simulateExpired = false
  const mockGw = http.createServer((req, res) => {
    if (req.url === "/health") {
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ ok: true, cdpReachable: true, totalSlots: 2, freeSlots: 2, busySlots: 0 }))
      return
    }
    if (simulateExpired) {
      res.writeHead(502, {
        "Content-Type": "application/json",
        "X-GW-Error-Tag": "GW_NOT_AUTHENTICATED",
      })
      res.end(JSON.stringify({ error: { code: "GW_NOT_AUTHENTICATED", message: "GW_NOT_AUTHENTICATED" } }))
      return
    }
    res.writeHead(200, { "Content-Type": "application/json" })
    res.end(JSON.stringify({ id: "ok", choices: [{ message: { role: "assistant", content: "hi" } }], usage: null }))
  })
  await new Promise((r) => mockGw.listen(0, "127.0.0.1", r))
  const mockUrl = `http://127.0.0.1:${mockGw.address().port}`

  const svc = await startServer({
    port: 0,
    cdpPort: 29998,
    dataDir,
    gwmBin: fakeGwm,
    upstreamUrl: mockUrl,
    disableAuthWatch: true,
  })
  const base = `http://127.0.0.1:${svc.port}`

  try {
    // 1. Console HTML & panel HTML contain Web Login, copy link, inline iframe, MCP config, and expiry markers
    const uiHtml = await (await fetch(`${base}/`)).text()
    const uiToken = JSON.parse(uiHtml.match(/const UI_TOKEN = ("[^"]+");/)[1])
    assert.ok(uiHtml.includes('id="webLoginBtn"') && uiHtml.includes("弹出网页登录"))
    assert.ok(uiHtml.includes('id="checkAuthBtn"') && uiHtml.includes("重新弹出网页登录"))
    assert.ok(uiHtml.includes('id="copyLoginUrlBtn"') && !uiHtml.includes('id="loginFrame"'))
    assert.ok(uiHtml.includes('id="copyMcpBtn"') && uiHtml.includes('id="mcpSnippet"'))
    const panelHtml = fs.readFileSync(new URL("../panel/index.html", import.meta.url), "utf8")
    assert.ok(panelHtml.includes("登录已失效") && panelHtml.includes("autologin=1"))

    // 1b. /api/ui/status returns bundled MCP config and caches Magpie same-port service base
    const magpieBase = "http://magpie.example:3430/_magpie/plugin/test123/_magpie/service/"
    const statusRes = await (
      await fetch(`${base}/api/ui/status`, {
        headers: { "X-UI-Token": uiToken, "X-GWM-Service-Base": magpieBase },
      })
    ).json()
    assert.equal(statusRes.mcp.command, fakeGwm)
    assert.deepEqual(statusRes.mcp.args, ["mcp"])

    // 2. Initial auth probe detects unauthenticated state
    const check1 = await (
      await fetch(`${base}/api/ui/check-auth`, {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-UI-Token": uiToken },
        body: "{}",
      })
    ).json()
    assert.equal(check1.auth.status, "unauthenticated")
    assert.equal(check1.auth.needsLogin, true)

    // 3. Clicking "弹出网页登录" returns Magpie same-port subpath URL (no extra open ports!) and proxies HTTP + WS
    const loginRes = await (
      await fetch(`${base}/api/ui/login`, {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-UI-Token": uiToken },
        body: JSON.stringify({ force: false, serviceBase: magpieBase }),
      })
    ).json()
    assert.equal(loginRes.ok, true)
    assert.equal(loginRes.url, `${magpieBase}login/${mockLoginToken}`)
    assert.equal(loginRes.proxyPath, `/login/${mockLoginToken}`)
    assert.equal(loginRes.auth.status, "logging_in")
    assert.equal(loginRes.auth.login.active, true)

    // 3b. Same-port HTTP /login/<token> proxies HTML with relative ../ws/ URL; wrong token gets 404
    const proxiedLoginHtml = await (await fetch(`${base}/login/${mockLoginToken}`)).text()
    assert.ok(proxiedLoginHtml.includes("关闭链接"))
    assert.ok(proxiedLoginHtml.includes('../ws/'), "proxied login page must rewrite WS URL to relative ../ws/")
    assert.equal((await fetch(`${base}/login/${"b".repeat(48)}`)).status, 404)

    // 3c. Same-port WebSocket UPGRADE /ws/<token> forwards bidirectionally; wrong token gets 404
    const wsOk = await new Promise((resolve, reject) => {
      const sock = net.connect(svc.port, "127.0.0.1")
      let buf = ""
      sock.on("connect", () => {
        sock.write(
          `GET /ws/${mockLoginToken} HTTP/1.1\r\nHost: 127.0.0.1:${svc.port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n`,
        )
      })
      sock.on("data", (d) => { buf += d.toString("utf8") })
      sock.on("end", () => resolve(buf))
      sock.on("error", reject)
    })
    assert.ok(wsOk.includes("101 Switching Protocols") && wsOk.includes("PING_FROM_UPSTREAM"))

    const wsBad = await new Promise((resolve, reject) => {
      const sock = net.connect(svc.port, "127.0.0.1")
      let buf = ""
      sock.on("connect", () => {
        sock.write(
          `GET /ws/${"b".repeat(48)} HTTP/1.1\r\nHost: 127.0.0.1:${svc.port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n`,
        )
      })
      sock.on("data", (d) => { buf += d.toString("utf8") })
      sock.on("end", () => resolve(buf))
      sock.on("error", reject)
    })
    assert.ok(wsBad.startsWith("HTTP/1.1 404"))

    // 4. User finishes Google sign-in and closes popup -> auth transitions to authenticated
    fs.writeFileSync(finishFile, "done")
    const doneSnap = await svc.authMonitor.waitForLoginCompletion()
    assert.equal(doneSnap.status, "authenticated")
    assert.equal(doneSnap.authenticated, true)
    assert.deepEqual(doneSnap.availableModels, ["gemini-4-carbon", "gemini-4-hydrogen"])

    const healthAuthed = await (await fetch(`${base}/health`)).json()
    assert.equal(healthAuthed.auth.status, "authenticated")
    assert.equal(healthAuthed.auth.authenticated, true)

    // 4b. Regression: slow VPS page hydration (`authenticated: true, has_editor: false`) must NOT false-alarm expired
    fs.writeFileSync(stateFile, "authenticated_hydrating")
    const hydratingSnap = await svc.authMonitor.probeAuthNow({ force: true })
    assert.equal(hydratingSnap.status, "authenticated")
    assert.equal(hydratingSnap.authenticated, true)
    fs.writeFileSync(stateFile, "authenticated")

    // 5. Upstream emits GW_NOT_AUTHENTICATED -> immediately flips plugin UI & panel to `expired`!
    simulateExpired = true
    const apiKey = svc.store.get().apiKey
    const failedChat = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${apiKey}` },
      body: JSON.stringify({ model: "gemini-4-hydrogen-chat-low", messages: [{ role: "user", content: "hi" }] }),
    })
    assert.equal(failedChat.status, 502)

    const healthExpired = await (await fetch(`${base}/health`)).json()
    assert.equal(healthExpired.auth.status, "expired")
    assert.equal(healthExpired.auth.authenticated, false)
    assert.equal(healthExpired.auth.needsLogin, true)

    // 6. Magpie native OAuth method[0] opens web login URL and resolves { type: "success", key: "local" }
    fs.rmSync(finishFile, { force: true })
    fs.writeFileSync(stateFile, "unauthenticated")
    const plugin = await GwmPlugin(
      {},
      { disableWatch: true, dataDir, gwmBin: fakeGwm, upstreamUrl: mockUrl, port: svc.port },
    )
    const oauthMethod = plugin.auth.methods[0]
    assert.equal(oauthMethod.type, "oauth")
    const authFlow = await oauthMethod.authorize()
    assert.equal(authFlow.method, "auto")
    assert.match(authFlow.url, /\/login\/a{48}$/)
    fs.writeFileSync(finishFile, "done")
    const cbRes = await authFlow.callback()
    assert.deepEqual(cbRes, { type: "success", key: "local" })

    // Regression: both `gwm doctor` and `gwm login` receive explicit `--cdp-url`,
    // `gwm up` runs automatically when CDP is offline, and known unauthenticated passes `--force`.
    const recordedArgvs = fs
      .readFileSync(argvLog, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line))
    const upCalls = recordedArgvs.filter((a) => a[0] === "up")
    const doctorCalls = recordedArgvs.filter((a) => a[0] === "doctor")
    const loginCalls = recordedArgvs.filter((a) => a[0] === "login")
    assert.ok(upCalls.length >= 1 && upCalls.every((a) => a.includes("--cdp-url")), "must auto-run `gwm up` when CDP offline")
    assert.ok(doctorCalls.length >= 1 && doctorCalls.every((a) => a.includes("--cdp-url")))
    assert.ok(loginCalls.length >= 2 && loginCalls.every((a) => a.includes("--cdp-url")))
    assert.ok(loginCalls[0].includes("--force"), "known unauthenticated state must pass --force for instant popup")
  } finally {
    await svc.stop()
    await new Promise((r) => mockGw.close(r))
    await new Promise((r) => mockLoginServer.close(r))
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})
