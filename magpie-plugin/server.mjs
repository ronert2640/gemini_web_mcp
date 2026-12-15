import { spawn } from "node:child_process"
import crypto from "node:crypto"
import fs from "node:fs"
import http from "node:http"
import net from "node:net"
import path from "node:path"
import readline from "node:readline"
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
  buildModelsListResponse,
  findGwmBinary,
} from "./lib/constants.mjs"
import { StateStore, maskSecret } from "./lib/store.mjs"
import { AuthLoginManager } from "./lib/login-monitor.mjs"

const HERE = path.dirname(fileURLToPath(import.meta.url))
const UI_HTML_PATH = path.join(HERE, "ui", "index.html")
const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "::1", "[::1]"])

export function isLoopbackHost(host) {
  return LOOPBACK_HOSTS.has(String(host || "").toLowerCase())
}

function timingSafeEquals(a, b) {
  const ba = Buffer.from(String(a || ""), "utf8")
  const bb = Buffer.from(String(b || ""), "utf8")
  if (ba.length === 0 || ba.length !== bb.length) return false
  return crypto.timingSafeEqual(ba, bb)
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
      "Authorization, Content-Type, X-Api-Key, X-Goog-Api-Key, X-UI-Token, X-GWM-Service-Base, Anthropic-Version, X-GW-Expect-Json, X-GW-Timeout-Sec, X-GW-Include-Thoughts, X-GW-Verified-Stream"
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

function readReqBody(req, maxBytes = 16 * 1024 * 1024) {
  return new Promise((resolve, reject) => {
    const chunks = []
    let total = 0
    let failed = false
    req.on("data", (chunk) => {
      if (failed) return
      total += chunk.length
      if (total > maxBytes) {
        failed = true
        req.pause()
        const err = new Error("payload_too_large")
        err.status = 413
        err.code = "GW_LIMIT"
        reject(err)
        return
      }
      chunks.push(chunk)
    })
    req.on("end", () => {
      if (!failed) resolve(Buffer.concat(chunks))
    })
    req.on("error", (err) => {
      if (!failed) {
        failed = true
        reject(err)
      }
    })
  })
}

/** Supervise the single-binary Rust `gwm gateway` on an internal ephemeral loopback port. */
class RustGatewaySupervisor {
  constructor({ gwmBin, runtimeDir, paceFile, loginLeasePath }) {
    this.gwmBin = findGwmBinary(gwmBin)
    this.runtimeDir = runtimeDir
    this.paceFile = paceFile
    this.loginLeasePath = loginLeasePath
    this.child = null
    this.baseUrl = null
    this.sig = ""
    this.starting = null
    this.stopped = false
  }

  _signature(state) {
    return JSON.stringify([state.cdpUrl, state.slots, state.toolBridge, state.timeoutSec, state.apiKey])
  }

  async ensureRunning(state) {
    while (this.starting) {
      await this.starting.catch(() => {})
    }
    const sig = this._signature(state)
    if (this.child && this.child.exitCode === null && this.baseUrl && this.sig === sig) {
      return this.baseUrl
    }
    this.stopped = false
    this.starting = this._startFresh(state, sig).finally(() => {
      this.starting = null
    })
    return this.starting
  }

  async _startFresh(state, sig) {
    await this._killChild()
    if (this.stopped) throw new Error("supervisor stopped")
    const args = [
      "gateway",
      "--host",
      DEFAULT_LOCAL_HOST,
      "--port",
      "0",
      "--cdp-url",
      state.cdpUrl,
      "--slots",
      String(state.slots),
      "--timeout-sec",
      String(state.timeoutSec),
      "--warm-pool",
    ]
    if (state.toolBridge) args.push("--tool-bridge")

    const env = {
      ...process.env,
      GWM_GATEWAY_TOKEN: state.apiKey,
      GEMINI_WEB_GATEWAY_TOKEN: state.apiKey,
    }
    if (this.runtimeDir) env.GWM_LOCK_DIR = this.runtimeDir
    if (this.paceFile) env.GWM_PACE_FILE = this.paceFile
    if (this.loginLeasePath) env.GWM_LOGIN_LEASE_FILE = this.loginLeasePath

    const child = spawn(this.gwmBin, args, { env, stdio: ["ignore", "pipe", "pipe"] })
    this.child = child

    // Drain stderr continuously in a bounded ring buffer so Rust child never blocks on pipe.
    let stderrTail = ""
    child.stderr?.on("data", (chunk) => {
      stderrTail += chunk.toString("utf8")
      if (stderrTail.length > 8192) stderrTail = stderrTail.slice(-8192)
    })

    let url
    try {
      url = await new Promise((resolve, reject) => {
        const rl = readline.createInterface({ input: child.stdout })
        const cleanup = () => {
          clearTimeout(timer)
          try {
            rl.close()
          } catch {}
        }
        const timer = setTimeout(() => {
          cleanup()
          reject(new Error(`gwm gateway startup timeout${stderrTail ? `: ${stderrTail.trim()}` : ""}`))
        }, 5000)
        rl.once("line", (line) => {
          cleanup()
          child.stdout?.resume()
          const trimmed = line.trim()
          if (trimmed.startsWith("http://")) resolve(trimmed)
          else reject(new Error(`Unexpected gwm startup output: ${trimmed}`))
        })
        child.once("error", (err) => {
          cleanup()
          reject(err)
        })
        child.once("exit", (code) => {
          cleanup()
          reject(new Error(`gwm gateway exited early with code ${code}${stderrTail ? `: ${stderrTail.trim()}` : ""}`))
        })
      })
    } catch (err) {
      await this._killChild()
      throw err
    }

    if (this.stopped) {
      await this._killChild()
      throw new Error("supervisor stopped")
    }

    this.baseUrl = url
    this.sig = sig
    return url
  }

  async _killChild() {
    const child = this.child
    this.child = null
    this.baseUrl = null
    this.sig = ""
    if (!child || child.exitCode !== null) return
    await new Promise((resolve) => {
      const timer = setTimeout(() => {
        try {
          child.kill("SIGKILL")
        } catch {}
        resolve()
      }, 2000)
      child.once("exit", () => {
        clearTimeout(timer)
        resolve()
      })
      try {
        child.kill("SIGTERM")
      } catch {
        clearTimeout(timer)
        resolve()
      }
    })
  }

  async stop() {
    this.stopped = true
    if (this.starting) {
      await this.starting.catch(() => {})
    }
    await this._killChild()
  }
}

async function proxyToUpstream(req, res, upstreamBase, pathnameAndQuery, apiKey, cors, bodyBuf = null, { onAuthExpired } = {}) {
  const target = new URL(pathnameAndQuery, upstreamBase)
  const headers = {}
  for (const [k, v] of Object.entries(req.headers)) {
    const lk = k.toLowerCase()
    if (lk === "host" || lk === "origin" || lk === "connection" || lk === "content-length") continue
    if (v !== undefined) headers[k] = v
  }
  if (apiKey) {
    headers.authorization = `Bearer ${apiKey}`
  }

  const ac = new AbortController()
  res.on("close", () => {
    if (!res.writableEnded) ac.abort()
  })

  try {
    const init = { method: req.method, headers, signal: ac.signal }
    if (req.method !== "GET" && req.method !== "HEAD") {
      init.body = bodyBuf ?? (await readReqBody(req))
    }
    const upstreamRes = await fetch(target.href, init)
    const outHeaders = { ...cors }
    upstreamRes.headers.forEach((v, k) => {
      if (k.toLowerCase() !== "transfer-encoding") outHeaders[k] = v
    })
    const errTag = String(upstreamRes.headers.get("x-gw-error-tag") || "").trim()
    let signaledExpiry = false
    if (errTag === "GW_NOT_AUTHENTICATED") {
      signaledExpiry = true
      onAuthExpired?.()
    }
    res.writeHead(upstreamRes.status, outHeaders)
    if (!upstreamRes.body) {
      if (!res.writableEnded) res.end()
      return
    }
    const reader = upstreamRes.body.getReader()
    let streamFailed = false
    try {
      while (true) {
        const { done, value } = await reader.read()
        if (done) break
        if (value && !res.destroyed && !res.writableEnded) {
          const buf = Buffer.from(value)
          if (!signaledExpiry && buf.includes("GW_NOT_AUTHENTICATED")) {
            signaledExpiry = true
            onAuthExpired?.()
          }
          const ok = res.write(buf)
          if (!ok) {
            await new Promise((resolve) => {
              const onDone = () => {
                res.off("drain", onDone)
                res.off("close", onDone)
                resolve()
              }
              res.once("drain", onDone)
              res.once("close", onDone)
            })
            if (res.destroyed || res.writableEnded) break
          }
        }
      }
    } catch (streamErr) {
      streamFailed = true
      try {
        await reader.cancel()
      } catch {}
      if (!res.destroyed) res.destroy(streamErr)
    } finally {
      try {
        reader.releaseLock()
      } catch {}
      if (!streamFailed && !res.destroyed && !res.writableEnded) res.end()
    }
  } catch (err) {
    if (!res.headersSent) {
      if (err?.status === 413) {
        sendJson(
          res,
          413,
          { error: { message: "GW_LIMIT", code: "GW_LIMIT" } },
          { ...cors, "X-GW-Error-Tag": "GW_LIMIT" },
        )
        return
      }
      sendJson(
        res,
        503,
        { error: { message: err?.message || "GW_BROWSER_UNAVAILABLE", code: "GW_BROWSER_UNAVAILABLE" } },
        { ...cors, "X-GW-Error-Tag": "GW_BROWSER_UNAVAILABLE" },
      )
    } else if (!res.destroyed) {
      res.destroy(err)
    }
  }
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
  gwmBin = null,
  upstreamUrl = null,
  silentOnBusy = false,
  releaseOnStdinEnd = false,
  disableAuthWatch = false,
} = {}) {
  const store = new StateStore(dataDir || undefined)
  const patch = {}
  if (cdpUrl) patch.cdpUrl = cdpUrl
  else if (cdpPort) patch.cdpUrl = `http://127.0.0.1:${Number(cdpPort)}`
  if (slots !== null && slots !== undefined) patch.slots = Number(slots)
  if (defaultMode === "task" || defaultMode === "chat") patch.defaultMode = defaultMode
  if (paceSec !== null && paceSec !== undefined) patch.paceSec = Number(paceSec)
  if (typeof toolBridge === "boolean") patch.toolBridge = toolBridge
  if (Object.keys(patch).length > 0) store.update(patch)

  const cfg = store.get()
  const listenPort = port !== null && port !== undefined ? Number(port) : Number(cfg.port ?? DEFAULT_LOCAL_PORT)

  if (!isLoopbackHost(host) && (!cfg.requireApiKey || !cfg.apiKey)) {
    throw new Error("Refusing to bind on a non-loopback address without API key authentication enabled")
  }

  const supervisor = upstreamUrl ? null : new RustGatewaySupervisor({ gwmBin, runtimeDir, paceFile, loginLeasePath })
  const resolveUpstream = async () => {
    if (upstreamUrl) return upstreamUrl
    return supervisor.ensureRunning(store.get())
  }

  const recentLogs = []
  const pushLog = (entry) => {
    recentLogs.unshift({ at: new Date().toISOString(), ...entry })
    if (recentLogs.length > 50) recentLogs.length = 50
  }

  let actualPort = listenPort
  let lastBusyCount = 0
  const authMonitor = new AuthLoginManager({
    gwmBin,
    getState: () => store.get(),
    runtimeDir,
    loginLeasePath,
    getLocalPort: () => actualPort,
    isBusy: () => lastBusyCount > 0,
    disableBackgroundWatch: Boolean(disableAuthWatch || upstreamUrl),
    onChange: (snap) => {
      if (snap.status === "expired" || snap.status === "authenticated") {
        pushLog({ type: "auth", status: snap.status, reason: snap.reason })
      }
    },
  })
  authMonitor.startWatching()

  const checkApiAuth = (req) => {
    const state = store.get()
    if (!state.requireApiKey) return true
    const auth = String(req.headers.authorization || "")
    const bearer = auth.toLowerCase().startsWith("bearer ") ? auth.slice(7).trim() : ""
    const token = bearer || String(req.headers["x-api-key"] || "").trim() || String(req.headers["x-goog-api-key"] || "").trim()
    return timingSafeEquals(token, state.apiKey)
  }

  const checkUiAuth = (req) => timingSafeEquals(String(req.headers["x-ui-token"] || "").trim(), store.uiToken)

  const probeHealthSafe = async () => {
    const state = store.get()
    try {
      const base = await resolveUpstream()
      const r = await fetch(`${base}/health`, { signal: AbortSignal.timeout(2000) })
      if (r.ok) {
        const d = await r.json()
        const slotsArr = Array.isArray(d.slots)
          ? d.slots
          : Array.isArray(d.slots_status)
            ? d.slots_status
            : Array.from({ length: state.slots }, (_, idx) => ({ slot: idx + 1, busy: false }))
        const totalSlots = Number(
          d.totalSlots ?? (!Array.isArray(d.slots) && d.slots !== undefined ? d.slots : slotsArr.length) ?? state.slots,
        )
        return {
          cdpUrl: state.cdpUrl,
          cdpReachable: Boolean(d.cdpReachable ?? true),
          browser: d.browser ?? null,
          loginLeaseActive: Boolean(d.loginLeaseActive),
          globalExclusiveLocked: Boolean(d.globalExclusiveLocked),
          totalSlots,
          freeSlots: Number(d.freeSlots ?? totalSlots),
          busySlots: Number(d.busySlots ?? 0),
          slots: slotsArr,
        }
      }
    } catch {}
    return {
      cdpUrl: state.cdpUrl,
      cdpReachable: false,
      browser: null,
      cdpError: "gwm gateway unreachable",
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
      return sendJson(res, 400, { error: { message: "Invalid request URL", code: "GW_INVALID_REQUEST" } })
    }
    const pathname = urlObj.pathname

    if (isLoopbackHost(host)) {
      const reqHost = String(req.headers.host || "").trim().toLowerCase()
      if (!reqHost || !ownHosts(actualPort).has(reqHost)) {
        return sendJson(res, 403, { error: { message: "Forbidden Host header", code: "GW_INVALID_REQUEST" } })
      }
    }

    const isHealth = pathname === "/health" || pathname === "/healthz" || pathname === "/health.svg"
    const isUiApi = pathname.startsWith("/api/ui/")
    const loginPageMatch = req.method === "GET" ? /^\/login\/([0-9a-fA-F]{24,128})$/.exec(pathname) : null
    const origin = req.headers.origin
    const lowerOrigin = origin ? String(origin).toLowerCase() : ""
    const hasValidUiToken = isUiApi && checkUiAuth(req)
    const isLocalOrigin = Boolean(origin && /^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?$/.test(lowerOrigin))
    const isUiPreflight =
      req.method === "OPTIONS" && isUiApi && (origin === "null" || isLocalOrigin || ownOrigins(actualPort).has(lowerOrigin))

    if (origin) {
      const allowed =
        ownOrigins(actualPort).has(lowerOrigin) ||
        hasValidUiToken ||
        isUiPreflight ||
        (isHealth && (isLocalOrigin || origin === "null")) ||
        (Boolean(loginPageMatch) && (isLocalOrigin || origin === "null"))
      if (!allowed) {
        return sendJson(res, 403, { error: { message: "Forbidden Origin", code: "GW_INVALID_REQUEST" } })
      }
    }

    const cors = corsHeaders(req, {
      port: actualPort,
      allowNullOrigin: isHealth || isUiPreflight,
      allowOrigin: (isHealth && isLocalOrigin) || hasValidUiToken || isUiPreflight,
    })

    if (req.method === "OPTIONS") {
      res.writeHead(204, cors)
      res.end()
      return
    }

    if (req.method === "GET" && pathname === "/health.svg") {
      res.writeHead(200, { "Content-Type": "image/svg+xml; charset=utf-8", "Cache-Control": "no-store", ...cors })
      res.end('<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>')
      return
    }

    if (req.method === "GET" && (pathname === "/health" || pathname === "/healthz")) {
      const sbParam = urlObj.searchParams.get("serviceBase")
      if (sbParam && sbParam.includes("/_magpie/plugin/")) {
        authMonitor.setPublicServiceBase(sbParam)
      }
      const poolHealth = await probeHealthSafe()
      lastBusyCount = Number(poolHealth.busySlots || 0)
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
          auth: authMonitor.getSnapshot(),
        },
        cors,
      )
    }

    if (loginPageMatch) {
      const up = authMonitor.getActiveLoginUpstream(loginPageMatch[1])
      if (!up) {
        return sendJson(res, 404, { error: { message: "Login session expired or not found", code: "not_found" } })
      }
      try {
        const upRes = await fetch(`${up.upstreamOrigin}/login/${up.token}`, {
          signal: AbortSignal.timeout(5000),
        })
        if (!upRes.ok) {
          return sendJson(res, 404, { error: { message: "Login page unavailable", code: "not_found" } })
        }
        let html = await upRes.text()
        // Ensure WebSocket connects via relative ../ws/<token> so Magpie same-port subpaths work cleanly
        html = html.replace(
          /const ws = new WebSocket\(`\$\{proto\}\/\/\$\{location\.host\}\/ws\/\$\{TOKEN\}`\);/,
          'const wsUrl = new URL("../ws/" + TOKEN, location.href); wsUrl.protocol = proto; const ws = new WebSocket(wsUrl.href);',
        )
        // When opened in-place inside Magpie's sidebar Console (which blocks popups via CSP sandbox),
        // add a "返回控制台" button and auto-return to ../ after login completes or link closes.
        const returnHelper = `<script>(function(){var inFrame=false;try{inFrame=window.self!==window.top;}catch(e){inFrame=true;}var wantReturn=inFrame||new URLSearchParams(location.search).get("return")==="1";if(!wantReturn)return;var bar=document.querySelector(".bar");var closeBtn=document.getElementById("closeBtn");if(bar){var back=document.createElement("button");back.type="button";back.textContent="← 返回控制台";back.style.cssText="background:#1e293b;color:#e2e8f0;border:1px solid #334155;";back.onclick=function(){location.href="../";};bar.insertBefore(back,bar.firstChild);}if(closeBtn){var obs=new MutationObserver(function(){if(closeBtn.disabled){setTimeout(function(){location.href="../";},1200);}});obs.observe(closeBtn,{attributes:true,attributeFilter:["disabled"]});}})();</script>`
        html = html.replace("</body>", `${returnHelper}</body>`)
        res.writeHead(200, {
          "Content-Type": "text/html; charset=utf-8",
          "Cache-Control": "no-store",
          "X-Frame-Options": "SAMEORIGIN",
          "Content-Security-Policy": "frame-ancestors 'self'",
        })
        res.end(html)
      } catch {
        return sendJson(res, 502, { error: { message: "Failed to proxy login page", code: "GW_WORKER_FAILED" } })
      }
      return
    }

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
        "X-Frame-Options": "SAMEORIGIN",
        "Content-Security-Policy": "frame-ancestors 'self'",
      })
      res.end(html)
      return
    }

    if (isUiApi) {
      if (!checkUiAuth(req)) return sendJson(res, 401, { error: "unauthorized_ui" }, cors)
      const hdrServiceBase = String(req.headers["x-gwm-service-base"] || "").trim()
      if (hdrServiceBase) authMonitor.setPublicServiceBase(hdrServiceBase)
      if (req.method === "GET" && pathname === "/api/ui/status") {
        const poolHealth = await probeHealthSafe()
        lastBusyCount = Number(poolHealth.busySlots || 0)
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
            mcp: {
              command: authMonitor.gwmBin,
              args: ["mcp"],
              cdpUrl: state.cdpUrl,
            },
            pool: poolHealth,
            auth: authMonitor.getSnapshot(),
            settings: state,
            models: DEFAULT_MODELS,
            recentLogs,
          },
          cors,
        )
      }
      if (req.method === "POST" && pathname === "/api/ui/login") {
        let body = {}
        try {
          const rawBuf = await readReqBody(req)
          body = JSON.parse(rawBuf.toString("utf8") || "{}")
        } catch (err) {
          const st = err?.status === 413 ? 413 : 400
          return sendJson(res, st, { ok: false, error: err?.message || "Invalid JSON" }, cors)
        }
        if (typeof body.serviceBase === "string" && body.serviceBase.trim()) {
          authMonitor.setPublicServiceBase(body.serviceBase.trim())
        }
        // Always bind gwm login on loopback 127.0.0.1 and reuse Magpie/sidecar same port & subpath
        // so users never need to open extra firewall ports (unless --tunnel is explicitly requested).
        const out = await authMonitor.startWebLogin({
          force: Boolean(body.force),
          tunnel: Boolean(body.tunnel),
          timeoutSec: Number.isInteger(Number(body.timeoutSec)) ? Number(body.timeoutSec) : 900,
          webHost: "127.0.0.1",
        })
        pushLog({ type: "login", ok: out.ok, url: out.url ? "(web-login-url)" : null })
        return sendJson(res, out.ok ? 200 : 502, out, cors)
      }
      if (req.method === "POST" && pathname === "/api/ui/login/cancel") {
        const auth = await authMonitor.cancelWebLogin()
        return sendJson(res, 200, { ok: true, auth }, cors)
      }
      if (req.method === "POST" && pathname === "/api/ui/check-auth") {
        const auth = await authMonitor.probeAuthNow({ force: true })
        return sendJson(res, 200, { ok: true, auth }, cors)
      }
      if (req.method === "POST" && pathname === "/api/ui/settings") {
        try {
          const rawBuf = await readReqBody(req)
          const body = JSON.parse(rawBuf.toString("utf8") || "{}")
          const next = {}
          if (typeof body.cdpUrl === "string" && body.cdpUrl.trim()) {
            const parsedCdp = new URL(body.cdpUrl.trim())
            if (parsedCdp.protocol !== "http:" || !isLoopbackHost(parsedCdp.hostname)) {
              return sendJson(res, 400, { ok: false, error: "cdpUrl must be loopback http://" }, cors)
            }
            next.cdpUrl = body.cdpUrl.trim()
          }
          if (Number.isInteger(Number(body.slots)) && Number(body.slots) >= 1 && Number(body.slots) <= MAX_SLOTS) {
            next.slots = Number(body.slots)
          }
          if (body.defaultMode === "task" || body.defaultMode === "chat") next.defaultMode = body.defaultMode
          if (Number.isFinite(Number(body.paceSec)) && Number(body.paceSec) >= 0 && Number(body.paceSec) <= 120) {
            next.paceSec = Number(body.paceSec)
          }
          if (typeof body.toolBridge === "boolean") next.toolBridge = body.toolBridge
          if (typeof body.requireApiKey === "boolean") {
            if (!body.requireApiKey && !isLoopbackHost(host)) {
              return sendJson(
                res,
                400,
                { ok: false, error: "Cannot disable API key auth on a non-loopback bind host" },
                cors,
              )
            }
            next.requireApiKey = body.requireApiKey
          }
          if (Number.isInteger(Number(body.timeoutSec)) && Number(body.timeoutSec) >= 1 && Number(body.timeoutSec) <= MAX_TIMEOUT_SEC) {
            next.timeoutSec = Number(body.timeoutSec)
          }
          const updated = store.update(next)
          pushLog({ type: "settings", message: "Updated settings" })
          return sendJson(res, 200, { ok: true, settings: updated }, cors)
        } catch (err) {
          const st = err?.status === 413 ? 413 : 400
          return sendJson(res, st, { ok: false, error: err?.message || "Invalid JSON" }, cors)
        }
      }
      if (req.method === "POST" && pathname === "/api/ui/rotate-key") {
        const updated = store.rotateApiKey()
        pushLog({ type: "security", message: "Rotated API key" })
        return sendJson(res, 200, { ok: true, apiKey: updated.apiKey, apiKeyMasked: maskSecret(updated.apiKey) }, cors)
      }
      if (req.method === "POST" && pathname === "/api/ui/test") {
        let body
        try {
          const rawBuf = await readReqBody(req)
          body = JSON.parse(rawBuf.toString("utf8") || "{}")
        } catch (err) {
          const st = err?.status === 413 ? 413 : 400
          return sendJson(res, st, { ok: false, error: err?.message || "Invalid JSON" }, cors)
        }
        try {
          const prompt = String(body.prompt || "Reply with exactly: OK").trim()
          const model = String(body.model || DEFAULT_MODELS[0].id)
          const state = store.get()
          const base = await resolveUpstream()
          const started = Date.now()
          const r = await fetch(`${base}/v1/chat/completions`, {
            method: "POST",
            headers: { "Content-Type": "application/json", Authorization: `Bearer ${state.apiKey}` },
            body: JSON.stringify({ model, stream: false, messages: [{ role: "user", content: prompt }] }),
          })
          const data = await r.json().catch(() => ({}))
          const elapsedMs = Date.now() - started
          pushLog({ type: "test", model, ok: r.ok, elapsedMs, usage: null })
          return sendJson(res, r.status, { ok: r.ok, elapsedMs, data }, cors)
        } catch (err) {
          return sendJson(res, 502, { ok: false, error: err?.message || String(err) }, cors)
        }
      }
      return sendJson(res, 404, { error: "not_found" }, cors)
    }

    if (req.method === "GET" && (pathname === "/v1/models" || pathname === "/raw/v1/models" || pathname === "/text/v1/models")) {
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

    // Proxy all LLM API routes (/v1/*, /raw/*, /text/*, /v1beta/*) straight to the Rust `gwm gateway`
    if (
      pathname.startsWith("/v1/") ||
      pathname.startsWith("/raw/") ||
      pathname.startsWith("/text/") ||
      pathname.startsWith("/v1beta/")
    ) {
      if (!checkApiAuth(req)) {
        return sendJson(
          res,
          401,
          { error: { message: "GW_UNAUTHORIZED", code: "GW_UNAUTHORIZED" } },
          { ...cors, "X-GW-Error-Tag": "GW_UNAUTHORIZED" },
        )
      }
      try {
        const base = await resolveUpstream()
        await proxyToUpstream(req, res, base, `${pathname}${urlObj.search}`, store.get().apiKey, cors, null, {
          onAuthExpired: () => authMonitor.markAuthExpired(),
        })
      } catch (err) {
        sendJson(
          res,
          503,
          { error: { message: err?.message || "GW_BROWSER_UNAVAILABLE", code: "GW_BROWSER_UNAVAILABLE" } },
          { ...cors, "X-GW-Error-Tag": "GW_BROWSER_UNAVAILABLE" },
        )
      }
      return
    }

    return sendJson(res, 404, { error: { message: `Not found: ${pathname}`, code: "not_found" } }, cors)
  }

  const server = http.createServer((req, res) => {
    handleRequest(req, res).catch((err) => {
      if (!res.headersSent && !res.destroyed && !res.writableEnded) {
        sendJson(res, 400, { error: { message: err?.message || "Invalid request", code: "GW_INVALID_REQUEST" } })
      }
    })
  })

  // Same-port WebSocket upgrade proxy for `/ws/<token>` -> active loopback `gwm login --web` server.
  // Allows Web Login to run completely through Magpie's existing port & subpath without opening extra ports.
  server.on("upgrade", (req, socket, head) => {
    const reject = (code, reason) => {
      try {
        socket.write(`HTTP/1.1 ${code} ${reason}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n`)
      } catch {}
      try {
        socket.destroy()
      } catch {}
    }
    let urlObj
    try {
      urlObj = new URL(req.url || "/", `http://${DEFAULT_LOCAL_HOST}:${actualPort}`)
    } catch {
      return reject(400, "Bad Request")
    }
    const m = /^\/ws\/([0-9a-fA-F]{24,128})$/.exec(urlObj.pathname)
    if (!m) return reject(404, "Not Found")
    const up = authMonitor.getActiveLoginUpstream(m[1])
    if (!up || !up.upstreamPort) return reject(404, "Not Found")

    const wsKey = String(req.headers["sec-websocket-key"] || "").trim()
    if (!wsKey) return reject(400, "Bad Request")

    const upSock = net.connect(up.upstreamPort, "127.0.0.1")
    const teardown = () => {
      try {
        upSock.destroy()
      } catch {}
      try {
        socket.destroy()
      } catch {}
    }
    upSock.once("error", teardown)
    socket.once("error", teardown)
    upSock.once("connect", () => {
      const lines = [
        `GET /ws/${up.token} HTTP/1.1`,
        `Host: 127.0.0.1:${up.upstreamPort}`,
        `Origin: http://127.0.0.1:${up.upstreamPort}`,
        "Upgrade: websocket",
        "Connection: Upgrade",
        `Sec-WebSocket-Key: ${wsKey}`,
        `Sec-WebSocket-Version: ${String(req.headers["sec-websocket-version"] || "13")}`,
      ]
      if (req.headers["sec-websocket-protocol"]) {
        lines.push(`Sec-WebSocket-Protocol: ${req.headers["sec-websocket-protocol"]}`)
      }
      if (req.headers["sec-websocket-extensions"]) {
        lines.push(`Sec-WebSocket-Extensions: ${req.headers["sec-websocket-extensions"]}`)
      }
      upSock.write(`${lines.join("\r\n")}\r\n\r\n`)
      if (head && head.length > 0) upSock.write(head)
      upSock.pipe(socket)
      socket.pipe(upSock)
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
      return { listening: false, port: listenPort, store, stop: async () => {} }
    }
    throw err
  }

  const stop = async () => {
    await authMonitor.stop()
    await supervisor?.stop?.()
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

  return { listening, port: actualPort, store, authMonitor, stop }
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)
if (isMain) {
  const port = process.env.PORT ? Number(process.env.PORT) : undefined
  const cdpPort = process.env.GWM_CDP_PORT ? Number(process.env.GWM_CDP_PORT) : undefined
  startServer({ port, cdpPort })
    .then((svc) => {
      console.log(`[${PROVIDER_ID}] Thin Console Proxy listening on http://${DEFAULT_LOCAL_HOST}:${svc.port}`)
      console.log(`[${PROVIDER_ID}] Backed by Rust gwm binary -> CDP ${svc.store.get().cdpUrl}`)
      const shutdown = () => {
        svc.stop().catch(() => {}).finally(() => process.exit(0))
      }
      process.once("SIGINT", shutdown)
      process.once("SIGTERM", shutdown)
    })
    .catch((err) => {
      console.error(`[${PROVIDER_ID}] Failed to start:`, err?.message || err)
      process.exit(1)
    })
}
