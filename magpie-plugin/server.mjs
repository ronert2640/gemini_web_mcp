import crypto from "node:crypto"
import fs from "node:fs"
import http from "node:http"
import path from "node:path"
import { fileURLToPath } from "node:url"
import {
  DEFAULT_LOCAL_HOST,
  DEFAULT_LOCAL_PORT,
  DEFAULT_MODELS,
  MAX_SLOTS,
  MAX_TIMEOUT_SEC,
  PACKAGE_VERSION,
  PROVIDER_ID,
  PROVIDER_NAME,
  makeGwmError,
} from "./lib/constants.mjs"
import { CooperativeSlotPool, TaskDedup } from "./lib/slot-pool.mjs"
import { StateStore, maskSecret } from "./lib/store.mjs"
import {
  buildModelsListResponse,
  buildProtocolErrorResponse,
  executeProtocolRequest,
  parseAnthropicRequest,
  parseChatRequest,
  parseExpectJsonHeader,
  parseGeminiRequest,
  parseResponsesRequest,
  parseTimeoutHeader,
} from "./lib/translator.mjs"

const HERE = path.dirname(fileURLToPath(import.meta.url))
const UI_HTML_PATH = path.join(HERE, "ui", "index.html")
const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"])
const GEMINI_ROUTE_RE = /^\/(?:(?:raw|text)\/)?v1beta\/models\/([^/:]+):(streamGenerateContent|generateContent)$/

export function isLoopbackHost(host) {
  return LOOPBACK_HOSTS.has(String(host || "").toLowerCase())
}

function timingSafeEquals(a, b) {
  const ba = Buffer.from(String(a || ""), "utf8")
  const bb = Buffer.from(String(b || ""), "utf8")
  if (ba.length === 0 || ba.length !== bb.length) return false
  return crypto.timingSafeEqual(ba, bb)
}

function readReqBody(req, maxBytes = 16 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = []
    let total = 0
    let settled = false
    const finish = (fn, val) => {
      if (settled) return
      settled = true
      fn(val)
    }
    req.on("data", (chunk) => {
      if (settled) return
      total += chunk.length
      if (total > maxBytes) {
        req.destroy()
        finish(reject, makeGwmError("GW_LIMIT", `Request body exceeded ${maxBytes} bytes`, 413))
        return
      }
      chunks.push(chunk)
    })
    req.on("end", () => finish(resolve, Buffer.concat(chunks).toString("utf8")))
    req.on("aborted", () => finish(reject, makeGwmError("GW_CANCELLED", "Request stream aborted", 499)))
    req.on("error", (err) => finish(reject, err))
  })
}

function ownOrigins(port) {
  return new Set([`http://127.0.0.1:${port}`, `http://localhost:${port}`, `http://[::1]:${port}`])
}

function ownHosts(port) {
  return new Set([`127.0.0.1:${port}`, `localhost:${port}`, `[::1]:${port}`])
}

function corsHeaders(req, { port, allowNullOrigin = false, allowOrigin = false } = {}) {
  const origin = req?.headers?.origin
  const headers = { Vary: "Origin" }
  if (!origin) return headers
  const lower = String(origin).toLowerCase()
  if (ownOrigins(port).has(lower) || allowOrigin || (origin === "null" && allowNullOrigin)) {
    headers["Access-Control-Allow-Origin"] = origin
    headers["Access-Control-Allow-Headers"] =
      "Authorization, Content-Type, X-Api-Key, X-Goog-Api-Key, X-UI-Token, Anthropic-Version, X-GW-Expect-Json, X-GW-Timeout-Sec"
    headers["Access-Control-Allow-Methods"] = "GET, POST, OPTIONS"
  }
  return headers
}

function sendJson(res, status, obj, extraHeaders = {}) {
  if (res.destroyed || res.writableEnded) return
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
    ...extraHeaders,
  })
  res.end(JSON.stringify(obj))
}

async function pipeWebResponse(res, webRes, extraHeaders = {}) {
  if (res.destroyed || res.writableEnded) return
  const headers = { ...extraHeaders }
  webRes.headers.forEach((v, k) => {
    headers[k] = v
  })
  res.writeHead(webRes.status, headers)
  if (!webRes.body) {
    if (!res.writableEnded) res.end()
    return
  }
  const reader = webRes.body.getReader()
  try {
    while (true) {
      const { done, value } = await reader.read()
      if (done) break
      if (value && !res.destroyed && !res.writableEnded) {
        res.write(Buffer.from(value))
      }
    }
  } catch {
    // Client disconnect or stream abort during piping should never crash the server process.
  } finally {
    try {
      reader.releaseLock()
    } catch {}
    if (!res.destroyed && !res.writableEnded) {
      try {
        res.end()
      } catch {}
    }
  }
}

function matchApiRoute(pathname) {
  const rawMode = pathname.startsWith("/raw/")
  const stripped = pathname.replace(/^\/(?:raw|text)(?=\/)/, "")
  if (stripped === "/v1/chat/completions") return { protocol: "chat", rawMode }
  if (stripped === "/v1/responses") return { protocol: "responses", rawMode }
  if (stripped === "/v1/messages") return { protocol: "anthropic", rawMode }
  const gemini = GEMINI_ROUTE_RE.exec(pathname)
  if (gemini) {
    let modelFromPath
    try {
      modelFromPath = decodeURIComponent(gemini[1])
    } catch {
      throw makeGwmError("GW_INVALID_REQUEST", "Malformed URL encoding in model path", 400)
    }
    return {
      protocol: "gemini",
      rawMode,
      modelFromPath,
      stream: gemini[2] === "streamGenerateContent",
    }
  }
  return null
}

export async function startServer({
  host = DEFAULT_LOCAL_HOST,
  port = null,
  cdpPort = null,
  cdpUrl = null,
  slots = null,
  defaultMode = null,
  paceSec = null,
  toolBridge = null,
  runtimeDir = null,
  paceFile = null,
  loginLeasePath = undefined,
  dataDir = null,
  driver = null,
  taskDedupWindowSec = undefined,
  fetchImpl = globalThis.fetch,
  heartbeatMs = undefined,
  silentOnBusy = false,
  releaseOnStdinEnd = false,
} = {}) {
  const store = new StateStore(dataDir || undefined)
  const initialPatch = {}
  if (cdpUrl) initialPatch.cdpUrl = cdpUrl
  else if (cdpPort) initialPatch.cdpUrl = `http://127.0.0.1:${Number(cdpPort)}`
  if (slots !== null && slots !== undefined) initialPatch.slots = Number(slots)
  if (defaultMode === "task" || defaultMode === "chat") initialPatch.defaultMode = defaultMode
  if (paceSec !== null && paceSec !== undefined) initialPatch.paceSec = Number(paceSec)
  if (typeof toolBridge === "boolean") initialPatch.toolBridge = toolBridge
  if (Object.keys(initialPatch).length > 0) store.update(initialPatch)

  const cfg = store.get()
  const listenPort = port !== null && port !== undefined ? Number(port) : Number(cfg.port ?? DEFAULT_LOCAL_PORT)

  if (!isLoopbackHost(host) && (!cfg.requireApiKey || !cfg.apiKey)) {
    throw new Error("Refusing to bind on a non-loopback address without API key authentication enabled")
  }

  let activePool =
    driver ||
    new CooperativeSlotPool({
      slots: cfg.slots,
      cdpUrl: cfg.cdpUrl,
      geminiUrl: cfg.geminiUrl,
      paceSec: cfg.paceSec,
      runtimeDir,
      paceFile,
      ...(loginLeasePath !== undefined ? { loginLeasePath } : {}),
      ...(taskDedupWindowSec !== undefined ? { taskDedupWindowSec } : {}),
    })

  const taskDedup =
    activePool?.taskDedup instanceof TaskDedup
      ? activePool.taskDedup
      : new TaskDedup(taskDedupWindowSec !== undefined ? { windowSec: taskDedupWindowSec } : {})

  const syncPoolSettings = (state) => {
    if (driver) return
    activePool.slots = state.slots
    activePool.cdpUrl = state.cdpUrl
    activePool.geminiUrl = state.geminiUrl
    activePool.paceSec = state.paceSec
  }

  const recentLogs = []
  const pushLog = (entry) => {
    recentLogs.unshift({ at: new Date().toISOString(), ...entry })
    if (recentLogs.length > 50) recentLogs.length = 50
  }

  let actualPort = listenPort

  const checkApiAuth = (req) => {
    const state = store.get()
    if (!state.requireApiKey) return true
    const auth = String(req.headers.authorization || "")
    const bearer = auth.toLowerCase().startsWith("bearer ") ? auth.slice(7).trim() : ""
    const xApiKey = String(req.headers["x-api-key"] || "").trim()
    const xGoogKey = String(req.headers["x-goog-api-key"] || "").trim()
    const token = bearer || xApiKey || xGoogKey
    return timingSafeEquals(token, state.apiKey)
  }

  const checkUiAuth = (req) => {
    const token = String(req.headers["x-ui-token"] || "").trim()
    return timingSafeEquals(token, store.uiToken)
  }

  const probeHealthSafe = async () => {
    const state = store.get()
    if (typeof activePool.probeHealth === "function") {
      return activePool.probeHealth({ cdpUrl: state.cdpUrl, fetchImpl })
    }
    return {
      cdpUrl: state.cdpUrl,
      cdpReachable: true,
      browser: null,
      protocolVersion: null,
      cdpError: null,
      loginLeaseActive: false,
      globalExclusiveLocked: false,
      totalSlots: state.slots,
      freeSlots: state.slots,
      busySlots: 0,
      slots: Array.from({ length: state.slots }, (_, idx) => ({ slot: idx + 1, busy: false })),
    }
  }

  const handleRequest = async (req, res) => {
    let urlObj
    try {
      urlObj = new URL(req.url || "/", `http://${DEFAULT_LOCAL_HOST}:${actualPort}`)
    } catch {
      return sendJson(
        res,
        400,
        { error: { message: "Invalid request URL", code: "GW_INVALID_REQUEST" } },
        { "X-GW-Error-Tag": "GW_INVALID_REQUEST" },
      )
    }
    const pathname = urlObj.pathname

    // Host header DNS-rebinding protection on loopback (reject empty or non-loopback Host)
    if (isLoopbackHost(host)) {
      const reqHost = String(req.headers.host || "").trim().toLowerCase()
      if (!reqHost || !ownHosts(actualPort).has(reqHost)) {
        return sendJson(res, 403, { error: { message: "Forbidden Host header", code: "GW_INVALID_REQUEST" } })
      }
    }

    const isHealth = pathname === "/health" || pathname === "/healthz" || pathname === "/health.svg"
    const isUiApi = pathname.startsWith("/api/ui/")
    const origin = req.headers.origin
    const lowerOrigin = origin ? String(origin).toLowerCase() : ""
    const hasValidUiToken = isUiApi && checkUiAuth(req)
    const isLocalOrigin = Boolean(origin && /^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?$/.test(lowerOrigin))

    if (origin) {
      const allowed =
        ownOrigins(actualPort).has(lowerOrigin) ||
        hasValidUiToken ||
        (isHealth && (isLocalOrigin || origin === "null")) ||
        (origin === "null" && isUiApi)
      if (!allowed) {
        return sendJson(res, 403, { error: { message: "Forbidden Origin", code: "GW_INVALID_REQUEST" } })
      }
    }

    const cors = corsHeaders(req, {
      port: actualPort,
      allowNullOrigin: isHealth || isUiApi,
      allowOrigin: (isHealth && isLocalOrigin) || hasValidUiToken,
    })

    if (req.method === "OPTIONS") {
      res.writeHead(204, cors)
      res.end()
      return
    }

    if (req.method === "POST") {
      const ct = String(req.headers["content-type"] || "").toLowerCase()
      if (!ct.includes("application/json")) {
        return sendJson(
          res,
          415,
          { error: { message: "Content-Type must be application/json", code: "GW_INVALID_REQUEST" } },
          cors,
        )
      }
    }

    // CSP-safe SVG probe for Magpie boot.js
    if (req.method === "GET" && pathname === "/health.svg") {
      res.writeHead(200, {
        "Content-Type": "image/svg+xml; charset=utf-8",
        "Cache-Control": "no-store",
        ...cors,
      })
      res.end('<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>')
      return
    }

    // STRICT GW-MCP-03 /health & /healthz:
    // Probes ONLY /json/version and read-only lock status — NEVER inspects active task tabs!
    if (req.method === "GET" && (pathname === "/health" || pathname === "/healthz")) {
      const poolHealth = await probeHealthSafe()
      return sendJson(
        res,
        200,
        {
          ok: true,
          service: PROVIDER_ID,
          name: PROVIDER_NAME,
          version: PACKAGE_VERSION,
          port: actualPort,
          ...poolHealth,
        },
        cors,
      )
    }

    // Console UI HTML
    if (req.method === "GET" && (pathname === "/" || pathname === "/index.html")) {
      if (origin === "null") {
        return sendJson(res, 403, { error: { message: "Forbidden Origin", code: "GW_INVALID_REQUEST" } })
      }
      let html = fs.existsSync(UI_HTML_PATH)
        ? fs.readFileSync(UI_HTML_PATH, "utf8")
        : "<!doctype html><h1>GWM Gemini Web</h1>"
      html = html.replace("__GWM_UI_TOKEN__", JSON.stringify(store.uiToken))
      res.writeHead(200, {
        "Content-Type": "text/html; charset=utf-8",
        "Cache-Control": "no-store",
      })
      res.end(html)
      return
    }

    // Console UI API (requires per-start X-UI-Token)
    if (isUiApi) {
      if (!checkUiAuth(req)) {
        return sendJson(res, 401, { error: "unauthorized_ui" }, cors)
      }

      if (req.method === "GET" && pathname === "/api/ui/status") {
        const poolHealth = await probeHealthSafe()
        const state = store.get()
        return sendJson(
          res,
          200,
          {
            ok: true,
            providerId: PROVIDER_ID,
            version: PACKAGE_VERSION,
            gateway: {
              port: actualPort,
              openaiBaseUrl: `http://${DEFAULT_LOCAL_HOST}:${actualPort}/v1`,
              rawBaseUrl: `http://${DEFAULT_LOCAL_HOST}:${actualPort}/raw/v1`,
              anthropicBaseUrl: `http://${DEFAULT_LOCAL_HOST}:${actualPort}`,
              geminiBaseUrl: `http://${DEFAULT_LOCAL_HOST}:${actualPort}/v1beta`,
              apiKey: state.apiKey,
              apiKeyMasked: maskSecret(state.apiKey),
            },
            pool: poolHealth,
            settings: {
              cdpUrl: state.cdpUrl,
              slots: state.slots,
              defaultMode: state.defaultMode,
              paceSec: state.paceSec,
              toolBridge: state.toolBridge,
              requireApiKey: state.requireApiKey,
              timeoutSec: state.timeoutSec,
            },
            models: DEFAULT_MODELS,
            recentLogs,
          },
          cors,
        )
      }

      if (req.method === "POST" && pathname === "/api/ui/settings") {
        try {
          const body = JSON.parse((await readReqBody(req)) || "{}")
          const patch = {}
          if (typeof body.cdpUrl === "string" && body.cdpUrl.trim()) patch.cdpUrl = body.cdpUrl.trim()
          if (Number.isInteger(Number(body.slots)) && Number(body.slots) >= 1 && Number(body.slots) <= MAX_SLOTS) {
            patch.slots = Number(body.slots)
          }
          if (body.defaultMode === "task" || body.defaultMode === "chat") patch.defaultMode = body.defaultMode
          if (Number.isFinite(Number(body.paceSec)) && Number(body.paceSec) >= 0 && Number(body.paceSec) <= 120) {
            patch.paceSec = Number(body.paceSec)
          }
          if (typeof body.toolBridge === "boolean") patch.toolBridge = body.toolBridge
          if (typeof body.requireApiKey === "boolean") patch.requireApiKey = body.requireApiKey
          if (
            Number.isInteger(Number(body.timeoutSec)) &&
            Number(body.timeoutSec) >= 1 &&
            Number(body.timeoutSec) <= MAX_TIMEOUT_SEC
          ) {
            patch.timeoutSec = Number(body.timeoutSec)
          }
          const updated = store.update(patch)
          syncPoolSettings(updated)
          pushLog({ type: "settings", message: "Updated settings" })
          return sendJson(res, 200, { ok: true, settings: updated }, cors)
        } catch (err) {
          return sendJson(res, 400, { ok: false, error: err?.message || "Invalid JSON" }, cors)
        }
      }

      if (req.method === "POST" && pathname === "/api/ui/rotate-key") {
        const updated = store.rotateApiKey()
        pushLog({ type: "security", message: "Rotated API key" })
        return sendJson(
          res,
          200,
          { ok: true, apiKey: updated.apiKey, apiKeyMasked: maskSecret(updated.apiKey) },
          cors,
        )
      }

      if (req.method === "POST" && pathname === "/api/ui/test") {
        try {
          const body = JSON.parse((await readReqBody(req)) || "{}")
          const prompt = String(body.prompt || "Reply with exactly: OK").trim()
          const model = String(body.model || DEFAULT_MODELS[0].id)
          const state = store.get()
          const parsed = parseChatRequest(
            { model, stream: false, messages: [{ role: "user", content: prompt }] },
            { defaultMode: state.defaultMode },
          )
          const started = Date.now()
          const webRes = await executeProtocolRequest(parsed, activePool, {
            toolBridge: state.toolBridge,
            timeoutSec: state.timeoutSec,
          })
          const data = await webRes.json()
          const elapsedMs = Date.now() - started
          pushLog({
            type: "test",
            model: parsed.model,
            mode: parsed.mode,
            effort: parsed.effort,
            ok: webRes.ok,
            elapsedMs,
            usage: null,
            message: webRes.ok ? `Test OK (${elapsedMs}ms)` : data?.error?.message || "Test failed",
          })
          return sendJson(res, webRes.status, { ok: webRes.ok, elapsedMs, data }, cors)
        } catch (err) {
          return sendJson(res, 500, { ok: false, error: err?.message || String(err) }, cors)
        }
      }

      return sendJson(res, 404, { error: "not_found" }, cors)
    }

    // Model list
    if (req.method === "GET" && (pathname === "/v1/models" || pathname === "/raw/v1/models")) {
      if (!checkApiAuth(req)) {
        return sendJson(
          res,
          401,
          { error: { message: "GW_UNAUTHORIZED", code: "GW_UNAUTHORIZED" } },
          { ...cors, "X-GW-Error-Tag": "GW_UNAUTHORIZED" },
        )
      }
      return sendJson(res, 200, buildModelsListResponse(), cors)
    }

    // Protocol API routes (OpenAI Chat, OpenAI Responses, Anthropic Messages, Gemini stream/generateContent, /raw/*)
    let route = null
    if (req.method === "POST") {
      try {
        route = matchApiRoute(pathname)
      } catch (err) {
        const errRes = buildProtocolErrorResponse("gemini", err)
        await pipeWebResponse(res, errRes, cors)
        return
      }
    }
    if (route) {
      if (!checkApiAuth(req)) {
        return sendJson(
          res,
          401,
          { error: { message: "GW_UNAUTHORIZED", code: "GW_UNAUTHORIZED" } },
          { ...cors, "X-GW-Error-Tag": "GW_UNAUTHORIZED" },
        )
      }

      let body
      try {
        body = JSON.parse((await readReqBody(req)) || "{}")
      } catch (err) {
        const errRes = buildProtocolErrorResponse(
          route.protocol,
          err?.tag ? err : makeGwmError("GW_INVALID_REQUEST", "Invalid JSON body", 400),
        )
        await pipeWebResponse(res, errRes, cors)
        return
      }

      const state = store.get()
      let parsed
      let hdrExpectJson
      let reqTimeoutSec
      try {
        if (route.protocol === "anthropic") {
          parsed = parseAnthropicRequest(body, { defaultMode: state.defaultMode, rawMode: route.rawMode })
        } else if (route.protocol === "responses") {
          parsed = parseResponsesRequest(body, { defaultMode: state.defaultMode, rawMode: route.rawMode })
        } else if (route.protocol === "gemini") {
          parsed = parseGeminiRequest(body, route.modelFromPath, {
            defaultMode: state.defaultMode,
            rawMode: route.rawMode,
            stream: route.stream,
          })
        } else {
          parsed = parseChatRequest(body, { defaultMode: state.defaultMode, rawMode: route.rawMode })
        }
        hdrExpectJson = parseExpectJsonHeader(req.headers["x-gw-expect-json"])
        reqTimeoutSec = parseTimeoutHeader(req.headers["x-gw-timeout-sec"], state.timeoutSec, state.timeoutSec)
      } catch (err) {
        const errRes = buildProtocolErrorResponse(route.protocol, err, parsed)
        await pipeWebResponse(res, errRes, cors)
        return
      }

      const ac = new AbortController()
      res.on("close", () => {
        if (!res.writableEnded) ac.abort()
      })

      const expectJsonObject = hdrExpectJson !== undefined ? hdrExpectJson : parsed.expectJsonObject

      const started = Date.now()
      try {
        const webRes = await executeProtocolRequest(parsed, activePool, {
          toolBridge: state.toolBridge,
          timeoutSec: reqTimeoutSec,
          taskTimeoutSec: state.timeoutSec,
          taskDedup,
          expectJsonObject,
          heartbeatMs,
          signal: ac.signal,
          onComplete({ model, mode, effort, slot }) {
            pushLog({
              type: "request",
              protocol: parsed.protocol,
              raw: route.rawMode,
              model,
              mode,
              effort,
              slot,
              elapsedMs: Date.now() - started,
              usage: null,
            })
          },
        })
        await pipeWebResponse(res, webRes, cors)
      } catch (err) {
        const errRes = buildProtocolErrorResponse(route.protocol, err, parsed)
        await pipeWebResponse(res, errRes, cors)
      }
      return
    }

    return sendJson(res, 404, { error: { message: `Not found: ${pathname}`, code: "not_found" } }, cors)
  }

  const server = http.createServer((req, res) => {
    handleRequest(req, res).catch((err) => {
      try {
        if (!res.headersSent && !res.destroyed && !res.writableEnded) {
          sendJson(
            res,
            400,
            { error: { message: err?.message || "Invalid request", code: "GW_INVALID_REQUEST" } },
            { "X-GW-Error-Tag": "GW_INVALID_REQUEST" },
          )
        } else if (!res.destroyed && !res.writableEnded) {
          res.end()
        }
      } catch {
        try {
          res.destroy()
        } catch {}
      }
    })
  })

  let listening = false
  try {
    await new Promise((resolve, reject) => {
      server.once("error", reject)
      server.listen(listenPort, host, () => {
        server.removeListener("error", reject)
        const addr = server.address()
        if (addr && typeof addr === "object") actualPort = addr.port
        listening = true
        resolve()
      })
    })
  } catch (err) {
    if (silentOnBusy && err?.code === "EADDRINUSE") {
      return {
        listening: false,
        port: listenPort,
        store,
        driver: activePool,
        stop: async () => {},
      }
    }
    throw err
  }

  const stop = async () => {
    taskDedup.cancelAll()
    if (listening) {
      listening = false
      server.closeIdleConnections?.()
      await new Promise((resolve) => {
        server.close(() => resolve())
        server.closeAllConnections?.()
      })
    }
  }

  if (releaseOnStdinEnd && process.stdin) {
    process.stdin.once("end", () => {
      stop().catch(() => {})
    })
  }

  return {
    listening,
    port: actualPort,
    store,
    driver: activePool,
    stop,
  }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)
if (isMain) {
  const port = process.env.PORT ? Number(process.env.PORT) : undefined
  const cdpPort = process.env.GWM_CDP_PORT ? Number(process.env.GWM_CDP_PORT) : undefined
  startServer({ port, cdpPort })
    .then((svc) => {
      console.log(`[${PROVIDER_ID}] Gateway listening on http://${DEFAULT_LOCAL_HOST}:${svc.port}`)
      console.log(`[${PROVIDER_ID}] CDP target: ${svc.store.get().cdpUrl} (slots=${svc.store.get().slots})`)
      console.log(`[${PROVIDER_ID}] API Key: ${svc.store.get().apiKey}`)
    })
    .catch((err) => {
      console.error(`[${PROVIDER_ID}] Failed to start:`, err?.message || err)
      process.exit(1)
    })
}
