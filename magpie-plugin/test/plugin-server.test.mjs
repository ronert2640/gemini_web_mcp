import test, { after } from "node:test"
import assert from "node:assert/strict"
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { GwmPlugin } from "../index.mjs"
import { GwmPlugin as OpencodeGwmPlugin } from "../opencode.mjs"
import { DEFAULT_LOCAL_PORT, PROVIDER_ID, VIRTUAL_BASE_URL } from "../lib/constants.mjs"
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
    assert.equal(homeRes.headers.get("x-frame-options"), "DENY")
    assert.equal(homeRes.headers.get("content-security-policy"), "frame-ancestors 'none'")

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
