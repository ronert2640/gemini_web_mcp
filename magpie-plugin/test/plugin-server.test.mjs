import test, { after } from "node:test"
import assert from "node:assert/strict"
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import os from "node:os"
import path from "node:path"
import { GwmPlugin } from "../index.mjs"
import { GwmPlugin as OpencodeGwmPlugin } from "../opencode.mjs"
import { DEFAULT_CDP_PORT, DEFAULT_LOCAL_PORT, DEFAULT_MODE, DEFAULT_MODELS, DEFAULT_TIMEOUT_SEC, PACKAGE_VERSION, PROVIDER_ID, PROVIDER_NAME, VIRTUAL_BASE_URL, bundledBinaryName, findGwmBinary } from "../lib/constants.mjs"
import { buildRemoteTargetUrl, parseAuthConfig, stopLocalService } from "../lib/auth.mjs"
import { AuthLoginManager } from "../lib/login-monitor.mjs"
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

  // Regression: Magpie auth.options only renders Off/On booleans; all options must be boolean + bilingual
  assert.deepEqual(
    hooks.auth.options.map((o) => o.key),
    ["local_proxy", "tool_bridge"],
  )
  for (const o of hooks.auth.options) {
    assert.equal(o.type, "boolean")
    assert.ok(o.label && o.labels?.zh, `option ${o.key} must have EN and ZH labels`)
    assert.ok(o.description && o.descriptions?.zh, `option ${o.key} must have EN and ZH descriptions`)
  }
  for (const m of hooks.auth.methods) {
    assert.ok(m.label && m.labels?.zh, `method ${m.label} must have EN and ZH labels`)
    for (const p of m.prompts || []) {
      assert.ok(p.message && p.messages?.zh, `prompt ${p.key} must have EN and ZH messages`)
    }
  }
  // Regression: fixed, Auto and saved-chat model IDs must have unique display names.
  assert.deepEqual(
    DEFAULT_MODELS.map((m) => m.id),
    ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", "gemini-auto", "gemini-4-carbon-regular", "gemini-4-neon-regular", "gemini-4-hydrogen-regular"],
  )
  assert.equal(DEFAULT_MODELS.find((m) => m.id === "gemini-auto").reasoning, false)
  for (const base of ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen"]) {
    assert.match(DEFAULT_MODELS.find(m => m.id === base).name, /Configured mode/)
    const regular = DEFAULT_MODELS.find((m) => m.id === `${base}-regular`)
    assert.equal(regular.baseModel, base)
    assert.equal(regular.reasoning, true)
    assert.match(regular.name, /saved/i)
  }
  const modelNames = DEFAULT_MODELS.map((m) => m.name)
  assert.equal(new Set(modelNames).size, modelNames.length, "DEFAULT_MODELS must have unique display names")

  const pkg = JSON.parse(fs.readFileSync(new URL("../package.json", import.meta.url), "utf8"))
  assert.equal(pkg.name, "@arnoldluo/gemini-web-mcp")
  assert.equal(pkg.version, PACKAGE_VERSION)
  assert.equal(pkg.publishConfig?.access, "public")
  assert.equal(pkg.magpie.name, "gemini-web-mcp")
  assert.equal(PROVIDER_ID, "gemini-web-mcp")
  assert.equal(PROVIDER_NAME, "gemini-web-mcp")
  assert.equal(pkg.magpie.page.service.port, 14332)
  assert.ok(pkg.files.includes("page/index.html") && pkg.files.includes("page/boot.js"))
  assert.equal(pkg.magpie.page.file, "page/index.html")
  assert.equal(pkg.magpie.panels, undefined, "must not register a dead CSP-blocked provider panel")
  assert.equal(pkg.magpie.permissions, undefined, "must not request unnecessary providers:list permission")
  assert.equal(pkg.magpie.options.port, 14330)
  assert.equal(DEFAULT_LOCAL_PORT, 14330)
  assert.equal(pkg.magpie.options.cdp_port, 29329)
  assert.equal(DEFAULT_CDP_PORT, 29329)
  assert.equal(pkg.magpie.options.default_mode, "regular")
  assert.equal(DEFAULT_MODE, "regular")
  assert.ok(pkg.magpie.summary.en.startsWith("Unofficial"), "EN summary must start with Unofficial")
  assert.ok(pkg.magpie.summary.zh.startsWith("非官方"), "ZH summary must start with 非官方")
  assert.ok(/windows/i.test(pkg.magpie.summary.en) && /windows/i.test(pkg.magpie.summary.zh), "summaries must note Windows unsupported")
  assert.ok(!/no ban risk/i.test(pkg.magpie.summary.en) && !pkg.magpie.summary.zh.includes("无封号风险"), "must not promise no ban risk")

  const readme = fs.readFileSync(new URL("../README.md", import.meta.url), "utf8")
  assert.ok(readme.includes("./docs/architecture.svg"), "README must embed architecture.svg at the top")
  assert.ok(fs.existsSync(new URL("../docs/architecture.svg", import.meta.url)))
  assert.ok(readme.includes("opencode-gemini-web-auth") && readme.includes("gemini-mcp-bridge"), "README must document differences vs existing Gemini Web entries")

  // Regression: repository root package.json stays in sync for Magpie GitHub topic discovery
  const rootPkgUrl = new URL("../../package.json", import.meta.url)
  if (fs.existsSync(rootPkgUrl)) {
    const rootPkg = JSON.parse(fs.readFileSync(rootPkgUrl, "utf8"))
    assert.equal(rootPkg.name, pkg.name)
    assert.equal(rootPkg.version, pkg.version)
    assert.equal(rootPkg.magpie?.name, pkg.magpie.name)
    assert.equal(rootPkg.magpie?.icon, pkg.magpie.icon)
    assert.deepEqual(rootPkg.magpie?.summary, pkg.magpie.summary)
    assert.ok(fs.existsSync(new URL(`../../${rootPkg.main.replace(/^\.\//, "")}`, import.meta.url)))
    assert.ok(fs.existsSync(new URL(`../../${rootPkg.exports["."].replace(/^\.\//, "")}`, import.meta.url)))
  }
})

test("Unsigned-in GwmPlugin load is strictly lazy: no state.json write, no port bind, no probes", async () => {
  const freshBase = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-lazy-init-"))
  const freshDataDir = path.join(freshBase, "gemini-web-mcp")
  const probeSrv = net.createServer()
  await new Promise((r) => probeSrv.listen(0, "127.0.0.1", r))
  const freePort = probeSrv.address().port
  await new Promise((r) => probeSrv.close(r))

  try {
    // Do NOT pass disableWatch — exercise the real default Magpie plugin init path!
    const hooks = await GwmPlugin({}, { dataDir: freshDataDir, port: freePort })
    const cfg = {}
    await hooks.config(cfg)
    for (const m of Object.values(cfg.provider[PROVIDER_ID].models)) {
      const efforts = m.id === "gemini-auto" ? [] : ["low", "medium", "high"]
      assert.deepEqual(Object.keys(m.variants ?? {}), efforts)
      for (const effort of efforts) assert.equal(m.variants[effort].reasoningEffort, effort)
    }
    assert.deepEqual(
      Object.keys(cfg.provider[PROVIDER_ID].models),
      ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", "gemini-auto", "gemini-4-carbon-regular", "gemini-4-neon-regular", "gemini-4-hydrogen-regular"],
    )
    assert.equal(Object.keys(await hooks.provider.models({})).length, 7)
    assert.deepEqual(await hooks.auth.loader(() => null), {})
    const usageUnsigned = await hooks.auth.usage(() => null)
    assert.equal(usageUnsigned.signIn, "expired")

    await new Promise((r) => setTimeout(r, 150))
    assert.equal(fs.existsSync(freshDataDir), false, "unsigned-in plugin load must NOT create dataDir/state.json")

    const checkSrv = net.createServer()
    await new Promise((resolve, reject) => {
      checkSrv.once("error", reject)
      checkSrv.listen(freePort, "127.0.0.1", resolve)
    })
    await new Promise((r) => checkSrv.close(r))
  } finally {
    await stopLocalService().catch(() => {})
    fs.rmSync(freshBase, { recursive: true, force: true })
  }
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
      upstreamCalls.push({ method: req.method, url: req.url, auth: req.headers.authorization, body: Buffer.concat(chunks).toString("utf8") })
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

    const preflightUi = await fetch(`${base}/api/ui/status`, {
      method: "OPTIONS",
      headers: {
        Origin: "null",
        "Access-Control-Request-Method": "POST",
        "Access-Control-Request-Headers": "content-type, x-ui-token",
      },
    })
    assert.equal(preflightUi.status, 204)
    assert.equal(preflightUi.headers.get("access-control-allow-origin"), "null")

    const nullOriginUi = await fetch(`${base}/api/ui/status`, {
      headers: { Origin: "null" },
    })
    assert.equal(nullOriginUi.status, 403)

    const unauthUi = await fetch(`${base}/api/ui/status`)
    assert.equal(unauthUi.status, 401)
    const authUi = await fetch(`${base}/api/ui/status`, { headers: { "X-UI-Token": svc.store.uiToken } })
    assert.equal(authUi.status, 200)
    assert.equal((await authUi.json()).models.length, 7)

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

    const plugin = await GwmPlugin({}, { disableWatch: true, port: svc.port, dataDir, upstreamUrl: mockUrl })
    const models = await plugin.provider.models({})
    assert.equal(Object.keys(models).length, 7)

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
          model: "gemini-4-hydrogen-regular",
          reasoning_effort: "medium",
          max_tokens: 65536,
          stream: true,
          stream_options: { include_usage: true },
          messages: [{ role: "user", content: "via magpie local" }],
        }),
      }),
    )
    assert.equal(localRes.status, 200)
    const regularCall = upstreamCalls.find((c) => c.url === "/raw/v1/chat/completions" && c.body.includes("via magpie local"))
    assert.ok(regularCall)
    assert.equal(JSON.parse(regularCall.body).model, "gemini-4-hydrogen-regular")
    assert.equal(JSON.parse(regularCall.body).reasoning_effort, "medium")
    assert.ok(
      upstreamCalls.some((c) => c.url === "/raw/v1/chat/completions"),
      "local Magpie loader must forward /v1/* to /raw/v1/* on Rust gwm gateway",
    )
    // This loader is reusing another host's listener. The saved switch is authoritative.
    for (const enabled of [false, true]) {
      svc.store.update({ toolBridge: enabled })
      for (const [api, extra, bridge] of [
        ["chat/completions", { tools: [{type:"function", function:{name:"lookup"}}] }, true],
        ["chat/completions", { messages: [{ role:"tool", tool_call_id:"c1", content:"result" }] }, true],
        ["responses", { input: [{ type:"function_call_output", call_id:"c1", output:"result" }] }, true],
        ["messages", { tools: [{ name:"lookup", input_schema:{} }] }, true],
        ["chat/completions", { tools: [], messages: [{role:"user", content:"tool_calls"}] }, false],
      ]) {
        const body = JSON.stringify({ model: "gemini-4-neon", temperature: 0.5, ...extra })
        const r = await localLoaded.fetch(VIRTUAL_BASE_URL + "/" + api, { method:"POST", body })
        await r.text()
        assert.equal(upstreamCalls.at(-1).url, (enabled && bridge ? "/text/v1/" : "/raw/v1/") + api)
        assert.equal(upstreamCalls.at(-1).body, body)
      }
    }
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

test("Web Login button, Magpie OAuth auto-binding, and live auth expiry monitoring", async t => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-login-e2e-"))
  const dataDir = path.join(tmp, "data")
  const stateFile = path.join(tmp, "auth_state.txt")
  const finishFile = path.join(tmp, "finish_login.flag")
  const argvLog = path.join(tmp, "argv.log")
  fs.writeFileSync(stateFile, "unauthenticated")

  const fakeGwm = path.join(tmp, "fake-gwm")
  fs.writeFileSync(
    fakeGwm,
    `#!/usr/bin/env node
const fs = require("fs");
const args = process.argv.slice(2);
const stateFile = ${JSON.stringify(stateFile)};
const finishFile = ${JSON.stringify(finishFile)};
fs.appendFileSync(${JSON.stringify(argvLog)}, JSON.stringify(args) + "\\n");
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
  fs.writeFileSync(${JSON.stringify(path.join(tmp, "login.pid"))}, String(process.pid));
  const token = "a".repeat(48);
  const port = args.includes("--web-port") ? args[args.indexOf("--web-port")+1] : "41234";
  const base = args.includes("--tunnel") ? "https://test-login.trycloudflare.com" : "http://127.0.0.1:" + port;
  process.stderr.write("gwm login:\\n  " + base + "/login/" + token.slice(0, 24));
  setTimeout(() => process.stderr.write(token.slice(24) + "\\n"), 30);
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
    dataDir,
    gwmBin: fakeGwm,
    upstreamUrl: mockUrl,
    disableAuthWatch: true,
  })
  const base = `http://127.0.0.1:${svc.port}`

  try {
    // 1. Console HTML & panel HTML contain Web Login button and expiry warning markers
    const uiHtml = await (await fetch(`${base}/`)).text()
    const uiToken = JSON.parse(uiHtml.match(/const UI_TOKEN = ("[^"]+");/)[1])
    assert.ok(uiHtml.includes('id="webLoginBtn"') && uiHtml.includes("弹出网页登录"))
    assert.ok(uiHtml.includes('id="checkAuthBtn"') && uiHtml.includes("重新弹出网页登录"))
    const panelHtml = fs.readFileSync(new URL("../panel/index.html", import.meta.url), "utf8")
    assert.ok(panelHtml.includes('_magpie/bridge.js'), "panel must load _magpie/bridge.js for Magpie hello handshake")
    assert.ok(panelHtml.includes("登录已失效") && panelHtml.includes("重新授权"))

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

    // 3. Clicking "弹出网页登录" returns popup URL and enters logging_in state
    const loginRes = await (
      await fetch(`${base}/api/ui/login`, {
        method: "POST",
        headers: { "Content-Type": "application/json", "X-UI-Token": uiToken },
        body: JSON.stringify({ force: false, tunnel: true }),
      })
    ).json()
    assert.equal(loginRes.ok, true)
    assert.match(loginRes.url, /^https:\/\/test-login\.trycloudflare\.com\/login\/a{48}$/)
    assert.equal(loginRes.auth.status, "logging_in")
    assert.equal(loginRes.auth.login.active, true)
    const publicHealth = await (await fetch(`${base}/health`)).json()
    assert.equal(publicHealth.auth.login.active, true)
    assert.equal(publicHealth.auth.login.url, null)

    // 4. User finishes Google sign-in and closes popup -> auth transitions to authenticated
    fs.writeFileSync(finishFile, "done")
    const doneSnap = await svc.authMonitor.waitForLoginCompletion()
    assert.equal(doneSnap.status, "authenticated")
    assert.equal(doneSnap.authenticated, true)
    assert.deepEqual(doneSnap.availableModels, ["gemini-4-carbon", "gemini-4-hydrogen"])

    // The console defaults to local login.
    fs.rmSync(finishFile, { force: true })
    const localLogin = await (await fetch(`${base}/api/ui/login`, {
      method: "POST",
      headers: { "Content-Type": "application/json", "X-UI-Token": uiToken },
      body: JSON.stringify({ force: true }),
    })).json()
    assert.match(localLogin.url, /^http:\/\/127\.0\.0\.1:41234\/login\/a{48}$/)
    fs.writeFileSync(finishFile, "done")
    assert.equal((await svc.authMonitor.waitForLoginCompletion()).authenticated, true)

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

    // Switching to Magpie must retire the tunnel, including when the user double-clicks.
    fs.rmSync(finishFile, { force: true })
    const monitor = svc.authMonitor
    const legacy = await monitor.startWebLogin({ force: true, tunnel: true })
    assert.match(legacy.url, /trycloudflare/)
    const oldPid = Number(fs.readFileSync(path.join(tmp, "login.pid"), "utf8"))
    const startPage = () => monitor.startWebLogin({ force: true, tunnel: false, pagePort: 14332 })
    const [first, repeat] = await Promise.all([startPage(), startPage()])
    assert.ok(first.ok && repeat.ok, first.error || repeat.error)
    assert.match(first.url, /^http:\/\/127\.0\.0\.1:14332\/login\/a{48}$/)
    assert.equal(repeat.url, first.url)
    assert.notEqual(first.alreadyRunning, repeat.alreadyRunning)
    assert.throws(() => process.kill(oldPid, 0), { code: "ESRCH" })
    fs.writeFileSync(finishFile, "done")
    await monitor.waitForLoginCompletion()

    const pageDir = path.join(tmp, "page")
    fs.mkdirSync(pageDir)
    // 6. Magpie native OAuth method[0] opens web login URL and resolves { type: "success", key: "local" }
    fs.rmSync(finishFile, { force: true })
    fs.writeFileSync(stateFile, "unauthenticated")
    const plugin = await GwmPlugin(
      {},
      { pageDir, disableWatch: true, dataDir, gwmBin: fakeGwm, upstreamUrl: mockUrl, port: svc.port },
    )
    assert.equal(plugin.auth.methods.filter(m => m.type === "oauth").length, 1)
    assert.doesNotMatch(JSON.stringify(plugin.auth.methods), /cloudflare/i)
    assert.doesNotMatch(fs.readFileSync(new URL("../ui/index.html", import.meta.url), "utf8"), /tunnelOpt|cloudflare/i)
    const oauthMethod = plugin.auth.methods[0]
    assert.equal(oauthMethod.type, "oauth")
    const authFlow = await oauthMethod.authorize()
    assert.equal(authFlow.method, "auto")
    assert.equal(authFlow.url, "?view=plugin-gemini-web-mcp")
    assert.equal((await oauthMethod.authorize()).url, authFlow.url)
    fs.writeFileSync(finishFile, "done")
    const cbRes = await authFlow.callback()
    assert.deepEqual(cbRes, { type: "success", key: "local" })

    // Regression: clicking "弹出网页登录" again while ALREADY authenticated (e.g. "Add another key" /
    // re-login / switch account) MUST still open a real Web Login popup URL (`--force`) instead of
    // silently returning an empty URL!
    fs.rmSync(finishFile, { force: true })
    const reAuthFlow = await oauthMethod.authorize()
    assert.equal(reAuthFlow.method, "auto")
    assert.equal(reAuthFlow.url, "?view=plugin-gemini-web-mcp")
    fs.writeFileSync(finishFile, "done")
    assert.deepEqual(await reAuthFlow.callback(), { type: "success", key: "local" })

    // Magpie Web reuses the parent address and binds only after the browser confirms login.
    const session = path.join(pageDir, "session.js")
    const embedded = await GwmPlugin({ magpie: { option: () => false } }, {
      disableWatch: true, dataDir, gwmBin: fakeGwm, upstreamUrl: mockUrl, port: svc.port,
      pageDir, web_url: "https://magpie.example:8443/?k=secret",
    })
    fs.rmSync(finishFile, { force: true })
    fs.writeFileSync(session, "stale")
    const pageFlow = await embedded.auth.methods[0].authorize()
    assert.equal(pageFlow.url, "https://magpie.example:8443/?view=plugin-gemini-web-mcp")
    assert.equal(fs.statSync(session).mode & 0o777, 0o600)
    assert.match(fs.readFileSync(session, "utf8"), /a{48}/)
    const args = fs.readFileSync(argvLog, "utf8").trim().split("\n").map(JSON.parse).filter(a => a[0] === "login").at(-1)
    assert.equal(args.includes("--tunnel"), false)
    assert.equal(args[args.indexOf("--web-port") + 1], "14332")
    fs.writeFileSync(finishFile, "done")
    assert.deepEqual(await pageFlow.callback(), { type: "success", key: "local" })
    assert.equal(fs.existsSync(session), false)

    // Cancelling another authorization must not bind the previously signed-in account.
    fs.rmSync(finishFile, { force: true })
    for (const abortFrom of ["console", "authorize", "callback"]) {
      const parent = new AbortController(), callback = new AbortController()
      const flow = await oauthMethod.authorize({}, { signal: parent.signal })
      const result = flow.callback(null, { signal: callback.signal })
      if (abortFrom === "console") await monitor.cancelWebLogin()
      else if (abortFrom === "authorize") parent.abort()
      else callback.abort()
      assert.equal((await result).type, "failed", abortFrom)
      assert.equal(monitor.getSnapshot().authenticated, true)
      assert.equal(fs.existsSync(session), false)
    }

    // 7. Native Magpie `auth.usage()` & `auth.action("clear-login")`:
    //    - When signed in: reports `signIn: "kept"` and exposes native "清除登录状态" card action.
    //    - When cleared or expired: reports `signIn: "expired"` + `SIGN_IN_GONE` error so Magpie
    //      automatically displays "Sign-in required" and its native "Sign in again" button.
    //    - And `auth.loader` translates upstream GW_NOT_AUTHENTICATED (502) into HTTP 401.
    const usageSignedIn = await plugin.auth.usage(() => ({ key: "local" }), {}, { asked: true })
    assert.equal(usageSignedIn.signIn, "kept")
    assert.ok(usageSignedIn.actions.some((a) => a.id === "clear-login" && a.labels?.zh === "清除登录状态"))

    const clear = t.mock.method(AuthLoginManager.prototype, "clearChromeLogin", async () => ({ ok: true, cdpCleared: false }))
    await assert.rejects(plugin.auth.action(() => ({ key: "local" }), {}, { id: "clear-login" }), /无法确认/)
    clear.mock.mockImplementation(async () => ({ ok: true, cdpCleared: true }))
    await assert.rejects(plugin.auth.action(() => ({ key: "https://example.invalid/v1 dummy" }), {}, { id: "clear-login" }), /remote/i)
    const clearRes = await plugin.auth.action(() => ({ key: "local" }), {}, { id: "clear-login" })
    assert.ok(clearRes.messages?.zh?.includes("清除"))
    fs.writeFileSync(stateFile, "unauthenticated")
    const usageExpired = await plugin.auth.usage(() => ({ key: "local" }), {}, { asked: true })
    assert.equal(usageExpired.signIn, "expired")
    assert.match(usageExpired.error, /sign-in has expired|sign in again/i)

    const loaded401 = await plugin.auth.loader(() => ({ key: "local" }))
    const res401 = await loaded401.fetch(
      new Request(`${VIRTUAL_BASE_URL}/chat/completions`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify({ model: "gemini-4-hydrogen-chat-low", messages: [{ role: "user", content: "hi" }] }),
      }),
    )
    assert.equal(res401.status, 401, "GW_NOT_AUTHENTICATED must map to HTTP 401 for Magpie lapsed detection")

    // 8. Regression: cancelling Magpie OAuth via AbortSignal immediately terminates gwm login (no lock leak!)
    fs.rmSync(finishFile, { force: true })
    const pidFile = path.join(tmp, "login.pid")
    fs.rmSync(pidFile, { force: true })
    const cancelFlow = await oauthMethod.authorize()
    assert.equal(cancelFlow.url, "?view=plugin-gemini-web-mcp")
    const loginPid = Number(fs.readFileSync(pidFile, "utf8").trim())
    assert.ok(Number.isInteger(loginPid) && loginPid > 0)
    const ac = new AbortController()
    const cbPromise = cancelFlow.callback(undefined, { signal: ac.signal })
    setTimeout(() => ac.abort(), 50)
    const cancelRes = await cbPromise
    assert.equal(cancelRes.type, "failed")
    // Verify the spawned login child process actually terminated (zero zombie/lock leak!)
    let alive = true
    for (let i = 0; i < 20; i++) {
      try {
        process.kill(loginPid, 0)
        await new Promise((r) => setTimeout(r, 30))
      } catch {
        alive = false
        break
      }
    }
    assert.equal(alive, false, "aborting OAuth must terminate gwm login process immediately")

    // Regression: both `gwm doctor` and `gwm login` receive explicit `--cdp-url`
    // (overriding any ~/.config/gwm/gateway.env), and clicking login while already
    // known unauthenticated/expired passes `--force` for instant popup startup.
    const recordedArgvs = fs
      .readFileSync(argvLog, "utf8")
      .trim()
      .split("\n")
      .map((line) => JSON.parse(line))
    const doctorCalls = recordedArgvs.filter((a) => a[0] === "doctor")
    const loginCalls = recordedArgvs.filter((a) => a[0] === "login")
    assert.ok(doctorCalls.length >= 1 && doctorCalls.every((a) => a.includes("--cdp-url")))
    assert.ok(loginCalls.length >= 2 && loginCalls.every((a) => a.includes("--cdp-url")))
    assert.ok(loginCalls[0].includes("--force"), "known unauthenticated state must pass --force for instant popup")
  } finally {
    await svc.stop()
    await new Promise((r) => mockGw.close(r))
    fs.rmSync(tmp, { recursive: true, force: true })
  }
})

test("DEFAULT_TIMEOUT_SEC is 3600 and GwmPlugin default fetch handles JSON, immediate SSE, null-body, and AbortSignal", async () => {
  assert.equal(DEFAULT_TIMEOUT_SEC, 3600)

  let releaseSecondChunk = null
  let headersRequestArrival = null
  let headersRequestClosed = null
  let streamAbortClosed = null

  const upstream = http.createServer((req, res) => {
    if (req.url === "/health") {
      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ ok: true, cdpReachable: true, totalSlots: 2, freeSlots: 2, busySlots: 0 }))
      return
    }
    if (req.method === "HEAD") {
      res.writeHead(200, { "X-Head-Ok": "1" })
      res.end()
      return
    }
    if (req.url?.endsWith("/no-content")) {
      res.writeHead(204, { "X-Empty": "true" })
      res.end()
      return
    }

    const chunks = []
    req.on("data", (c) => chunks.push(c))
    req.on("end", () => {
      const raw = Buffer.concat(chunks).toString("utf8")
      const body = raw ? JSON.parse(raw) : {}

      if (body.mode === "sse") {
        res.writeHead(200, {
          "Content-Type": "text/event-stream; charset=utf-8",
          "Cache-Control": "no-cache",
        })
        res.flushHeaders?.()
        res.write('data: {"chunk":1}\n\n')
        new Promise((r) => {
          releaseSecondChunk = r
        }).then(() => {
          if (!res.destroyed && !res.writableEnded) {
            res.write('data: {"chunk":2}\n\ndata: [DONE]\n\n')
            res.end()
          }
        })
        return
      }

      if (body.mode === "hang-headers") {
        headersRequestArrival?.()
        res.on("close", () => headersRequestClosed?.())
        return
      }

      if (body.mode === "hang-stream") {
        res.writeHead(200, { "Content-Type": "text/event-stream; charset=utf-8" })
        res.flushHeaders?.()
        res.write('data: {"part":1}\n\n')
        res.on("close", () => streamAbortClosed?.())
        return
      }

      res.writeHead(200, { "Content-Type": "application/json" })
      res.end(JSON.stringify({ ok: true, auth: req.headers.authorization || "", echo: body.echo || null }))
    })
  })
  await new Promise((r) => upstream.listen(0, "127.0.0.1", r))
  const mockUrl = `http://127.0.0.1:${upstream.address().port}`

  const dataDir = path.join(tmpDir, "long-fetch-srv")
  const svc = await startServer({ port: 0, dataDir, upstreamUrl: mockUrl, disableAuthWatch: true })
  const proxyUrl = `http://127.0.0.1:${svc.port}`
  const apiKey = svc.store.get().apiKey

  try {
    // Do NOT inject options.fetch or options.fetchImpl so GwmPlugin uses longTimeoutFetch
    const plugin = await GwmPlugin({}, { disableWatch: true })
    const proxyLoaded = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: proxyUrl, apiKey }),
    }))
    const directLoaded = await plugin.auth.loader(() => ({
      key: JSON.stringify({ baseUrl: mockUrl, apiKey: "tok_direct" }),
    }))

    // 1. JSON response via default fetch with Uint8Array body
    const jsonRes = await directLoaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: new TextEncoder().encode(JSON.stringify({ echo: "hello-json" })),
    })
    assert.equal(jsonRes.status, 200)
    assert.deepEqual(await jsonRes.json(), {
      ok: true,
      auth: "Bearer tok_direct",
      echo: "hello-json",
    })

    // 2. Streaming SSE through server.mjs proxy: first chunk MUST arrive before server emits second chunk
    const decoder = new TextDecoder()
    const ssePromise = proxyLoaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode: "sse" }),
    })
    const sseRes = await ssePromise
    assert.equal(sseRes.status, 200)
    const reader = sseRes.body.getReader()
    const first = await reader.read()
    assert.equal(first.done, false)
    assert.ok(decoder.decode(first.value, { stream: true }).includes('{"chunk":1}'))
    releaseSecondChunk()
    let rest = ""
    while (true) {
      const { value, done } = await reader.read()
      if (done) break
      rest += decoder.decode(value, { stream: true })
    }
    rest += decoder.decode()
    assert.ok(rest.includes('{"chunk":2}') && rest.includes("[DONE]"))

    // 3. 204 & HEAD responses produce null-body Response objects cleanly
    const res204 = await directLoaded.fetch(`${mockUrl}/v1/no-content`, { method: "GET" })
    assert.equal(res204.status, 204)
    assert.equal(res204.headers.get("x-empty"), "true")
    assert.equal(await res204.text(), "")

    const resHead = await directLoaded.fetch(`${mockUrl}/v1/chat/completions`, { method: "HEAD" })
    assert.equal(resHead.status, 200)
    assert.equal(resHead.headers.get("x-head-ok"), "1")
    assert.equal(await resHead.text(), "")

    // 4a. Already-aborted signal rejects immediately
    const preAborted = new AbortController()
    preAborted.abort()
    await assert.rejects(
      () => directLoaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, { method: "GET", signal: preAborted.signal }),
      (err) => err?.name === "AbortError",
    )

    // 4b. AbortController.abort() aborts an in-flight request waiting for headers and closes server socket
    const arrivedP = new Promise((r) => { headersRequestArrival = r })
    const closedP = new Promise((r) => { headersRequestClosed = r })
    const acHeaders = new AbortController()
    const hangPromise = directLoaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode: "hang-headers" }),
      signal: acHeaders.signal,
    })
    await arrivedP
    acHeaders.abort()
    await assert.rejects(hangPromise, (err) => err?.name === "AbortError")
    await closedP

    // 4c. AbortController.abort() aborts an active SSE stream mid-flight and closes upstream response
    const streamClosedP = new Promise((r) => { streamAbortClosed = r })
    const acStream = new AbortController()
    const streamRes = await directLoaded.fetch(`${VIRTUAL_BASE_URL}/chat/completions`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode: "hang-stream" }),
      signal: acStream.signal,
    })
    const streamReader = streamRes.body.getReader()
    const firstPart = await streamReader.read()
    assert.equal(firstPart.done, false)
    assert.ok(decoder.decode(firstPart.value).includes('{"part":1}'))
    acStream.abort()
    await assert.rejects(() => streamReader.read(), (err) => err?.name === "AbortError")
    await streamClosedP
  } finally {
    await svc.stop()
    await new Promise((r) => upstream.close(r))
  }
})

test("login page recovers when authorization starts after the page opens", async () => {
  const { runInNewContext } = await import("node:vm")
  const boot = fs.readFileSync(new URL("../page/boot.js", import.meta.url), "utf8")
  const status = {}, retry = { hidden: true }, scripts = [], navigated = [], timers = []
  const location = new URL("https://example.org/magpie/index.html")
  location.replace = url => navigated.push(String(url))
  const window = { magpie: { service: "/service/", ready: Promise.resolve({ lang: "zh" }) } }
  const document = {
    getElementById: id => ({ status, retry })[id],
    createElement: () => ({}),
    head: { append: script => scripts.push(script) },
  }
  for (const service of [null, "https://other.example/service/", "/service/"]) {
    window.magpie.service = service
    await runInNewContext(boot, { URL, document, location, window, setTimeout: fn => timers.push(fn) })
    if (service !== "/service/") assert.equal(scripts.length, 0)
  }
  assert.equal(scripts.length, 1)
  scripts.pop().onerror()
  assert.equal(retry.hidden, false)
  assert.match(status.textContent, /供应商/)
  retry.onclick()
  assert.equal(scripts.length, 1)
  for (const bad of ["", "../login", "a".repeat(47)]) window.openGwmLogin(bad)
  assert.deepEqual(navigated, [])
  window.openGwmLogin("a".repeat(48))
  for (const callback of timers) callback()
  assert.deepEqual(navigated, ["https://example.org/service/login/" + "a".repeat(48)])
  assert.equal(scripts.length, 1)
})

test("console tests each listed model in order and stops at a global error or cancellation", async () => {
  const { runInNewContext } = await import("node:vm")
  const html = fs.readFileSync(new URL("../ui/index.html", import.meta.url), "utf8")
  const script = html.split("<script>")[1].split("</script>")[0]
  const calls = [], nodes = {}
  const get = id => nodes[id] ??= { value: "", hidden: true, addEventListener() {}, removeAttribute() {}, replaceChildren() {} }
  get("testPrompt").value = "private draft"
  get("testModel").options = [{ value: "" }]
  get("testModel").add = option => get("testModel").options.push(option)
  const ids = ["gemini-4-neon", "gemini-4-carbon", "gemini-auto", "gemini-4-hydrogen-regular"]
  const status = {
    ok: true, auth: { status: "authenticated", authenticated: true }, settings: { defaultMode: "regular" },
    models: ids.map(id => ({ id, name: id })), gateway: {}, pool: { cdpReachable: true, slots: [] },
  }
  let confirmed = false, stop, active = 0, peak = 0
  await runInNewContext(script, {
    __GWM_UI_TOKEN__: "test", URLSearchParams, AbortController, AbortSignal, location: { search: "" },
    setTimeout() {}, clearTimeout() {}, Option: class { constructor(_, value) { this.value = value } },
    document: { getElementById: get, createElement: () => ({}) }, confirm: () => confirmed,
    async fetch(url, { body, signal }) {
      if (url.endsWith("/status")) return Response.json(status)
      const payload = JSON.parse(body)
      calls.push(payload)
      peak = Math.max(peak, ++active)
      await new Promise(resolve => setImmediate(resolve))
      active--
      if (stop === "abort") get("stopTestBtn").onclick()
      signal.throwIfAborted()
      const code = stop || (payload.model.includes("carbon") && "GW_MODEL_UPGRADE_REQUIRED")
      if (code) return Response.json({ ok: false, data: { error: { code } } }, { status: 400 })
      return Response.json({ ok: true, elapsedMs: 2, data: { choices: [{ message: { content: "OK" } }] } })
    },
  })
  assert.equal(typeof get("testAllBtn").onclick, "function")
  await get("testAllBtn").onclick()
  assert.equal(calls.length, 0)
  confirmed = true
  await Promise.all([get("testAllBtn").onclick(), get("testAllBtn").onclick()])
  assert.equal(peak, 1)
  assert.deepEqual(calls, ids.map(model => ({ model, prompt: "Reply with exactly: OK" })))
  assert.match(get("testStatus").textContent, /3\s*\/\s*4/)
  assert.match(get("testOut").textContent, /GW_MODEL_UPGRADE_REQUIRED/)
  assert.equal(get("testPrompt").value, "private draft")
  for (stop of ["GW_WEB_LIMIT", "GW_WEB_BLOCKED", "GW_NOT_AUTHENTICATED", "abort"]) {
    calls.length = 0
    await get("testAllBtn").onclick()
    assert.equal(calls.length, 1)
    assert.equal(get("testAllBtn").disabled, false)
    assert.equal(get("stopTestBtn").hidden, true)
  }
})
