import test, { after } from "node:test"
import assert from "node:assert/strict"
import fs from "node:fs"
import http from "node:http"
import os from "node:os"
import path from "node:path"
import { AgmPlugin, VIRTUAL_BASE_URL, parseAuthConfig } from "../index.mjs"
import { AgmPlugin as OpencodeAgmPlugin } from "../opencode.mjs"
import { startServer } from "../server.mjs"

const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "agm-plugin-server-test-"))
after(() => {
  fs.rmSync(tmpDir, { recursive: true, force: true })
})

test("package.json manifest and exports satisfy Magpie Option A contract", () => {
  const pkg = JSON.parse(fs.readFileSync(new URL("../package.json", import.meta.url), "utf8"))
  assert.equal(pkg.name, "agm-magpie-plugin")
  assert.equal(pkg.type, "module")
  assert.equal(pkg.main, "./opencode.mjs")
  assert.deepEqual(pkg.exports, { ".": "./index.mjs", "./server": "./opencode.mjs" })
  assert.equal(pkg.engines.node, ">=22")
  assert.equal(pkg.engines.magpie, ">=0.1.1340")
  assert.equal(pkg.magpie.options.slots, 5)
  assert.equal(pkg.magpie.options.cdp_port, 29229)
  assert.equal(pkg.magpie.options.port, 14329)
  assert.equal(pkg.magpie.options.default_mode, "task")
  assert.equal(pkg.magpie.page.file, "page/index.html")
  assert.equal(pkg.magpie.panels[0].file, "panel/index.html")
  assert.ok(pkg.magpie.icon.startsWith("data:image/png;base64,"))
  assert.equal(AgmPlugin, OpencodeAgmPlugin)
})

test("parseAuthConfig handles local and remote (JSON, URL+token, plain URL) credentials", () => {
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
})

test("AgmPlugin exposes full 21-model catalog and runs local mode with honest usage: null", async () => {
  let usageCalled = false
  const magpieStub = {
    option: (_id, key) => ({ local_proxy: false, default_mode: "task", tool_bridge: false })[key],
    usage: () => {
      usageCalled = true
    },
  }
  const fakeDriver = {
    async runPrompt(prompt, opts) {
      return { text: `local:${opts.model}:${opts.mode}:${opts.effort}:${prompt}`, model: opts.model, effort: opts.effort, mode: opts.mode, slot: 1, usage: null }
    },
  }
  const plugin = await AgmPlugin({ magpie: magpieStub }, { disableWatch: true, driver: fakeDriver })

  // config() & provider.models() expose all 21 models
  const cfg = {}
  await plugin.config(cfg)
  assert.equal(Object.keys(cfg.provider["agm-magpie-plugin"].models).length, 21)
  const models = await plugin.provider.models({})
  assert.equal(Object.keys(models).length, 21)
  assert.ok(models["gemini-4-carbon-task"])
  assert.ok(models["gemini-4-neon-chat-med"])
  assert.ok(models["gemini-4-hydrogen-chat-low"])

  // Local loader executes request and NEVER fabricates magpie.usage()
  const loaded = await plugin.auth.loader(() => ({ key: "local" }))
  assert.equal(loaded.baseURL, VIRTUAL_BASE_URL)
  const res = await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      model: "gemini-4-carbon-chat-high",
      stream: false,
      messages: [{ role: "user", content: "hello local" }],
    }),
  })
  assert.equal(res.status, 200)
  const data = await res.json()
  assert.equal(data.usage, null)
  assert.equal(data.choices[0].message.content, "local:gemini-4-carbon:chat:high:hello local")
  assert.equal(usageCalled, false, "magpie.usage MUST NOT be called with fabricated token counts")
})

test("AgmPlugin remote mode forwards to remote AGM gateway URL with Bearer token", async () => {
  const received = []
  const remoteServer = http.createServer((req, res) => {
    const chunks = []
    req.on("data", (c) => chunks.push(c))
    req.on("end", () => {
      received.push({
        method: req.method,
        url: req.url,
        auth: req.headers.authorization,
        body: Buffer.concat(chunks).toString("utf8"),
      })
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ id: "remote-1", choices: [{ message: { content: "from-remote" } }], usage: null }))
    })
  })
  await new Promise((r) => remoteServer.listen(0, "127.0.0.1", r))
  const remotePort = remoteServer.address().port

  try {
    const plugin = await AgmPlugin({}, { disableWatch: true })
    const loaded = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: `http://127.0.0.1:${remotePort}`, apiKey: "gw_remote_secret" }),
    }))
    const res = await loaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ model: "gemini-4-carbon-task", messages: [{ role: "user", content: "hi remote" }] }),
    })
    assert.equal(res.status, 200)
    const body = await res.json()
    assert.equal(body.usage, null)
    assert.equal(body.choices[0].message.content, "from-remote")
    assert.equal(received.length, 1)
    assert.equal(received[0].url, "/v1/chat/completions")
    assert.equal(received[0].auth, "Bearer gw_remote_secret")
  } finally {
    await new Promise((r) => remoteServer.close(r))
  }
})

test("server.mjs enforces loopback security, GW-MCP-03 /health isolation, /raw/ & Gemini routes, and disconnect abort", async () => {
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

  try {
    // 1. /health and /healthz strictly follow GW-MCP-03 (ONLY /json/version)
    const healthRes = await fetch(`${base}/health`)
    assert.equal(healthRes.status, 200)
    const health = await healthRes.json()
    assert.equal(health.ok, true)
    assert.equal(health.service, "agm-magpie-plugin")
    assert.equal(health.cdpReachable, true)
    assert.equal(health.totalSlots, 5)
    assert.equal(health.freeSlots, 5)
    assert.deepEqual(cdpPaths, ["/json/version"])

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
    assert.deepEqual(cdpPaths, ["/json/version", "/json/version"])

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
