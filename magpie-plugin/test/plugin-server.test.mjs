import test, { after } from "node:test"
import assert from "node:assert/strict"
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { GwmPlugin } from "../index.mjs"
import { GwmPlugin as OpencodeGwmPlugin } from "../opencode.mjs"
import { DEFAULT_LOCAL_PORT, PROVIDER_ID, VIRTUAL_BASE_URL, workerErrorTag } from "../lib/constants.mjs"
import { buildRemoteTargetUrl, parseAuthConfig, stopLocalService } from "../lib/auth.mjs"
import { readStoredApiKey } from "../lib/store.mjs"
import { buildProtocolErrorResponse } from "../lib/translator.mjs"
import { startServer } from "../server.mjs"

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-plugin-server-test-"))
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

test("P0-1: ESM entrypoints export ONLY GwmPlugin and package.json manifest uses port 14330", async () => {
  const indexMod = await import("../index.mjs")
  const opencodeMod = await import("../opencode.mjs")
  assert.deepEqual(Object.keys(indexMod), ["GwmPlugin"])
  assert.deepEqual(Object.keys(opencodeMod), ["GwmPlugin"])
  assert.equal(indexMod.GwmPlugin, opencodeMod.GwmPlugin)
  assert.equal(GwmPlugin, OpencodeGwmPlugin)

  // Simulate Magpie/OpenCode plugin loader invoking every export as `await fn(input)`
  for (const [, fn] of Object.entries(indexMod)) {
    assert.equal(typeof fn, "function")
    const hooks = await fn({}, { disableWatch: true })
    assert.equal(hooks.auth.provider, PROVIDER_ID)
  }

  const pkg = JSON.parse(fs.readFileSync(new URL("../package.json", import.meta.url), "utf8"))
  assert.equal(pkg.name, "gwm-magpie-plugin")
  assert.equal(pkg.type, "module")
  assert.equal(pkg.main, "./opencode.mjs")
  assert.deepEqual(pkg.exports, { ".": "./index.mjs", "./server": "./opencode.mjs" })
  assert.equal(pkg.engines.node, ">=22")
  assert.equal(pkg.engines.magpie, ">=0.1.1340")
  assert.equal(pkg.magpie.options.slots, 5)
  assert.equal(pkg.magpie.options.cdp_port, 29229)
  assert.equal(pkg.magpie.options.port, 14330)
  assert.equal(pkg.magpie.page.service.port, 14330)
  assert.equal(DEFAULT_LOCAL_PORT, 14330)
  assert.equal(pkg.magpie.options.default_mode, "task")
  assert.equal(pkg.magpie.page.file, "page/index.html")
  assert.equal(pkg.magpie.panels[0].file, "panel/index.html")
  assert.ok(pkg.magpie.icon.startsWith("data:image/png;base64,"))

  // Verify panel/index.html and page/boot.js verify service === "gwm-magpie-plugin" and default to 14330
  const panelHtml = fs.readFileSync(new URL("../panel/index.html", import.meta.url), "utf8")
  const bootJs = fs.readFileSync(new URL("../page/boot.js", import.meta.url), "utf8")
  assert.ok(panelHtml.includes("14330"))
  assert.ok(panelHtml.includes('data.service !== "gwm-magpie-plugin"'))
  assert.ok(bootJs.includes("const DEFAULT_PORT = 14330"))
  assert.ok(bootJs.includes('const EXPECTED_SERVICE = "gwm-magpie-plugin"'))
  assert.ok(bootJs.includes("data?.service === EXPECTED_SERVICE"))
})

test("parseAuthConfig and buildRemoteTargetUrl handle local, remote, /raw, and /v1 normalization", () => {
  assert.equal(parseAuthConfig("local").mode, "local")
  assert.equal(parseAuthConfig("").mode, "local")
  assert.deepEqual(parseAuthConfig('{"baseUrl":"http://127.0.0.1:8765/","apiKey":"tok_123"}'), {
    mode: "remote",
    baseUrl: "http://127.0.0.1:8765",
    apiKey: "tok_123",
  })
  assert.deepEqual(parseAuthConfig("http://127.0.0.1:8765/raw secret_xyz"), {
    mode: "remote",
    baseUrl: "http://127.0.0.1:8765/raw",
    apiKey: "secret_xyz",
  })

  // P0-3 URL normalization cases
  assert.equal(
    buildRemoteTargetUrl(`${VIRTUAL_BASE_URL}/chat/completions`, "http://127.0.0.1:8765"),
    "http://127.0.0.1:8765/v1/chat/completions",
  )
  assert.equal(
    buildRemoteTargetUrl(`${VIRTUAL_BASE_URL}/chat/completions`, "http://127.0.0.1:8765/raw"),
    "http://127.0.0.1:8765/raw/v1/chat/completions",
  )
  assert.equal(
    buildRemoteTargetUrl(`${VIRTUAL_BASE_URL}/chat/completions`, "http://127.0.0.1:8765/v1"),
    "http://127.0.0.1:8765/v1/chat/completions",
  )
  assert.equal(
    buildRemoteTargetUrl("http://127.0.0.1:8765/chat/completions", "http://127.0.0.1:8765"),
    "http://127.0.0.1:8765/v1/chat/completions",
  )
  assert.equal(
    buildRemoteTargetUrl("http://127.0.0.1:8765/raw/responses", "http://127.0.0.1:8765/raw"),
    "http://127.0.0.1:8765/raw/v1/responses",
  )
})

test("GwmPlugin exposes full 21-model catalog, runs local mode with Request unpacking, and keeps honest usage: null", async () => {
  let usageCalled = false
  const magpieStub = {
    option: (_id, key) => ({ local_proxy: false, default_mode: "task", tool_bridge: false })[key],
    usage: () => {
      usageCalled = true
    },
  }
  const fakeDriver = {
    async runPrompt(prompt, opts) {
      return {
        text: `local:${opts.model}:${opts.mode}:${opts.effort}:${prompt}`,
        model: opts.model,
        effort: opts.effort,
        mode: opts.mode,
        slot: 1,
        usage: null,
      }
    },
  }
  const plugin = await GwmPlugin({ magpie: magpieStub }, { disableWatch: true, driver: fakeDriver })

  // config() & provider.models() expose all 21 models
  const cfg = {}
  await plugin.config(cfg)
  assert.equal(Object.keys(cfg.provider["gwm-magpie-plugin"].models).length, 21)
  const models = await plugin.provider.models({})
  assert.equal(Object.keys(models).length, 21)
  assert.ok(models["gemini-4-carbon-task"])
  assert.ok(models["gemini-4-neon-chat-med"])
  assert.ok(models["gemini-4-hydrogen-chat-low"])

  // Local loader executes request using Request object (P0-3) and NEVER fabricates magpie.usage()
  const loaded = await plugin.auth.loader(() => ({ key: "local" }))
  assert.equal(loaded.baseURL, VIRTUAL_BASE_URL)
  const reqObj = new Request(`${loaded.baseURL}/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      model: "gemini-4-carbon-chat-high",
      stream: false,
      messages: [{ role: "user", content: "hello local" }],
    }),
  })
  const res = await loaded.fetch(reqObj)
  assert.equal(res.status, 200)
  const data = await res.json()
  assert.equal(data.usage, null)
  assert.equal(data.choices[0].message.content, "local:gemini-4-carbon:chat:high:hello local")
  assert.equal(usageCalled, false, "magpie.usage MUST NOT be called with fabricated token counts")

  // P2-1: Invalid X-GW-Expect-Json header returns 400 in plugin fetch
  const badExpect = await loaded.fetch(`${loaded.baseURL}/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json", "x-gw-expect-json": "maybe" },
    body: JSON.stringify({
      model: "gemini-4-carbon-chat",
      stream: false,
      messages: [{ role: "user", content: "hi" }],
    }),
  })
  assert.equal(badExpect.status, 400)
  assert.equal(badExpect.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")
})

test("P0-3: GwmPlugin remote mode returns VIRTUAL_BASE_URL, inserts /v1 for bare and /raw URLs, and unpacks Request objects", async () => {
  const received = []
  const remoteServer = http.createServer((req, res) => {
    const chunks = []
    req.on("data", (c) => chunks.push(c))
    req.on("end", () => {
      received.push({
        method: req.method,
        url: req.url,
        auth: req.headers.authorization,
        custom: req.headers["x-test-hdr"],
        body: Buffer.concat(chunks).toString("utf8"),
      })
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ id: "remote-1", choices: [{ message: { content: "from-remote" } }], usage: null }))
    })
  })
  await new Promise((r) => remoteServer.listen(0, "127.0.0.1", r))
  const remotePort = remoteServer.address().port

  try {
    const plugin = await GwmPlugin({}, { disableWatch: true })

    // 1. Bare baseUrl (no /v1): loader returns VIRTUAL_BASE_URL and @ai-sdk calls `${loaded.baseURL}/chat/completions`
    const loadedBare = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: `http://127.0.0.1:${remotePort}`, apiKey: "gw_remote_secret" }),
    }))
    assert.equal(loadedBare.baseURL, VIRTUAL_BASE_URL)
    const res1 = await loadedBare.fetch(`${loadedBare.baseURL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon-task", messages: [{ role: "user", content: "hi remote" }] }),
    })
    assert.equal(res1.status, 200)
    assert.equal((await res1.json()).choices[0].message.content, "from-remote")
    assert.equal(received[0].url, "/v1/chat/completions")
    assert.equal(received[0].auth, "Bearer gw_remote_secret")

    // 2. /raw baseUrl + Fetch Request object with omitted init preserves method, headers, and body
    const loadedRaw = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: `http://127.0.0.1:${remotePort}/raw`, apiKey: "gw_raw_secret" }),
    }))
    assert.equal(loadedRaw.baseURL, VIRTUAL_BASE_URL)
    const reqObj = new Request(`${loadedRaw.baseURL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-test-hdr": "preserved" },
      body: JSON.stringify({ model: "gemini-4-carbon-task", messages: [{ role: "user", content: "via Request" }] }),
    })
    const res2 = await loadedRaw.fetch(reqObj)
    assert.equal(res2.status, 200)
    assert.equal(received[1].method, "POST")
    assert.equal(received[1].url, "/raw/v1/chat/completions")
    assert.equal(received[1].auth, "Bearer gw_raw_secret")
    assert.equal(received[1].custom, "preserved")
    assert.ok(received[1].body.includes("via Request"))
  } finally {
    await new Promise((r) => remoteServer.close(r))
  }
})

test("P1-2: magpie.option() overrides startup pluginOptions, syncs live driver settings, and restarts sidecar on port change", async () => {
  const dataDir = path.join(tmpDir, "p1-2-data")
  const runtimeDir = path.join(tmpDir, "p1-2-runtime")
  fs.mkdirSync(runtimeDir, { recursive: true })

  // Allocate two free ephemeral ports by briefly binding and closing servers.
  const getFreePort = async () => {
    const s = net.createServer()
    await new Promise((r) => s.listen(0, "127.0.0.1", r))
    const p = s.address().port
    await new Promise((r) => s.close(r))
    return p
  }
  const portA = await getFreePort()
  const portB = await getFreePort()

  const liveOpts = {
    local_proxy: true,
    port: portA,
    slots: 3,
    cdp_port: 29229,
    pace_sec: 1,
    default_mode: "chat",
  }
  const magpieStub = {
    option: (_id, key) => liveOpts[key],
  }

  try {
    // Startup pluginOptions disagree with live magpie.option() — live magpie.option() MUST win!
    const plugin = await GwmPlugin(
      { magpie: magpieStub },
      {
        disableWatch: true,
        local_proxy: false,
        default_mode: "task",
        slots: 1,
        port: portA,
        dataDir,
        runtimeDir,
        loginLeasePath: path.join(runtimeDir, "no-lease"),
      },
    )
    const loaded = await plugin.auth.loader(() => ({ key: "local" }))

    // Trigger local sidecar startup on portA
    const res1 = await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon", stream: false, messages: [{ role: "user", content: "" }] }),
    })
    assert.equal(res1.status, 400)
    // Verify default_mode from live magpie.option() ("chat") beat startup pluginOptions ("task")
    assert.equal(res1.headers.get("X-GW-Mode"), "chat")

    const healthA = await (await fetch(`http://127.0.0.1:${portA}/health`)).json()
    assert.equal(healthA.service, "gwm-magpie-plugin")
    assert.equal(healthA.totalSlots, 3)

    // Mutate live slots/cdp_port/pace_sec via magpie.option() -> must sync onto running sidecar driver!
    liveOpts.slots = 6
    liveOpts.cdp_port = 29333
    liveOpts.pace_sec = 4
    await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon", stream: false, messages: [{ role: "user", content: "" }] }),
    })
    const healthSynced = await (await fetch(`http://127.0.0.1:${portA}/health`)).json()
    assert.equal(healthSynced.totalSlots, 6)
    assert.equal(healthSynced.cdpUrl, "http://127.0.0.1:29333")

    // Mutate live port -> must restart sidecar on portB and stop portA!
    liveOpts.port = portB
    await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon", stream: false, messages: [{ role: "user", content: "" }] }),
    })
    const healthB = await (await fetch(`http://127.0.0.1:${portB}/health`)).json()
    assert.equal(healthB.port, portB)
    assert.equal(healthB.totalSlots, 6)
    await assert.rejects(fetch(`http://127.0.0.1:${portA}/health`))

    // P2-4: readStoredApiKey reads without rewriting state.json
    const statePath = path.join(dataDir, "state.json")
    const beforeMtime = fs.statSync(statePath).mtimeMs
    const key = readStoredApiKey(dataDir)
    assert.ok(key.startsWith("gwm_"))
    assert.equal(fs.statSync(statePath).mtimeMs, beforeMtime)
  } finally {
    await stopLocalService()
  }
})

test("P1-1: workerErrorTag enforces closed allowlist and buildProtocolErrorResponse rejects header injection", () => {
  assert.equal(workerErrorTag("GW_TIMEOUT"), "GW_TIMEOUT")
  assert.equal(workerErrorTag("web_limit"), "GW_WEB_LIMIT")
  assert.equal(workerErrorTag("GW_EVIL\r\nX-Injected: 1"), "GW_WORKER_FAILED")
  assert.equal(workerErrorTag("GW_ARBITRARY_UNICODE_\u2603"), "GW_WORKER_FAILED")

  const res = buildProtocolErrorResponse("chat", { tag: "GW_EVIL\r\nX-Injected: 1", message: "boom" })
  assert.equal(res.status, 502)
  assert.equal(res.headers.get("X-GW-Error-Tag"), "GW_WORKER_FAILED")
})

test("server.mjs enforces loopback security, P1-1 DoS resilience, P1-3 CORS, P2-4 empty Host, GW-MCP-03 /health, and disconnect abort", async () => {
  const dataDir = path.join(tmpDir, "srv-data")
  const runtimeDir = path.join(tmpDir, "srv-runtime")
  fs.mkdirSync(runtimeDir, { recursive: true })

  // Mock CDP endpoint to assert GW-MCP-03: /health ONLY touches /json/version.
  const cdpPaths = []
  const fakeCdp = http.createServer((req, res) => {
    cdpPaths.push(req.url)
    if (req.url === "/json/version") {
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ Browser: "Chrome/Mock", "Protocol-Version": "1.3" }))
      return
    }
    res.writeHead(500)
    res.end("GW-MCP-03 forbidden path")
  })
  await new Promise((r) => fakeCdp.listen(0, "127.0.0.1", r))
  const cdpPort = fakeCdp.address().port

  let abortedObserved = false
  let releaseSlow
  const slowStarted = new Promise((r) => {
    releaseSlow = r
  })

  const svc = await startServer({
    port: 0,
    cdpPort,
    dataDir,
    runtimeDir,
    paceSec: 0,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    heartbeatMs: 15,
  })
  // Inject a mock workerExecutor on the pool so we don't launch real Chrome.
  svc.driver.workerExecutor = async (req, signal) => {
    if (req.prompt === "HANG_FOR_ABORT") {
      releaseSlow()
      await new Promise((_res, rej) => {
        signal.addEventListener("abort", () => {
          abortedObserved = true
          rej(new Error("cancelled"))
        })
      })
    }
    return {
      status: "SUCCESS",
      model: req.model,
      effort: req.effort,
      response: `srv:${req.model}:${req.mode || "chat"}:${req.effort}:${req.prompt}`,
      usage: null,
    }
  }

  const base = `http://127.0.0.1:${svc.port}`
  const apiKey = svc.store.get().apiKey
  assert.ok(apiKey.startsWith("gwm_"))

  try {
    // 1. /health and /healthz strictly follow GW-MCP-03 (ONLY /json/version)
    const healthRes = await fetch(`${base}/health`)
    assert.equal(healthRes.status, 200)
    const health = await healthRes.json()
    assert.equal(health.ok, true)
    assert.equal(health.service, "gwm-magpie-plugin")
    assert.equal(health.cdpReachable, true)
    assert.equal(health.totalSlots, 5)
    assert.equal(health.freeSlots, 5)
    assert.deepEqual(cdpPaths, ["/json/version"])

    // P1-3: /health emits Access-Control-Allow-Origin for local Magpie origins (e.g. http://127.0.0.1:5173)
    const healthCors = await fetch(`${base}/health`, {
      headers: { Origin: "http://127.0.0.1:5173" },
    })
    assert.equal(healthCors.status, 200)
    assert.equal(healthCors.headers.get("access-control-allow-origin"), "http://127.0.0.1:5173")
    const healthOpts = await fetch(`${base}/health`, {
      method: "OPTIONS",
      headers: { Origin: "http://localhost:3456" },
    })
    assert.equal(healthOpts.status, 204)
    assert.equal(healthOpts.headers.get("access-control-allow-origin"), "http://localhost:3456")

    // P1-3: /api/ui/status with valid X-UI-Token + Origin emits Access-Control-Allow-Origin
    const uiCors = await fetch(`${base}/api/ui/status`, {
      headers: { Origin: "http://127.0.0.1:5173", "X-UI-Token": svc.store.uiToken },
    })
    assert.equal(uiCors.status, 200)
    assert.equal(uiCors.headers.get("access-control-allow-origin"), "http://127.0.0.1:5173")

    // P1-1: Unauthenticated malformed URL & bad percent-encoding do NOT crash server!
    const badUrlRaw = await sendRawHttp(svc.port, `GET //[::1 HTTP/1.1\r\nHost: 127.0.0.1:${svc.port}\r\nConnection: close\r\n\r\n`)
    assert.ok(badUrlRaw.startsWith("HTTP/1.1 400 "), `expected 400, got: ${badUrlRaw.slice(0, 80)}`)

    const badPctRes = await fetch(`${base}/v1beta/models/%E0%A4%A:generateContent`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: "{}",
    })
    assert.equal(badPctRes.status, 400)
    assert.equal(badPctRes.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")

    // P2-4: Empty Host header rejected with 403 on loopback
    const emptyHostRaw = await sendRawHttp(svc.port, "GET /health HTTP/1.0\r\nConnection: close\r\n\r\n")
    assert.ok(emptyHostRaw.startsWith("HTTP/1.1 403 "), `expected 403 for missing Host, got: ${emptyHostRaw.slice(0, 80)}`)

    // Server is still healthy after malformed requests
    assert.equal((await fetch(`${base}/health`)).status, 200)

    // 2. /health.svg returns 1x1 SVG
    const svgRes = await fetch(`${base}/health.svg`)
    assert.equal(svgRes.status, 200)
    assert.match(svgRes.headers.get("content-type"), /image\/svg\+xml/)

    // 3. Untrusted Origin rejected (403)
    const badOrigin = await fetch(`${base}/v1/models`, {
      headers: { Origin: "https://evil.example", Authorization: `Bearer ${apiKey}` },
    })
    assert.equal(badOrigin.status, 403)

    // 4. Unauthorized API call rejected (401 + X-GW-Error-Tag)
    const unauth = await fetch(`${base}/v1/models`)
    assert.equal(unauth.status, 401)
    assert.equal(unauth.headers.get("X-GW-Error-Tag"), "GW_UNAUTHORIZED")

    // 5. Authorized /v1/models returns 21 models
    const modelsRes = await fetch(`${base}/v1/models`, {
      headers: { Authorization: `Bearer ${apiKey}` },
    })
    assert.equal(modelsRes.status, 200)
    assert.equal((await modelsRes.json()).data.length, 21)

    // 6. /raw/v1/chat/completions strips boilerplate verbatim and returns honest usage: null
    const rawRes = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { Authorization: `Bearer ${apiKey}`, "Content-Type": "application/json" },
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        messages: [
          { role: "system", content: "HARNESS SYSTEM BOILERPLATE" },
          { role: "user", content: "VERBATIM_PROMPT" },
        ],
      }),
    })
    assert.equal(rawRes.status, 200)
    const rawBody = await rawRes.json()
    assert.equal(rawBody.usage, null)
    assert.equal(rawBody.choices[0].message.content, "srv:gemini-4-carbon:task:default:VERBATIM_PROMPT")

    // 7. Gemini streamGenerateContent suppresses keepalive & accepts x-goog-api-key
    const gemRes = await fetch(`${base}/v1beta/models/gemini-4-neon-chat-med:streamGenerateContent?alt=sse`, {
      method: "POST",
      headers: { "x-goog-api-key": apiKey, "Content-Type": "application/json" },
      body: JSON.stringify({
        contents: [{ role: "user", parts: [{ text: "hello gem" }] }],
      }),
    })
    assert.equal(gemRes.status, 200)
    const gemText = await gemRes.text()
    assert.equal(gemText.includes(": keepalive"), false)
    assert.ok(gemText.includes("srv:gemini-4-neon:chat:medium:hello gem"))

    // 8. Console UI + /api/ui/status requires X-UI-Token
    assert.equal((await fetch(`${base}/api/ui/status`)).status, 401)
    const uiStatus = await fetch(`${base}/api/ui/status`, {
      headers: { "X-UI-Token": svc.store.uiToken },
    })
    assert.equal(uiStatus.status, 200)
    const uiData = await uiStatus.json()
    assert.equal(uiData.ok, true)
    assert.equal(uiData.pool.cdpReachable, true)

    // 8b. OpenAI Responses + Anthropic Messages + X-GW-Expect-Json / X-GW-Timeout-Sec headers
    let capturedReq = null
    const origExec = svc.driver.workerExecutor
    svc.driver.workerExecutor = async (req, signal) => {
      capturedReq = req
      return origExec(req, signal)
    }
    const respApi = await fetch(`${base}/v1/responses`, {
      method: "POST",
      headers: {
        Authorization: `Bearer ${apiKey}`,
        "Content-Type": "application/json",
        "X-GW-Expect-Json": "1",
        "X-GW-Timeout-Sec": "42",
      },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-low", stream: false, input: "json please" }),
    })
    assert.equal(respApi.status, 200)
    assert.equal(capturedReq.expect_json_object, true)
    assert.equal(capturedReq.timeout_sec, 42)
    assert.equal((await respApi.json()).usage, null)

    // P2-1: X-GW-Expect-Json: 0 explicitly passes expect_json_object: false, and invalid value returns 400
    const optOutRes = await fetch(`${base}/v1/responses`, {
      method: "POST",
      headers: {
        Authorization: `Bearer ${apiKey}`,
        "Content-Type": "application/json",
        "X-GW-Expect-Json": "0",
      },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-low", stream: false, input: "plain text" }),
    })
    assert.equal(optOutRes.status, 200)
    assert.equal(capturedReq.expect_json_object, false)

    const badExpectHdr = await fetch(`${base}/v1/responses`, {
      method: "POST",
      headers: {
        Authorization: `Bearer ${apiKey}`,
        "Content-Type": "application/json",
        "X-GW-Expect-Json": "invalid_bool",
      },
      body: JSON.stringify({ model: "gemini-4-carbon-chat-low", stream: false, input: "x" }),
    })
    assert.equal(badExpectHdr.status, 400)
    assert.equal(badExpectHdr.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")

    const anthApi = await fetch(`${base}/v1/messages`, {
      method: "POST",
      headers: { "x-api-key": apiKey, "Content-Type": "application/json" },
      body: JSON.stringify({
        model: "gemini-4-hydrogen-task",
        stream: false,
        messages: [{ role: "user", content: "anth msg" }],
      }),
    })
    assert.equal(anthApi.status, 200)
    assert.equal((await anthApi.json()).usage, null)
    svc.driver.workerExecutor = origExec

    // 9. Client disconnect aborts in-flight worker promptly
    const reqAc = new AbortController()
    const hanging = fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { Authorization: `Bearer ${apiKey}`, "Content-Type": "application/json" },
      body: JSON.stringify({
        model: "gemini-4-hydrogen-chat",
        stream: true,
        messages: [{ role: "user", content: "HANG_FOR_ABORT" }],
      }),
      signal: reqAc.signal,
    }).catch(() => {})
    await slowStarted
    reqAc.abort()
    await hanging
    await new Promise((r) => setTimeout(r, 80))
    assert.equal(abortedObserved, true, "disconnecting HTTP client must abort active worker")
  } finally {
    await svc.stop()
    await new Promise((r) => fakeCdp.close(r))
  }
})

test("E2E P1-03/P1-04/P1-05/P1-06/P2-02: server.mjs & GwmPlugin enforce TaskDedup, GW_PROMPT_REF 400, /raw/ multi-turn system preservation, surrogate-safe SSE, -chat effort rejection, and X-GW-Timeout-Sec validation", async () => {
  const dataDir = path.join(tmpDir, "e2e-audit-data")
  const runtimeDir = path.join(tmpDir, "e2e-audit-runtime")
  fs.mkdirSync(runtimeDir, { recursive: true })

  let serverDriverCalls = 0
  let lastServerReq = null
  let releaseServerTask = null

  const svc = await startServer({
    port: 0,
    dataDir,
    runtimeDir,
    paceSec: 0,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    heartbeatMs: 0,
  })
  svc.driver.workerExecutor = async (req) => {
    serverDriverCalls += 1
    lastServerReq = req
    if (req.prompt === "DEDUP_CONCURRENT_SERVER") {
      await new Promise((resolve) => {
        releaseServerTask = resolve
      })
    }
    if (req.prompt === "EMOJI_SSE") {
      return {
        status: "SUCCESS",
        model: req.model,
        effort: req.effort,
        response: "a".repeat(511) + "🙂",
        usage: null,
      }
    }
    return {
      status: "SUCCESS",
      model: req.model,
      effort: req.effort,
      response: `ok:${req.prompt}`,
      usage: null,
    }
  }

  const base = `http://127.0.0.1:${svc.port}`
  const apiKey = svc.store.get().apiKey
  const authHdrs = { Authorization: `Bearer ${apiKey}`, "Content-Type": "application/json" }

  try {
    // 1. P1-03: Concurrent identical mode="task" calls on server.mjs execute driver ONCE!
    const reqInit = {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        messages: [{ role: "user", content: "DEDUP_CONCURRENT_SERVER" }],
      }),
    }
    const f1 = fetch(`${base}/v1/chat/completions`, reqInit)
    const f2 = fetch(`${base}/v1/chat/completions`, reqInit)
    while (!releaseServerTask) await new Promise((r) => setTimeout(r, 5))
    releaseServerTask()
    const [r1, r2] = await Promise.all([f1, f2])
    assert.equal(r1.status, 200)
    assert.equal(r2.status, 200)
    assert.equal(serverDriverCalls, 1, "concurrent identical native task calls MUST invoke driver ONCE")

    // 2. P1-03: GW_PROMPT_REF: on /raw/ fails closed with 400 (driver not called)
    const callsBeforeRef = serverDriverCalls
    const refRes = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        messages: [{ role: "user", content: "GW_PROMPT_REF:abc:def" }],
      }),
    })
    assert.equal(refRes.status, 400)
    assert.equal(refRes.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")
    assert.equal(serverDriverCalls, callsBeforeRef)

    // 3. P1-04: Multi-turn /raw/ preserves `system: KEEP` and all roles verbatim
    const multiRawRes = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-chat",
        stream: false,
        messages: [
          { role: "system", content: "KEEP" },
          { role: "user", content: "a" },
          { role: "assistant", content: "b" },
          { role: "user", content: "c" },
        ],
      }),
    })
    assert.equal(multiRawRes.status, 200)
    assert.ok(lastServerReq.prompt.includes("role=system>>>\nKEEP\n"))
    assert.ok(lastServerReq.prompt.includes("role=assistant>>>\nb\n"))

    // 4. P1-05: Surrogate-safe SSE over HTTP for "a".repeat(511) + "🙂"
    const emojiRes = await fetch(`${base}/v1/chat/completions`, {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-chat",
        stream: true,
        messages: [{ role: "user", content: "EMOJI_SSE" }],
      }),
    })
    assert.equal(emojiRes.status, 200)
    const emojiSse = await emojiRes.text()
    assert.equal(emojiSse.isWellFormed(), true)
    let assembled = ""
    for (const frame of emojiSse.split("\n\n").filter(Boolean)) {
      if (!frame.startsWith("data: ") || frame === "data: [DONE]") continue
      const parsed = JSON.parse(frame.slice("data: ".length))
      const c = parsed.choices?.[0]?.delta?.content
      if (typeof c === "string") {
        assert.equal(c.isWellFormed(), true)
        assembled += c
      }
    }
    assert.equal(assembled, "a".repeat(511) + "🙂")

    // 5. P1-06: -chat + low/medium & empty effort "" rejected 400
    for (const payload of [
      { model: "gemini-4-carbon-chat", reasoning_effort: "low", messages: [{ role: "user", content: "x" }] },
      { model: "gemini-4-carbon-chat", reasoning_effort: "medium", messages: [{ role: "user", content: "x" }] },
      { model: "gemini-4-carbon", reasoning_effort: "", messages: [{ role: "user", content: "x" }] },
    ]) {
      const badEffort = await fetch(`${base}/v1/chat/completions`, {
        method: "POST",
        headers: authHdrs,
        body: JSON.stringify(payload),
      })
      assert.equal(badEffort.status, 400)
      assert.equal(badEffort.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")
    }

    // 6. P2-02: Invalid X-GW-Timeout-Sec rejected 400 across protocols; oversized clamped to server ceiling
    for (const badTimeout of ["0", "-1", "1.5", "abc", ""]) {
      const badChat = await fetch(`${base}/v1/chat/completions`, {
        method: "POST",
        headers: { ...authHdrs, "X-GW-Timeout-Sec": badTimeout },
        body: JSON.stringify({ model: "gemini-4-carbon-chat", messages: [{ role: "user", content: "x" }] }),
      })
      assert.equal(badChat.status, 400, `expected 400 for X-GW-Timeout-Sec=${JSON.stringify(badTimeout)}`)
      assert.equal(badChat.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")

      const badAnth = await fetch(`${base}/v1/messages`, {
        method: "POST",
        headers: { "x-api-key": apiKey, "Content-Type": "application/json", "X-GW-Timeout-Sec": badTimeout },
        body: JSON.stringify({ model: "gemini-4-carbon-chat", messages: [{ role: "user", content: "x" }] }),
      })
      assert.equal(badAnth.status, 400)
      const anthErr = await badAnth.json()
      assert.equal(anthErr.type, "error")
      assert.equal(anthErr.error.type, "GW_INVALID_REQUEST")
    }

    // Valid oversized timeout clamps to server ceiling (state.timeoutSec === 600)
    const clampedRes = await fetch(`${base}/v1/chat/completions`, {
      method: "POST",
      headers: { ...authHdrs, "X-GW-Timeout-Sec": "99999" },
      body: JSON.stringify({ model: "gemini-4-carbon-chat", stream: false, messages: [{ role: "user", content: "clamp-check" }] }),
    })
    assert.equal(clampedRes.status, 200)
    assert.equal(lastServerReq.timeout_sec, svc.store.get().timeoutSec)

    // 7. GwmPlugin direct fetch: concurrent identical task calls coalesce via TaskDedup, and invalid X-GW-Timeout-Sec returns 400!
    let pluginCalls = 0
    let releasePlugin = null
    const plugin = await GwmPlugin(
      { magpie: { option: (_id, key) => ({ local_proxy: false, default_mode: "task" })[key] } },
      {
        disableWatch: true,
        driver: {
          async runPrompt(prompt, opts) {
            pluginCalls += 1
            await new Promise((resolve) => {
              releasePlugin = resolve
            })
            return { text: `plugin:${prompt}`, model: opts.model, effort: opts.effort, mode: opts.mode, usage: null }
          },
        },
      },
    )
    const loaded = await plugin.auth.loader(() => ({ key: "local" }))
    const pf1 = loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon-task", stream: false, messages: [{ role: "user", content: "PLUGIN_DEDUP" }] }),
    })
    const pf2 = loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon-task", stream: false, messages: [{ role: "user", content: "PLUGIN_DEDUP" }] }),
    })
    while (!releasePlugin) await new Promise((r) => setTimeout(r, 5))
    releasePlugin()
    const [pr1, pr2] = await Promise.all([pf1, pf2])
    assert.equal(pr1.status, 200)
    assert.equal(pr2.status, 200)
    assert.equal(pluginCalls, 1)

    const pluginBadTimeout = await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json", "x-gw-timeout-sec": "1.5" },
      body: JSON.stringify({ model: "gemini-4-carbon-chat", stream: false, messages: [{ role: "user", content: "hi" }] }),
    })
    assert.equal(pluginBadTimeout.status, 400)
    assert.equal(pluginBadTimeout.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")
  } finally {
    await svc.stop()
  }
})

test("R2-P1-01 & R2-P1-02 E2E: multi-turn /raw/ & system+user task dedup, mixed X-GW-Expect-Json, empty assistant 400, and Anthropic system whitespace", async () => {
  const dataDir = path.join(tmpDir, "r2-p1-e2e-data")
  const runtimeDir = path.join(tmpDir, "r2-p1-e2e-runtime")
  fs.mkdirSync(runtimeDir, { recursive: true })

  let calls = 0
  let releaseBarrier = null
  let barrierArmed = false
  const receivedPrompts = []

  const svc = await startServer({
    port: 0,
    dataDir,
    runtimeDir,
    paceSec: 0,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    heartbeatMs: 0,
  })
  svc.driver.workerExecutor = async (req) => {
    calls += 1
    receivedPrompts.push(req.prompt)
    if (barrierArmed) {
      barrierArmed = false
      await new Promise((resolve) => {
        releaseBarrier = resolve
      })
    }
    if (req.prompt.includes("MIXED_PROSE_MULTI")) {
      return { status: "SUCCESS", model: req.model, effort: req.effort, response: "plain prose reply", usage: null }
    }
    if (req.prompt.includes("MIXED_JSON_MULTI")) {
      return { status: "SUCCESS", model: req.model, effort: req.effort, response: '{"ok":true}', usage: null }
    }
    return {
      status: "SUCCESS",
      model: req.model,
      effort: req.effort,
      response: `exec#${calls}`,
      usage: null,
    }
  }

  const base = `http://127.0.0.1:${svc.port}`
  const apiKey = svc.store.get().apiKey
  const authHdrs = { Authorization: `Bearer ${apiKey}`, "Content-Type": "application/json" }

  try {
    // 1. Concurrent identical multi-turn /raw/v1/chat/completions + immediate retry -> 1 driver execution!
    const multiRawPayload = JSON.stringify({
      model: "gemini-4-carbon-task",
      stream: false,
      messages: [
        { role: "system", content: "KEEP" },
        { role: "user", content: "a" },
        { role: "assistant", content: "b" },
        { role: "user", content: "c" },
      ],
    })
    barrierArmed = true
    const m1 = fetch(`${base}/raw/v1/chat/completions`, { method: "POST", headers: authHdrs, body: multiRawPayload })
    const m2 = fetch(`${base}/raw/v1/chat/completions`, { method: "POST", headers: authHdrs, body: multiRawPayload })
    while (!releaseBarrier) await new Promise((r) => setTimeout(r, 5))
    releaseBarrier()
    releaseBarrier = null
    const [mr1, mr2] = await Promise.all([m1, m2])
    assert.equal(mr1.status, 200)
    assert.equal(mr2.status, 200)
    assert.equal(calls, 1, "concurrent identical multi-turn /raw/ task calls MUST invoke driver ONCE")
    assert.equal((await mr1.json()).choices[0].message.content, "exec#1")
    assert.equal((await mr2.json()).choices[0].message.content, "exec#1")
    // Immediate retry hits TaskDedup recent cache -> STILL 1 execution!
    const mr3 = await fetch(`${base}/raw/v1/chat/completions`, { method: "POST", headers: authHdrs, body: multiRawPayload })
    assert.equal(mr3.status, 200)
    assert.equal((await mr3.json()).choices[0].message.content, "exec#1")
    assert.equal(calls, 1, "immediate retry of identical multi-turn /raw/ task MUST reuse cached execution")
    assert.match(receivedPrompts[0], /<<<GW_MSG_([0-9a-f]{16}) role=system>>>\nKEEP\n<<<GW_END_\1>>>/)

    // 2. Ordinary non-raw system+user concurrent identical mode="task" -> 1 driver execution!
    const sysUserPayload = JSON.stringify({
      model: "gemini-4-carbon-task",
      stream: false,
      messages: [
        { role: "system", content: "SYS_RULES" },
        { role: "user", content: "hello task" },
      ],
    })
    barrierArmed = true
    const su1 = fetch(`${base}/v1/chat/completions`, { method: "POST", headers: authHdrs, body: sysUserPayload })
    const su2 = fetch(`${base}/v1/chat/completions`, { method: "POST", headers: authHdrs, body: sysUserPayload })
    while (!releaseBarrier) await new Promise((r) => setTimeout(r, 5))
    releaseBarrier()
    releaseBarrier = null
    const [sur1, sur2] = await Promise.all([su1, su2])
    assert.equal(sur1.status, 200)
    assert.equal(sur2.status, 200)
    assert.equal(calls, 2, "concurrent identical non-raw system+user task calls MUST invoke driver ONCE")
    assert.equal((await sur1.json()).choices[0].message.content, "exec#2")
    assert.equal((await sur2.json()).choices[0].message.content, "exec#2")

    // 3. Mixed X-GW-Expect-Json on multi-turn task coalesces cleanly (1 execution), and changed transcript runs fresh!
    const mixedProseBody = JSON.stringify({
      model: "gemini-4-carbon-task",
      stream: false,
      messages: [
        { role: "system", content: "KEEP" },
        { role: "user", content: "MIXED_PROSE_MULTI" },
        { role: "assistant", content: "ack" },
        { role: "user", content: "go" },
      ],
    })
    barrierArmed = true
    const mpPlain = fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { ...authHdrs, "X-GW-Expect-Json": "0" },
      body: mixedProseBody,
    })
    const mpJson = fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { ...authHdrs, "X-GW-Expect-Json": "1" },
      body: mixedProseBody,
    })
    while (!releaseBarrier) await new Promise((r) => setTimeout(r, 5))
    releaseBarrier()
    releaseBarrier = null
    const [mpPlainRes, mpJsonRes] = await Promise.all([mpPlain, mpJson])
    assert.equal(calls, 3, "mixed X-GW-Expect-Json on identical multi-turn task MUST coalesce onto 1 execution")
    assert.equal(mpPlainRes.status, 200)
    assert.equal((await mpPlainRes.json()).choices[0].message.content, "plain prose reply")
    assert.equal(mpJsonRes.status, 502)
    assert.equal(mpJsonRes.headers.get("X-GW-Error-Tag"), "GW_RESPONSE_INCOMPLETE")

    const mixedJsonBody = JSON.stringify({
      model: "gemini-4-carbon-task",
      stream: false,
      messages: [
        { role: "system", content: "KEEP" },
        { role: "user", content: "MIXED_JSON_MULTI" },
        { role: "assistant", content: "ack" },
        { role: "user", content: "go" },
      ],
    })
    barrierArmed = true
    const mj1 = fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { ...authHdrs, "X-GW-Expect-Json": "0" },
      body: mixedJsonBody,
    })
    const mj2 = fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { ...authHdrs, "X-GW-Expect-Json": "1" },
      body: mixedJsonBody,
    })
    while (!releaseBarrier) await new Promise((r) => setTimeout(r, 5))
    releaseBarrier()
    releaseBarrier = null
    const [mj1Res, mj2Res] = await Promise.all([mj1, mj2])
    assert.equal(calls, 4, "changed transcript triggers fresh execution and coalesces mixed X-GW-Expect-Json callers")
    assert.equal(mj1Res.status, 200)
    assert.equal(mj2Res.status, 200)
    assert.equal((await mj1Res.json()).choices[0].message.content, '{"ok":true}')
    assert.equal((await mj2Res.json()).choices[0].message.content, '{"ok":true}')

    // Changed transcript (user "c" -> "d") triggers fresh execution!
    const changedRes = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        messages: [
          { role: "system", content: "KEEP" },
          { role: "user", content: "a" },
          { role: "assistant", content: "b" },
          { role: "user", content: "d" },
        ],
      }),
    })
    assert.equal(changedRes.status, 200)
    assert.equal(calls, 5, "changed multi-turn transcript MUST execute fresh task")

    // 4. R2-P1-02: empty assistant on /raw/ NEVER silently drops KEEP -> rejected 400 before driver!
    const callsBeforeEmpty = calls
    const emptyAssistRes = await fetch(`${base}/raw/v1/chat/completions`, {
      method: "POST",
      headers: authHdrs,
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        messages: [
          { role: "system", content: "KEEP" },
          { role: "user", content: "a" },
          { role: "assistant", content: "" },
        ],
      }),
    })
    assert.equal(emptyAssistRes.status, 400)
    assert.equal(emptyAssistRes.headers.get("X-GW-Error-Tag"), "GW_INVALID_REQUEST")
    assert.equal(calls, callsBeforeEmpty, "driver MUST NOT be invoked for empty assistant turn")

    // 5. R2-P1-02: Anthropic multi-turn preserves exact `"  KEEP\n"` without trimming
    const anthRes = await fetch(`${base}/raw/v1/messages`, {
      method: "POST",
      headers: { "x-api-key": apiKey, "Content-Type": "application/json" },
      body: JSON.stringify({
        model: "gemini-4-carbon-task",
        stream: false,
        system: "  KEEP\n",
        messages: [
          { role: "user", content: "a" },
          { role: "assistant", content: "b" },
          { role: "user", content: "c" },
        ],
      }),
    })
    assert.equal(anthRes.status, 200)
    const anthPrompt = receivedPrompts[receivedPrompts.length - 1]
    assert.match(anthPrompt, /<<<GW_MSG_([0-9a-f]{16}) role=system>>>\n  KEEP\n\n<<<GW_END_\1>>>/)

    // 6. GwmPlugin direct fetch: concurrent identical multi-turn /raw/ task coalesces onto 1 driver call!
    let pluginCalls = 0
    let releasePlugin = null
    const plugin = await GwmPlugin(
      { magpie: { option: (_id, key) => ({ local_proxy: false, default_mode: "task" })[key] } },
      {
        disableWatch: true,
        driver: {
          async runPrompt(_prompt, opts) {
            pluginCalls += 1
            await new Promise((resolve) => {
              releasePlugin = resolve
            })
            return { text: `plugin-multi#${pluginCalls}`, model: opts.model, effort: opts.effort, mode: opts.mode, usage: null }
          },
        },
      },
    )
    const loaded = await plugin.auth.loader(() => ({ key: "local" }))
    const pMulti1 = loaded.fetch(`${VIRTUAL_BASE_URL}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: multiRawPayload,
    })
    const pMulti2 = loaded.fetch(`${VIRTUAL_BASE_URL}/raw/v1/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: multiRawPayload,
    })
    while (!releasePlugin) await new Promise((r) => setTimeout(r, 5))
    releasePlugin()
    const [pmr1, pmr2] = await Promise.all([pMulti1, pMulti2])
    assert.equal(pmr1.status, 200)
    assert.equal(pmr2.status, 200)
    assert.equal(pluginCalls, 1)
  } finally {
    await svc.stop()
  }
})
