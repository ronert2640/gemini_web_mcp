import test from "node:test"
import assert from "node:assert/strict"
import crypto from "node:crypto"
import dc from "node:diagnostics_channel"
import fs from "node:fs"
import http from "node:http"
import os from "node:os"
import path from "node:path"
import { setTimeout as delay } from "node:timers/promises"
import { GwmPlugin } from "../index.mjs"
import { ensureLocalService, stopLocalService } from "../lib/auth.mjs"
import { PACKAGE_VERSION, PROVIDER_ID, VIRTUAL_BASE_URL } from "../lib/constants.mjs"
import { StateStore } from "../lib/store.mjs"
import { AuthLoginManager } from "../lib/login-monitor.mjs"
import { startServer } from "../server.mjs"

function workspace(t) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-lifecycle-"))
  t.after(async () => {
    await stopLocalService()
    fs.rmSync(dir, { recursive: true, force: true })
  })
  return dir
}

async function listen(t, handler) {
  const server = http.createServer(handler)
  await new Promise(resolve => server.listen(0, "127.0.0.1", resolve))
  t.after(() => {
    server.close()
    server.closeAllConnections()
  })
  return server.address().port
}

async function mockChild(t, onProbe = (_, res) => res.end("{}")) {
  const dataDir = workspace(t)
  const gwmBin = path.join(dataDir, "mock.cjs")
  const cdpPort = await listen(t, onProbe)
  const children = []
  const record = ({ process }) => children.push(process)
  dc.subscribe("child_process", record)
  fs.writeFileSync(gwmBin, `#!/usr/bin/env node
const fs = require("node:fs")
if (fs.existsSync(__dirname + "/fail")) process.exit(1)
const s = require("node:http").createServer((req,res) => {
  if (req.url === "/v1/state-dir") return res.end(process.env.GWM_STATE_DIR)
  if (req.url === "/v1/hold") {
    res.write("first")
    const timer = setInterval(() => {
      if (fs.existsSync(__dirname + "/release")) {
        clearInterval(timer)
        res.end("last")
      }
    }, 15)
    return
  }
  res.end(JSON.stringify([process.env.GWM_DEFAULT_MODE, process.env.GWM_PACE_MS]))
})
s.listen(0,"127.0.0.1", () => console.log("http://127.0.0.1:" + s.address().port))
setTimeout(() => process.exit(1), 8000).unref()
`, { mode: 0o700 })
  const starts = () => children.filter(child => child.spawnfile === gwmBin)
  const svc = await startServer({ port: 0, gwmBin, dataDir, cdpPort, disableAuthWatch: true })
  t.after(async () => {
    await svc.stop()
    dc.unsubscribe("child_process", record)
    for (const child of starts()) child.kill()
  })
  const request = (route = "chat/completions") => fetch(`http://127.0.0.1:${svc.port}/v1/${route}`, {
    method: "POST", headers: { authorization: `Bearer ${svc.store.get().apiKey}` }, body: "{}",
  })
  return { svc, starts, request, dataDir }
}

test("five cold proxy calls share one CDP check and one Rust process", async t => {
  let probes = 0
  const { request, starts } = await mockChild(t, (_, res) => {
    probes++
    setTimeout(() => res.end("{}"), 75)
  })
  const responses = await Promise.all(Array.from({ length: 5 }, () => request()))
  assert.equal(starts().length, 1)
  assert.equal(probes, 1)
  for (const response of responses) assert.equal(response.status, 200)
})

test("startup failure is retryable and settings changes refresh the child environment", async t => {
  const { svc, dataDir, starts, request } = await mockChild(t)
  const fail = path.join(dataDir, "fail")
  fs.writeFileSync(fail, "")
  assert.equal((await request()).status, 503)
  fs.unlinkSync(fail)
  assert.deepEqual(await (await request()).json(), ["regular", "2000"])
  svc.store.update({ defaultMode: "task" })
  assert.deepEqual(await (await request()).json(), ["task", "2000"])
  svc.store.update({ paceSec: 3.5 })
  assert.deepEqual(await (await request()).json(), ["task", "3500"])
  assert.equal(starts().length, 4)
})

test("shutdown during CDP startup never spawns a child", async t => {
  const probe = Promise.withResolvers()
  const { svc, request, starts } = await mockChild(t, (_, res) => probe.resolve(res))
  const pending = request().catch(() => null)
  const res = await probe.promise
  const stopped = svc.stop()
  res.end("{}")
  await Promise.all([pending, stopped])
  await delay(100)
  assert.equal(starts().length, 0)
})

test("invalid modes fail back to temporary chat and explicit modes persist", async t => {
  const dataDir = workspace(t)
  fs.writeFileSync(path.join(dataDir, "state.json"), JSON.stringify({ defaultMode: true, paceSec: 1.5 }))
  const store = new StateStore(dataDir)
  assert.equal(store.get().defaultMode, "chat")
  assert.equal(store.get().paceSec, 2)
  for (const mode of ["regular", "chat", "task"]) {
    store.update({ defaultMode: mode })
    assert.equal(new StateStore(dataDir).get().defaultMode, mode)
  }
  for (const invalid of [null, true, false, 0, "", "TASK", ["task"], {}]) {
    assert.equal(store.update({ defaultMode: invalid, paceSec: 0 }).defaultMode, "chat")
    assert.equal(store.get().paceSec, 2)
  }
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end("{}"))
  const reserved = await startServer({ port: 0, dataDir, upstreamUrl, defaultMode: "task" })
  const port = reserved.port
  await reserved.stop()
  const options = { port, dataDir, upstreamUrl, default_mode: false, pace_sec: 3.5, disableWatch: true }
  const plugin = await GwmPlugin({}, options)
  const local = await plugin.auth.loader(() => ({ key: "local" }))
  const send = () => local.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
  assert.equal((await send()).status, 200)
  assert.equal(new StateStore(dataDir).get().defaultMode, "chat")
  assert.equal(new StateStore(dataDir).get().paceSec, 3.5)
  options.default_mode = "task"
  assert.equal((await send()).status, 200)
  assert.equal(new StateStore(dataDir).get().defaultMode, "task")
})

test("retire always requires an instance proof without Origin, refuses active streams, then releases the port", async t => {
  const dataDir = workspace(t)
  let finish
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => {
    res.write("part")
    finish = () => res.end("done")
  })
  const svc = await startServer({ port: 0, dataDir, upstreamUrl })
  t.after(() => svc.stop())
  const base = "http://127.0.0.1:" + svc.port
  const key = svc.store.get().apiKey
  const nonce = crypto.randomBytes(16).toString("hex")
  const identity = await (await fetch(base + "/health", { headers: { "X-GWM-Challenge": nonce } })).json()
  const proof = crypto.createHmac("sha256", key)
    .update(JSON.stringify([PROVIDER_ID, "retire", PACKAGE_VERSION, svc.port, identity.instanceId]))
    .digest("hex")
  const auth = { "X-GWM-Retire": proof }
  const retire = headers => fetch(base + "/api/internal/retire", { method: "POST", headers })
  svc.store.update({ requireApiKey: false })
  for (const headers of [{}, { authorization: "Bearer " + key }, { ...auth, origin: base }, { "X-GWM-Retire": identity.proof }]) {
    assert.equal((await retire(headers)).status, 403)
  }
  const stream = await fetch(base + "/v1/chat/completions")
  assert.equal((await retire(auth)).status, 409)
  finish()
  assert.equal(await stream.text(), "partdone")
  assert.equal((await retire(auth)).status, 200)
  await delay(50)
  assert.equal(svc.listening, false)
  await svc.stop()
  const replacement = await startServer({ port: svc.port, dataDir, upstreamUrl })
  t.after(() => replacement.stop())
  assert.equal((await retire(auth)).status, 403, "the same version and port must reject another instance's proof")
  assert.equal(replacement.listening, true)
})

test("old, unknown and newer unverified gateways cannot receive a key or be silently reused", async t => {
  const dataDir = workspace(t)
  new StateStore(dataDir)
  let version
  const requests = []
  const port = await listen(t, (req, res) => {
    requests.push([req.method, !!req.headers.authorization])
    res.end(JSON.stringify({ ok: true, service: PROVIDER_ID, version, retire: true }))
  })
  const plugin = await GwmPlugin({}, { port, dataDir, disableWatch: true })
  const local = await plugin.auth.loader(() => ({ key: "local" }))
  for (version of ["1.0.0", undefined, "99.0.0", PACKAGE_VERSION]) {
    const response = await local.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
    assert.equal(response.status, 503)
    assert.match(await response.text(), /restart/i)
  }
  assert.deepEqual(requests, Array(4).fill(["GET", false]))
})

test("same version reuses the authenticated service and an older idle service hands off", async t => {
  const dataDir = workspace(t)
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end("{}"))
  const options = { dataDir, upstreamUrl }
  const same = await startServer({ port: 0, ...options })
  t.after(() => same.stop())
  assert.equal((await ensureLocalService(same.port, options)).reused, true)
  await stopLocalService()
  assert.equal(same.listening, true)
  // Load an independent server module with the previous release identity.
  const old = path.join(dataDir, "previous")
  fs.cpSync(new URL("../lib/", import.meta.url), path.join(old, "lib"), { recursive: true })
  fs.copyFileSync(new URL("../server.mjs", import.meta.url), path.join(old, "server.mjs"))
  const constants = path.join(old, "lib/constants.mjs")
  fs.writeFileSync(constants, fs.readFileSync(constants, "utf8").replace(PACKAGE_VERSION, "1.0.0"))
  const previous = await (await import(path.join(old, "server.mjs"))).startServer({ port: 0, ...options })
  t.after(() => previous.stop())
  const original = previous.authMonitor.getSnapshot.bind(previous.authMonitor)
  t.mock.method(previous.authMonitor, "getSnapshot", () => ({ ...original(), login: { active: true } }))
  const blocked = await ensureLocalService(previous.port, options)
  assert.equal(blocked.listening, false)
  assert.match(blocked.error, /busy/i)
  assert.equal(previous.listening, true)
  previous.authMonitor.getSnapshot.mock.restore()
  const direct = globalThis.fetch
  let captured
  t.mock.method(globalThis, "fetch", (url, init) => {
    if (init.method === "POST") captured = init
    return direct(url, init)
  })
  const next = await ensureLocalService(previous.port, options)
  assert.equal(previous.listening, false)
  assert.equal(next.listening, true)
  assert.equal(next.port, previous.port)
  assert.ok(next.store)
  assert.ok(captured)
  assert.equal(JSON.stringify(captured).includes(next.store.get().apiKey), false)
  const replay = await direct("http://127.0.0.1:" + previous.port + "/api/internal/retire", captured)
  assert.equal(replay.status, 403)
  assert.equal(next.listening, true)
})

test("session response headers and SSE comments survive proxying and browser CORS", async t => {
  const dataDir = workspace(t)
  const session = "/app/regularthread1234"
  const frames = ": gwm-session-id " + session + "\n\ndata: [DONE]\n\n"
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (req, res) => {
    if (req.headers["x-gw-session-id"] === session) {
      res.writeHead(200, { "Content-Type": "text/event-stream" }).end(frames)
    } else {
      res.writeHead(200, { "X-GW-Session-Id": session }).end("{}")
    }
  })
  const svc = await startServer({ port: 0, dataDir, upstreamUrl })
  t.after(() => svc.stop())
  const origin = "http://127.0.0.1:" + svc.port
  const endpoint = origin + "/raw/v1/chat/completions"
  const headers = { origin, authorization: "Bearer " + svc.store.get().apiKey }
  const preflight = await fetch(endpoint, { method: "OPTIONS", headers: { origin, "Access-Control-Request-Headers": "X-GW-Session-Id" } })
  assert.match(preflight.headers.get("access-control-allow-headers"), /X-GW-Session-Id/i)
  assert.match(preflight.headers.get("access-control-allow-headers"), /X-GW-Session-Receipt/i)
  const regular = await fetch(endpoint, { method: "POST", headers })
  assert.match(regular.headers.get("access-control-expose-headers"), /X-GW-Session-Id/i)
  assert.equal(regular.headers.get("x-gw-session-id"), session)
  const stream = await fetch(endpoint, { method: "POST", headers: { ...headers, "X-GW-Session-Id": session } })
  assert.equal(await stream.text(), frames)
})

test("console test requires UI auth, honors configured timeout and aborts stalled bodies", async t => {
  const dataDir = workspace(t)
  const budgets = []
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (req, res) => {
    budgets.push(req.headers["x-gw-timeout-sec"])
    if (budgets.length === 1) res.end("{}")
    else res.write("{")
  })
  const svc = await startServer({ port: 0, dataDir, upstreamUrl })
  t.after(() => svc.stop())
  const run = headers => fetch("http://127.0.0.1:" + svc.port + "/api/ui/test", {
    method: "POST", headers, body: JSON.stringify({ model: "gemini-4-neon-regular", effort: "high" }), signal: AbortSignal.timeout(3000),
  })
  assert.equal((await run({})).status, 401)
  const headers = { "X-UI-Token": svc.store.uiToken }
  assert.equal((await run(headers)).status, 200)
  assert.deepEqual(budgets, ["3600"])
  svc.store.update({ timeoutSec: 1 })
  assert.equal((await run(headers)).status, 504)
  assert.deepEqual(budgets, ["3600", "1"])
})

test("console inference survives an idle interval longer than the runtime fetch limit", async t => {
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (req, res) => {
    req.resume()
    setTimeout(() => res.end(JSON.stringify({ choices: [{ message: { content: "done" } }] })), 100)
  })
  const svc = await startServer({ port: 0, dataDir: workspace(t), upstreamUrl })
  t.after(() => svc.stop())
  // Scale the runtime's five-minute cap down without changing the user's timeout.
  const native = globalThis.fetch
  t.mock.method(globalThis, "fetch", (url, init) => String(url).startsWith(upstreamUrl + "/")
    ? native(url, { ...init, signal: AbortSignal.timeout(20) })
    : native(url, init))
  const response = await native("http://127.0.0.1:" + svc.port + "/api/ui/test", {
    method: "POST", headers: { "X-UI-Token": svc.store.uiToken },
    body: JSON.stringify({ model: "gemini-4-neon-regular" }),
  })
  assert.equal(response.status, 200)
  assert.equal((await response.json()).data.choices[0].message.content, "done")
})

test("an incomplete console response cannot be reported as success", async t => {
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end('{"choices":['))
  const svc = await startServer({ port: 0, dataDir: workspace(t), upstreamUrl })
  t.after(() => svc.stop())
  const response = await fetch("http://127.0.0.1:" + svc.port + "/api/ui/test", {
    method: "POST", headers: { "X-UI-Token": svc.store.uiToken },
    body: JSON.stringify({ model: "gemini-4-hydrogen" }),
  })
  assert.equal(response.status, 502)
  assert.equal((await response.json()).ok, false)
})

test("client cancellation aborts the console quick test upstream", async t => {
  const started = Promise.withResolvers()
  const closed = Promise.withResolvers()
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => {
    res.once("close", closed.resolve)
    started.resolve()
    res.write("{")
  })
  const svc = await startServer({ port: 0, dataDir: workspace(t), upstreamUrl })
  t.after(() => svc.stop())
  const abort = new AbortController()
  const pending = fetch(`http://127.0.0.1:${svc.port}/api/ui/test`, {
    method: "POST", headers: { "X-UI-Token": svc.store.uiToken }, body: JSON.stringify({ model: "gemini-4-neon-regular", effort: "high" }), signal: abort.signal,
  }).catch(err => err.name)
  await started.promise
  abort.abort()
  assert.equal(await pending, "AbortError")
  assert.equal(await Promise.race([closed.promise.then(() => true), delay(900, false)]), true)
})

test("console quick test requires explicit selection and forwards a supported manual effort", async t => {
  const bodies = []
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (req, res) => {
    const chunks = []
    req.on("data", chunk => chunks.push(chunk))
    req.on("end", () => {
      bodies.push(JSON.parse(Buffer.concat(chunks)))
      res.end("{}")
    })
  })
  const svc = await startServer({ port: 0, dataDir: workspace(t), upstreamUrl })
  t.after(() => svc.stop())
  const run = body => fetch(`http://127.0.0.1:${svc.port}/api/ui/test`, {
    method: "POST", headers: { "X-UI-Token": svc.store.uiToken }, body: JSON.stringify(body),
  })
  assert.equal((await run({})).status, 400)
  assert.equal((await run({ model: "" })).status, 400)
  assert.equal((await run({ model: "gemini-auto" })).status, 200)
  assert.equal(bodies[0].model, "gemini-auto")
  assert.equal(bodies[0].reasoning_effort, undefined)
  for (const effort of ["low", "medium", "high"]) {
    assert.equal((await run({ model: "gemini-4-neon-regular", effort })).status, 200)
    assert.equal(bodies.at(-1).model, "gemini-4-neon-regular")
    assert.equal(bodies.at(-1).reasoning_effort, effort)
  }
  for (const invalid of [{ effort: "high" }, { model: "gemini-4-carbon", effort: "xhigh" },
    { model: "gemini-4-carbon", effort: false }, { model: [] }, null]) {
    assert.equal((await run(invalid)).status, 400)
  }
  assert.equal(bodies.length, 4, "invalid quick tests must not reach the inference gateway")
})

test("a changed configuration cannot terminate an active response or run against the previous mode", async t => {
  const { svc, request, starts, dataDir } = await mockChild(t)
  svc.store.update({ defaultMode: "task" })
  const stream = await request("hold")
  svc.store.update({ defaultMode: "chat", paceSec: 2.75 })
  const next = await request()
  assert.equal(next.status, 503)
  assert.equal(next.headers.get("x-gw-error-tag"), "GW_BUSY")
  assert.equal(starts().length, 1)
  fs.writeFileSync(path.join(dataDir, "release"), "")
  assert.equal(await stream.text(), "firstlast")
  assert.deepEqual(await (await request()).json(), ["chat", "2750"])
  assert.equal(starts().length, 2)
})

test("an invalid startup mode cannot inherit task and invalid UI writes fail explicitly", async t => {
  const dataDir = workspace(t)
  new StateStore(dataDir).update({ defaultMode: "task" })
  const svc = await startServer({ port: 0, dataDir, defaultMode: false, disableAuthWatch: true })
  t.after(() => svc.stop())
  assert.equal(svc.store.get().defaultMode, "chat")
  const response = await fetch("http://127.0.0.1:" + svc.port + "/api/ui/settings", {
    method: "POST", headers: { "X-UI-Token": svc.store.uiToken }, body: JSON.stringify({ defaultMode: ["task"] }),
  })
  assert.equal(response.status, 400)
  assert.equal(svc.store.get().defaultMode, "chat")
})

test("concurrent first writes publish one complete state and preserve the winning key", t => {
  const dataDir = workspace(t)
  // Pause creator B between writing its candidate and publishing it. Creator A wins.
  const write = fs.writeFileSync
  let winner
  t.mock.method(fs, "writeFileSync", (...args) => {
    write(...args)
    if (String(args[0]).endsWith(".tmp")) {
      fs.writeFileSync.mock.restore()
      winner = new StateStore(dataDir)
    }
  })
  const other = new StateStore(dataDir)
  assert.ok(winner)
  assert.ok(winner.get().apiKey === other.get().apiKey)
  assert.ok(winner.get().apiKey === new StateStore(dataDir).get().apiKey)
  assert.deepEqual(fs.readdirSync(dataDir), ["state.json"])
})

test("a lost bind race re-probes the winner without writing the losing settings", async t => {
  const dataDir = workspace(t)
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end("{}"))
  const winner = await startServer({ port: 0, upstreamUrl, dataDir, defaultMode: "chat" })
  t.after(() => winner.stop())
  // Simulate a probe just before the winner listened, followed by a real EADDRINUSE.
  t.mock.method(globalThis, "fetch", async () => {
    globalThis.fetch.mock.restore()
    throw Object.assign(new Error("not bound yet"), { code: "ECONNREFUSED" })
  })
  const other = await ensureLocalService(winner.port, { dataDir, upstreamUrl, defaultMode: "task" })
  assert.equal(new StateStore(dataDir).get().defaultMode, "chat")
  assert.equal(other.reused, true)
  assert.equal(winner.listening, true)
})

test("HTTP 403 account probe distinguishes web access failure from expired login", async t => {
  const dataDir = workspace(t)
  const driver = path.join(dataDir, "doctor.cjs")
  const resultPath = path.join(dataDir, "doctor.json")
  fs.writeFileSync(driver, `#!/usr/bin/env node\nprocess.stdout.write(require("node:fs").readFileSync(${JSON.stringify(resultPath)}, "utf8"))\n`, { mode: 0o700 })
  const monitor = new AuthLoginManager({ gwmBin: driver, getState: () => ({ cdpUrl: "http://127.0.0.1:29329" }), disableBackgroundWatch: true })
  t.after(() => monitor.stop())
  const setProbe = (ok, detail) => fs.writeFileSync(resultPath, JSON.stringify({ checks:[
    {name:"cdp_probe",ok:true},{name:"account_ui_probe",ok,detail},
  ] }))
  setProbe(true, JSON.stringify({authenticated:true, available_models:["gemini-4-neon"]}))
  assert.equal((await monitor.probeAuthNow({force:true})).status, "authenticated")
  setProbe(false, "GW_WEB_BLOCKED")
  const status = await monitor.probeAuthNow({force:true})
  assert.equal(status.status, "web_blocked")
  assert.equal(status.needsLogin, false)
  assert.match(status.reason, /403/)
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end("{}"))
  const svc = await startServer({ port: 0, dataDir, gwmBin: driver, upstreamUrl })
  t.after(() => svc.stop())
  const plugin = await GwmPlugin({}, { port: svc.port, dataDir, gwmBin: driver, upstreamUrl, disableWatch: true })
  const usage = () => plugin.auth.usage(() => ({key:"local"}), {}, {asked:true})
  const blocked = await usage()
  assert.equal(blocked.signIn, "kept", "access denial must not invalidate the provider binding")
  assert.match(blocked.error, /403/)
  setProbe(false, "GW_WEB_LIMIT")
  const limited = await monitor.probeAuthNow({force:true})
  assert.equal(limited.status, "web_limited")
  assert.equal(limited.needsLogin, false)
  const rateUsage = await usage()
  assert.equal(rateUsage.signIn, "kept")
  assert.match(rateUsage.error, /rate limit/i)
  setProbe(false, JSON.stringify({authenticated:false,available_models:[]}))
  assert.equal((await monitor.probeAuthNow({force:true})).status, "expired")
})

test("corrupt state is preserved without exposing its contents in parse errors", t => {
  const dataDir = workspace(t)
  const stateFile = path.join(dataDir, "state.json")
  fs.writeFileSync(stateFile, "synthetic-invalid-state")
  assert.throws(() => new StateStore(dataDir), err => /state.json/.test(err.message) && !err.message.includes("synthetic"))
  assert.equal(fs.readFileSync(stateFile, "utf8"), "synthetic-invalid-state")
})

test("Magpie sees terminal selection failures as HTTP 400, preserving other streams", async () => {
  let response
  const plugin = await GwmPlugin({}, { disableWatch: true, fetchImpl: async () => response })
  const remote = await plugin.auth.loader(() => ({ key: "http://localhost:12345/v1 dummy" }))
  const send = () => remote.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
  const sse = text => new Response(ReadableStream.from([...new TextEncoder().encode(text)].map(b => Uint8Array.of(b))), {
    headers: { "content-type": "text/event-stream; charset=utf-8" },
  })
  for (const code of ["GW_SELECTION_MISMATCH", "GW_MODEL_UPGRADE_REQUIRED"]) {
    const error = { code, message: code }
    const frame = 'data: ' + JSON.stringify({ error }) + '\r\n\r\n'
    for (response of [sse(': waiting\n\n' + frame), Response.json({ error }, { status: 502, headers: { "x-gw-error-tag": code } })]) {
      const res = await send()
      assert.equal(res.status, 400)
      assert.equal(res.headers.get("x-gw-error-tag"), code)
      assert.deepEqual(await res.json(), { error })
    }
    for (const text of ['data: {"choices":[{"text":"' + code + '"}]}\n\n' + frame,
      'data: {"error":{"code":"GW_TIMEOUT"}}\n\n', ': waiting\n\n', 'data: invalid\n\n']) {
      response = sse(text)
      const res = await send()
      assert.equal(res.status, 200)
      assert.equal(await res.text(), text)
    }
  }
})

test("local Magpie forwards output before EOF and only promotes a first-frame selection error", { timeout: 5000 }, async t => {
  const dataDir = workspace(t)
  const failure = 'data: {"error":{"code":"GW_SELECTION_MISMATCH"}}\n\n'
  const output = 'data: {"choices":[{"delta":{"content":"回答"}}]}\n\n'
  let finish, calls = 0
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => {
    res.setHeader("content-type", "text/event-stream")
    res.write(": waiting\n\n")
    if (++calls === 1) return res.end(failure)
    res.write(output)
    finish = () => res.end(failure)
  })
  const svc = await startServer({ port: 0, dataDir, upstreamUrl })
  t.after(() => svc.stop())
  const plugin = await GwmPlugin({}, { port: svc.port, dataDir, upstreamUrl, disableWatch: true })
  const local = await plugin.auth.loader(() => ({ key: "local" }))
  const send = () => local.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
  const first = await send()
  assert.equal(first.status, 400)
  assert.equal((await first.json()).error.code, "GW_SELECTION_MISMATCH")
  const stream = await send()
  assert.equal(stream.status, 200)
  finish()
  assert.equal(await stream.text(), ": waiting\n\n" + output + failure)
  assert.equal(calls, 2)
})

test("B07 only a full set of distinct CDP acknowledgements permits reporting logout", async t => {
  const monitor = new AuthLoginManager({ getState: () => ({ cdpUrl: "http://127.0.0.1:1" }), disableBackgroundWatch: true })
  const targets = [{ type: "page", url: "about:blank", webSocketDebuggerUrl: "ws://127.0.0.1:1/tab" }]
  t.mock.method(globalThis, "fetch", async () => Response.json(targets))
  let failed
  const ws = globalThis.WebSocket
  t.after(() => { globalThis.WebSocket = ws })
  globalThis.WebSocket = class extends EventTarget {
    constructor() { super(); queueMicrotask(() => this.dispatchEvent(new Event("open"))) }
    send(text) {
      const { id } = JSON.parse(text)
      const reply = { id, ...(failed === id ? { error: { message: "denied" } } : { result: {} }) }
      queueMicrotask(() => this.dispatchEvent(new MessageEvent("message", { data: JSON.stringify(reply) })))
    }
    close() {}
  }
  for (failed of [2, 3, 4, null]) {
    const result = await monitor.clearChromeLogin()
    assert.equal(result.ok, failed === null)
    assert.equal(result.cdpCleared, result.ok)
    assert.equal(result.auth.status === "expired", result.ok)
  }
})

test("B08 plugin login and doctor share a private state directory separate from standalone Chrome", async t => {
  const { dataDir, svc, request } = await mockChild(t)
  const env = svc.authMonitor._buildEnv()
  assert.equal(await (await request("state-dir")).text(), env.GWM_STATE_DIR)
  assert.equal(env.GWM_STATE_DIR, path.join(dataDir, "browser"))
  assert.notEqual(env.GWM_STATE_DIR, process.env.GWM_STATE_DIR)
})

test("audit: first-frame failures follow each wire protocol, quoted codes remain text", async () => {
  let body
  const plugin = await GwmPlugin({}, {disableWatch: true, fetchImpl: async () =>
    new Response(body, {headers: {"content-type":"text/event-stream"}})})
  const remote = await plugin.auth.loader(() => ({ key: "http://localhost:12345/v1 dummy" }))
  for (const [code, status] of [["GW_SELECTION_MISMATCH", 400], ["GW_MODEL_UPGRADE_REQUIRED", 400], ["GW_NOT_AUTHENTICATED", 401]]) {
    for (const [endpoint, event] of [
      ["responses", {type:"error", code, message:code}],
      ["messages", {type:"error", error:{type:code, message:code}}],
      ["chat/completions", {error:{code, message:code}}],
      ["responses", {type:"response.output_text.delta", delta:code}],
    ]) {
      body = ": waiting\n\ndata: " + JSON.stringify(event) + "\n\n"
      const res = await remote.fetch(VIRTUAL_BASE_URL + "/" + endpoint, { method: "POST", body: "{}" })
      assert.equal(res.status, event.delta ? 200 : status)
      if (event.delta) assert.equal(await res.text(), body)
      else assert.equal(res.headers.get("x-gw-error-tag"), code)
    }
  }
})

test("audit: URL requests and fragmented expiry frames preserve accurate sign-in state", async t => {
  const dataDir = workspace(t)
  const code = "GW_NOT_AUTHENTICATED"
  let failure = false
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (req, res) => {
    if (req.url !== "/raw/v1/chat/completions") return res.writeHead(404).end()
    if (!failure) return res.writeHead(200, {"content-type":"application/json"}).end(JSON.stringify({choices:[{message:{content:code}}]}))
    res.writeHead(200, {"content-type":"text/event-stream"})
    res.write('data: {"error":{"code":"GW_NOT_AUTH')
    setTimeout(() => res.end('ENTICATED"}}\n\n'), 25)
  })
  const service = await startServer({ port:0, dataDir, upstreamUrl, disableAuthWatch:true })
  t.after(() => service.stop())
  const plugin = await GwmPlugin({}, { port: service.port, dataDir, upstreamUrl, disableWatch:true })
  const client = await plugin.auth.loader(() => ({ key: "local" }))
  const send = () => client.fetch(new URL(VIRTUAL_BASE_URL + "/chat/completions"), {method:"POST",body:"{}"})
  const answer = await send()
  assert.equal(answer.status, 200)
  assert.equal((await answer.json()).choices[0].message.content, code)
  assert.notEqual(service.authMonitor.getSnapshot().status, "expired")
  failure = true
  const expired = await send()
  assert.equal(expired.status, 401)
  await expired.text()
  assert.equal(service.authMonitor.getSnapshot().status, "expired")
})

test("audit: invalid console settings reject the entire edit and keep the working gateway", async t => {
  const dataDir = workspace(t)
  const svc = await startServer({ port:0, dataDir, disableAuthWatch:true })
  t.after(() => svc.stop())
  const post = patch => fetch("http://127.0.0.1:" + svc.port + "/api/ui/settings", {
    method:"POST", headers: { "X-UI-Token": svc.store.uiToken }, body: JSON.stringify(patch),
  })
  const original = svc.store.get()
  for (const bad of [{slots:0},{slots:12.5},{slots:13},{timeoutSec:7201},{timeoutSec:null},
    {paceSec:1.9},{paceSec:121},{toolBridge:"false"},{cdpUrl:""},{cdpUrl:"http://localhost"},
    {cdpUrl:"http://localhost:0"},{cdpUrl:"http://127.0.0.1:9222/other"},{cdpUrl:"http://u@localhost:9222"}]) {
    const response = await post({ defaultMode:"task", ...bad })
    assert.equal(response.status, 400, JSON.stringify(bad))
    assert.deepEqual(new StateStore(dataDir).get(), original)
  }
  const settings = { slots:12, paceSec:2.75, defaultMode:"task", toolBridge:true, timeoutSec:7200, cdpUrl:"http://[::1]:9222/" }
  assert.equal((await post(settings)).status, 200)
  assert.deepEqual(new StateStore(dataDir).get(), {...original,...settings})
})


test("SSE heartbeat before the first token keeps a readable body through garbage collection", async t => {
  const frames = ': heartbeat\n\ndata: {"choices":[{"delta":{"content":"OK"}}]}\n\ndata: [DONE]\n\n'
  const port = await listen(t, (_req, res) => {
    res.writeHead(200, { "Content-Type": "text/event-stream" })
    res.write(frames.slice(0, 16))
    setTimeout(() => { globalThis.gc?.(); res.end(frames.slice(16)) }, 100)
  })
  const plugin = await GwmPlugin({}, { disableWatch: true })
  const client = await plugin.auth.loader(() => ({ key: JSON.stringify({ baseUrl: "http://127.0.0.1:" + port, apiKey: "test" }) }))
  const response = await client.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
  assert.equal(response.bodyUsed, false)
  assert.equal(await response.text(), frames)
})

test("Magpie's native API methods collect a single masked key and route account metadata to the selected gateway", async () => {
  const calls = []
  const plugin = await GwmPlugin({}, {
    disableWatch: true, local_proxy: false,
    fetchImpl(url, { headers }) {
      calls.push([url, headers.get("authorization")])
      return Response.json({})
    },
  })
  const baseUrl = "http://127.0.0.1:18494/raw/"
  for (const stored of [
    { type: "api", key: "remote-token", metadata: { baseUrl } },
    { type: "api", key: "other", metadata: { baseUrl, token: "remote-token" } },
    { type: "oauth", access: JSON.stringify({ baseUrl, apiKey: "remote-token" }) },
  ]) {
    const client = await plugin.auth.loader(() => stored)
    const response = await client.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
    assert.equal(response.status, 200)
    assert.deepEqual(calls.splice(0), [[baseUrl + "v1/chat/completions", "Bearer remote-token"]])
    assert.equal((await plugin.auth.usage(() => stored)).plan, "Remote GWM")
  }
  const [, local, remote] = plugin.auth.methods
  assert.deepEqual(local.prompts ?? [], [])
  assert.match(local.labels.zh, /local/)
  assert.deepEqual(remote.prompts.map(p => p.key), ["baseUrl"])
  for (const bad of ["", "not a URL", "https://user:pass@example.org", "https://example.org/?key=abc"]) {
    await assert.rejects(plugin.auth.loader({ key: "private", metadata: { baseUrl: bad } }), /gateway URL/)
  }
  assert.equal(calls.length, 0)
})

test("Magpie returns false for non-switch options without overriding local defaults or saved settings", async t => {
  const dataDir = workspace(t)
  const upstreamUrl = "http://127.0.0.1:" + await listen(t, (_, res) => res.end("{}"))
  // Port 0 in a plugin option selects the default, which may already serve a real user.
  const probe = http.createServer()
  await new Promise(resolve => probe.listen(0, "127.0.0.1", resolve))
  const { port } = probe.address()
  await new Promise(resolve => probe.close(resolve))
  const magpie = { option: (_provider, key) => key === "local_proxy" }
  for (const expected of ["regular", "task", "chat"]) {
    if (expected !== "regular") new StateStore(dataDir).update({ defaultMode: expected, slots: 3, paceSec: 7 })
    const plugin = await GwmPlugin({ magpie }, { port, dataDir, upstreamUrl, disableWatch: true })
    const local = await plugin.auth.loader({ key: "local" })
    const response = await local.fetch(VIRTUAL_BASE_URL + "/chat/completions", { method: "POST", body: "{}" })
    assert.equal(response.status, 200)
    await response.text()
    const state = new StateStore(dataDir).get()
    assert.equal(state.defaultMode, expected)
    if (expected !== "regular") assert.deepEqual([state.slots, state.paceSec], [3, 7])
    await stopLocalService()
  }
})
