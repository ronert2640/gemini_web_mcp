import { spawn } from "node:child_process"
import crypto from "node:crypto"
import fs from "node:fs"
import http from "node:http"
import path from "node:path"
import readline from "node:readline"
import { fileURLToPath } from "node:url"
import {
  DEFAULT_LOCAL_HOST,
  DEFAULT_LOCAL_PORT,
  DEFAULT_MODELS,
  DEFAULT_PACE_SEC,
  MODES,
  EFFORTS,
  MAX_SLOTS,
  MAX_TIMEOUT_SEC,
  PACKAGE_VERSION,
  PROVIDER_ID,
  PROVIDER_NAME,
  buildModelsListResponse,
  findGwmBinary,
} from "./lib/constants.mjs"
import { browserStateDir, StateStore, gatewayProof, maskSecret } from "./lib/store.mjs"
import { longTimeoutFetch } from "./lib/http.mjs"
import { AuthLoginManager, gatewayErrorCode } from "./lib/login-monitor.mjs"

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
      "Authorization, Content-Type, X-Api-Key, X-Goog-Api-Key, X-UI-Token, Anthropic-Version, X-GW-Expect-Json, X-GW-Timeout-Sec, X-GW-Include-Thoughts, X-GW-Verified-Stream, X-GW-Session-Id, X-GW-Session-Receipt"
    headers["Access-Control-Expose-Headers"] = "X-GW-Session-Id"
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
  constructor({ gwmBin, dataDir, runtimeDir, paceFile, loginLeasePath }) {
    this.gwmBin = findGwmBinary(gwmBin)
    this.stateDir = browserStateDir(dataDir)
    this.runtimeDir = runtimeDir
    this.paceFile = paceFile
    this.loginLeasePath = loginLeasePath
    this.child = null
    this.baseUrl = null
    this.sig = ""
    this.starting = null
    this.users = 0
    this.stopped = false
  }

  _signature(state) {
    return JSON.stringify([state.cdpUrl, state.slots, state.toolBridge, state.timeoutSec, state.apiKey, state.defaultMode, state.paceSec])
  }

  async _ensureChrome(state) {
    const cdpUrl = String(state?.cdpUrl || "").trim().replace(/\/+$/, "")
    if (!cdpUrl) return
    try {
      const probe = await fetch(`${cdpUrl}/json/version`, { signal: AbortSignal.timeout(500) })
      if (probe.ok) return
    } catch {}

    // Only auto-relaunch Chrome when a saved profile already exists (after reboot / restart).
    const profileDir = path.join(this.stateDir, "chrome-profile")
    if (this.stopped || !fs.existsSync(profileDir)) return

    let port = 29329
    try {
      const u = new URL(cdpUrl)
      if (!isLoopbackHost(u.hostname)) return
      port = Number(u.port) || 29329
    } catch {
      return
    }

    const candidates =
      process.platform === "darwin"
        ? ["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/Applications/Chromium.app/Contents/MacOS/Chromium"]
        : ["/usr/bin/google-chrome", "/usr/bin/google-chrome-stable", "/usr/bin/chromium", "/usr/bin/chromium-browser"]
    const chromeBin = candidates.find((p) => fs.existsSync(p))
    if (!chromeBin) return

    const chromeArgs = [
      `--user-data-dir=${profileDir}`,
      "--remote-debugging-address=127.0.0.1",
      `--remote-debugging-port=${port}`,
      "--no-first-run",
      "--no-default-browser-check",
      "--disable-sync",
      "--force-device-scale-factor=1",
      "--window-size=1280,900",
    ]
    if (typeof process.geteuid === "function" && process.geteuid() === 0) {
      chromeArgs.push("--no-sandbox")
    }
    const headlessLinux = process.platform === "linux" && !process.env.DISPLAY && !process.env.WAYLAND_DISPLAY
    const hasXvfb = headlessLinux && fs.existsSync("/usr/bin/xvfb-run")
    if (headlessLinux) {
      chromeArgs.push("--password-store=basic", "--disable-gpu", "--disable-dev-shm-usage")
      if (!hasXvfb) chromeArgs.push("--headless=new")
    }
    chromeArgs.push("https://gemini.google.com/app")

    try {
      const child = hasXvfb
        ? spawn("/usr/bin/xvfb-run", ["--auto-servernum", "--server-args=-screen 0 1440x960x24", chromeBin, ...chromeArgs], {
            stdio: "ignore",
            detached: true,
          })
        : spawn(chromeBin, chromeArgs, { stdio: "ignore", detached: true })
      child.unref()
    } catch {
      return
    }

    const deadline = Date.now() + 8000
    while (!this.stopped && Date.now() < deadline) {
      try {
        const probe = await fetch(`${cdpUrl}/json/version`, { signal: AbortSignal.timeout(400) })
        if (probe.ok) return
      } catch {}
      await new Promise((r) => setTimeout(r, 250))
    }
  }

  async ensureRunning(state, res) {
    if (this.stopped || res.destroyed) throw new Error("supervisor stopped")
    const sig = this._signature(state)
    // Hold the configuration until the last response closes, including long-running SSE.
    if ((this.users || this.starting) && this.activeSig !== sig) {
      throw Object.assign(new Error("Gateway busy applying new settings. Retry after active requests finish."), { code: "GW_BUSY" })
    }
    this.activeSig = sig
    this.users++
    res.once("close", () => { this.users-- })
    if (this.starting) return this.starting
    this.starting = this._ensureChrome(state).catch(() => {}).then(() => {
      if (this.stopped) throw new Error("supervisor stopped")
      if (this.child && this.child.exitCode === null && this.child.signalCode === null && this.baseUrl && this.sig === sig) {
        return this.baseUrl
      }
      return this._startFresh(state, sig)
    }).finally(() => {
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
    ]
    if (state.toolBridge) args.push("--tool-bridge")

    const env = {
      ...process.env,
      GWM_STATE_DIR: this.stateDir,
      GWM_DEFAULT_MODE: state.defaultMode,
      GWM_PACE_MS: String(Math.ceil(state.paceSec * 1000)),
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
    if (!child?.pid || child.exitCode !== null || child.signalCode !== null) return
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
    if (lk === "host" || lk === "origin" || lk === "connection" || lk === "content-length" || lk === "transfer-encoding") continue
    if (v !== undefined) headers[k] = v
  }
  if (apiKey) {
    for (const k of Object.keys(headers)) {
      if (k.toLowerCase() === "authorization") delete headers[k]
    }
    headers.authorization = `Bearer ${apiKey}`
  }

  let body = null
  if (req.method !== "GET" && req.method !== "HEAD") {
    try {
      body = bodyBuf ?? (await readReqBody(req))
    } catch (err) {
      if (!res.headersSent && !res.destroyed && !res.writableEnded) {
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
          400,
          { error: { message: err?.message || "Invalid request body", code: "GW_INVALID_REQUEST" } },
          { ...cors, "X-GW-Error-Tag": "GW_INVALID_REQUEST" },
        )
      }
      return
    }
    headers["content-length"] = String(Buffer.isBuffer(body) ? body.length : Buffer.byteLength(body))
  }

  if (res.destroyed || res.writableEnded) return

  await new Promise((resolve) => {
    let settled = false
    let upResRef = null
    let onDrain = null

    const cleanup = () => {
      res.off("close", onClientClose)
      if (onDrain) {
        res.off("drain", onDrain)
        onDrain = null
      }
    }

    const finish = () => {
      if (settled) return
      settled = true
      cleanup()
      resolve()
    }

    const fail = (err) => {
      if (settled) return
      settled = true
      cleanup()
      if (!res.headersSent && !res.destroyed && !res.writableEnded) {
        sendJson(
          res,
          502,
          { error: { message: err?.message || "GW_BROWSER_UNAVAILABLE", code: "GW_BROWSER_UNAVAILABLE" } },
          { ...cors, "X-GW-Error-Tag": "GW_BROWSER_UNAVAILABLE" },
        )
      } else if (!res.destroyed && !res.writableEnded) {
        res.destroy(err)
      }
      resolve()
    }

    // Use native http.request with timeout: 0 so Node 22 Undici's 300s headersTimeout/bodyTimeout
    // never kills >5-minute non-streaming deep-thinking requests.
    const upReq = http.request(
      target,
      {
        method: req.method,
        headers,
        timeout: 0,
      },
      (upRes) => {
        upResRef = upRes
        const outHeaders = { ...cors }
        for (const [k, v] of Object.entries(upRes.headers)) {
          const lk = k.toLowerCase()
          if (lk === "transfer-encoding" || lk === "connection") continue
          if (v !== undefined) outHeaders[k] = v
        }
        const rawTag = upRes.headers["x-gw-error-tag"]
        const errTag = String(Array.isArray(rawTag) ? rawTag[0] || "" : rawTag || "").trim()
        if (errTag === "GW_NOT_AUTHENTICATED") onAuthExpired?.()
        let watchErrors = !errTag && upRes.headers["content-type"]?.startsWith("text/event-stream")
        let partialLine = ""

        if (res.destroyed || res.writableEnded) {
          upRes.destroy()
          finish()
          return
        }

        res.writeHead(upRes.statusCode || 502, outHeaders)
        if (typeof res.flushHeaders === "function") res.flushHeaders()

        onDrain = () => {
          if (!upRes.destroyed) upRes.resume()
        }
        res.on("drain", onDrain)

        upRes.on("data", (chunk) => {
          if (res.destroyed || res.writableEnded) return
          const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
          if (watchErrors) {
            // Preserve bytes/backpressure. Inspect only complete SSE data lines, even across TCP reads.
            const lines = (partialLine + buf.toString("utf8")).split("\n")
            partialLine = lines.pop().slice(-8192)
            for (const line of lines) {
              if (!line.startsWith("data:") || !line.includes("GW_NOT_AUTHENTICATED")) continue
              let event
              try { event = JSON.parse(line.slice(5)) } catch { continue }
              if (gatewayErrorCode(event) === "GW_NOT_AUTHENTICATED") {
                watchErrors = false
                onAuthExpired?.()
                break
              }
            }
          }
          if (!res.write(buf)) {
            upRes.pause()
          }
        })

        upRes.on("end", () => {
          if (!res.destroyed && !res.writableEnded) {
            res.end()
          }
          finish()
        })

        upRes.on("error", (streamErr) => {
          fail(streamErr)
        })

        upRes.on("close", () => {
          if (!settled) {
            if (!upRes.complete) {
              fail(new Error("Upstream response closed prematurely"))
            } else {
              if (!res.destroyed && !res.writableEnded) res.end()
              finish()
            }
          }
        })
      },
    )

    const onClientClose = () => {
      if (!res.writableEnded) {
        upReq.destroy()
        if (upResRef && !upResRef.destroyed) upResRef.destroy()
        finish()
      }
    }
    res.on("close", onClientClose)

    upReq.setTimeout(0)
    upReq.on("socket", (socket) => {
      socket.setTimeout(0)
    })

    upReq.on("error", (err) => {
      fail(err)
    })

    if (body !== null) {
      upReq.end(body)
    } else {
      upReq.end()
    }
  })
}

export async function startServer({
  host = DEFAULT_LOCAL_HOST,
  port = null,
  cdpPort = null,
  cdpUrl = null,
  slots = null,
  defaultMode,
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
  if (defaultMode !== undefined) patch.defaultMode = defaultMode
  if (paceSec !== null && paceSec !== undefined) patch.paceSec = Number(paceSec)
  if (typeof toolBridge === "boolean") patch.toolBridge = toolBridge
  const instanceId = crypto.randomBytes(16).toString("hex")

  const cfg = store.get()
  const listenPort = port !== null && port !== undefined ? Number(port) : Number(cfg.port ?? DEFAULT_LOCAL_PORT)

  if (!isLoopbackHost(host) && (!cfg.requireApiKey || !cfg.apiKey)) {
    throw new Error("Refusing to bind on a non-loopback address without API key authentication enabled")
  }

  // Isolate plugin lock/pace/lease paths inside store.dataDir by default so the Magpie plugin (29329)
  // never collides with a standalone CLI/systemd gwm gateway (29229) on `/run/user/<uid>/alpha-mcp.lock`.
  const effectiveRuntimeDir = runtimeDir || process.env.GWM_LOCK_DIR || path.join(store.dataDir, "locks")
  const effectivePaceFile = paceFile || process.env.GWM_PACE_FILE || path.join(store.dataDir, "pace")
  const effectiveLoginLeasePath =
    loginLeasePath !== undefined
      ? loginLeasePath
      : process.env.GWM_LOGIN_LEASE_FILE || path.join(store.dataDir, "login-lease.approved")
  try {
    fs.mkdirSync(effectiveRuntimeDir, { recursive: true, mode: 0o700 })
  } catch {}

  const supervisor = upstreamUrl
    ? null
    : new RustGatewaySupervisor({
        gwmBin,
        dataDir: store.dataDir,
        runtimeDir: effectiveRuntimeDir,
        paceFile: effectivePaceFile,
        loginLeasePath: effectiveLoginLeasePath,
      })
  const resolveUpstream = async (state, res) => {
    if (upstreamUrl) return upstreamUrl
    return supervisor.ensureRunning(state, res)
  }

  const recentLogs = []
  const pushLog = (entry) => {
    recentLogs.unshift({ at: new Date().toISOString(), ...entry })
    if (recentLogs.length > 50) recentLogs.length = 50
  }

  let lastBusyCount = 0
  const authMonitor = new AuthLoginManager({
    gwmBin,
    dataDir: store.dataDir,
    getState: () => store.get(),
    runtimeDir: effectiveRuntimeDir,
    loginLeasePath: effectiveLoginLeasePath,
    isBusy: () => lastBusyCount > 0,
    disableBackgroundWatch: Boolean(disableAuthWatch || upstreamUrl),
    onChange: (snap) => {
      if (["expired", "authenticated", "web_blocked", "web_limited"].includes(snap.status)) {
        pushLog({ type: "auth", status: snap.status, reason: snap.reason })
      }
    },
  })

  let actualPort = listenPort
  let activeRequests = 0
  let stopping = null

  const checkApiAuth = (req) => {
    const state = store.get()
    if (!state.requireApiKey) return true
    const auth = String(req.headers.authorization || "")
    const bearer = auth.toLowerCase().startsWith("bearer ") ? auth.slice(7).trim() : ""
    const token = bearer || String(req.headers["x-api-key"] || "").trim() || String(req.headers["x-goog-api-key"] || "").trim()
    return timingSafeEquals(token, state.apiKey)
  }

  const checkUiAuth = (req) => timingSafeEquals(String(req.headers["x-ui-token"] || "").trim(), store.uiToken)

  const probeHealthSafe = async (res) => {
    const state = store.get()
    try {
      const base = await resolveUpstream(state, res)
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
        (isHealth && (isLocalOrigin || origin === "null"))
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

    if (req.method === "POST" && pathname === "/api/internal/retire") {
      const proof = gatewayProof(store.get().apiKey, PACKAGE_VERSION, actualPort, instanceId)
      if (!isLoopbackHost(host) || origin !== undefined || !timingSafeEquals(req.headers["x-gwm-retire"], proof)) {
        return sendJson(res, 403, { error: "forbidden" })
      }
      // The only active handler may be this one. Close admission before yielding the event loop.
      if (activeRequests > 1 || authMonitor.getSnapshot().login.active) {
        return sendJson(res, 409, { error: "gateway_busy" })
      }
      res.once("finish", () => stop().catch(() => {}))
      res.once("close", () => stop().catch(() => {}))
      listening = false
      return sendJson(res, 200, { ok: true, version: PACKAGE_VERSION }, { Connection: "close" })
    }

    if (req.method === "GET" && pathname === "/health.svg") {
      res.writeHead(200, { "Content-Type": "image/svg+xml; charset=utf-8", "Cache-Control": "no-store", ...cors })
      res.end('<svg xmlns="http://www.w3.org/2000/svg" width="1" height="1"/>')
      return
    }

    if (req.method === "GET" && (pathname === "/health" || pathname === "/healthz")) {
      const nonce = req.headers["x-gwm-challenge"]
      if (/^[a-f0-9]{32}$/.test(nonce) && !origin && isLoopbackHost(host)) {
        return sendJson(res, 200, {
          ok: true, service: PROVIDER_ID, version: PACKAGE_VERSION,
          instanceId, proof: gatewayProof(store.get().apiKey, PACKAGE_VERSION, actualPort, instanceId, nonce),
        })
      }
      const poolHealth = await probeHealthSafe(res)
      lastBusyCount = Number(poolHealth.busySlots || 0)
      const auth = authMonitor.getSnapshot()
      auth.login.url = null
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
          auth,
        },
        cors,
      )
    }

    if (req.method === "GET" && (pathname === "/" || pathname === "/index.html")) {
      if (origin === "null") {
        return sendJson(res, 403, { error: { message: "Forbidden Origin", code: "GW_INVALID_REQUEST" } })
      }
      let html = fs.existsSync(UI_HTML_PATH)
        ? fs.readFileSync(UI_HTML_PATH, "utf8")
        : "<!doctype html><h1>gemini-web-mcp</h1>"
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
      if (req.method === "GET" && pathname === "/api/ui/status") {
        const poolHealth = await probeHealthSafe(res)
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
        const rawWebHost = typeof body.webHost === "string" ? body.webHost.trim() : ""
        const webHost = /^[a-zA-Z0-9._-]{1,128}$/.test(rawWebHost)
          ? rawWebHost
          : (process.env.GWM_LOGIN_WEB_HOST || "127.0.0.1")
        const out = await authMonitor.startWebLogin({
          force: Boolean(body.force),
          tunnel: body.tunnel === true,
          timeoutSec: Number.isInteger(Number(body.timeoutSec)) ? Number(body.timeoutSec) : 900,
          webHost,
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
          if (!body || typeof body !== "object" || Array.isArray(body)) {
            return sendJson(res, 400, { ok: false, error: "Invalid settings" }, cors)
          }
          const valid = {
            cdpUrl: value => {
              if (typeof value !== "string") return false
              const match = /^http:\/\/(?:127\.0\.0\.1|localhost|\[::1\]):([0-9]+)\/?$/.exec(value.trim())
              return match && Number(match[1]) >= 1 && Number(match[1]) <= 65535
            },
            slots: n => Number.isInteger(n) && n >= 1 && n <= MAX_SLOTS,
            defaultMode: mode => MODES.includes(mode),
            paceSec: n => Number.isFinite(n) && n >= DEFAULT_PACE_SEC && n <= 120,
            timeoutSec: n => Number.isInteger(n) && n >= 1 && n <= MAX_TIMEOUT_SEC,
            toolBridge: enabled => typeof enabled === "boolean",
            requireApiKey: enabled => typeof enabled === "boolean" && (enabled || isLoopbackHost(host)),
          }
          for (const [key, value] of Object.entries(body)) {
            if (!Object.hasOwn(valid, key) || !valid[key](value)) {
              return sendJson(res, 400, { ok: false, error: "Invalid setting", field: key }, cors)
            }
          }
          if (body.cdpUrl) body.cdpUrl = body.cdpUrl.trim()
          const updated = store.update(body)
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
        if (!body || typeof body !== "object" || Array.isArray(body) ||
            (body.model !== undefined && typeof body.model !== "string") ||
            (body.prompt !== undefined && typeof body.prompt !== "string")) {
          return sendJson(res, 400, { ok: false, error: "Invalid test request" }, cors)
        }
        const model = body.model
        if (!model) return sendJson(res, 400, { ok: false, error: "Choose a model explicitly" }, cors)
        if (body.effort !== undefined &&
            (model === "gemini-auto" || !EFFORTS.includes(body.effort))) {
          return sendJson(res, 400, { ok: false, error: "Select a fixed model for a manual thinking level" }, cors)
        }
        try {
          const prompt = String(body.prompt || "Reply with exactly: OK").trim()
          const state = store.get()
          const timeoutSec = state.timeoutSec
          const started = Date.now()
          const client = new AbortController()
          if (res.destroyed) return
          res.once("close", () => client.abort())
          const signal = AbortSignal.any([client.signal, AbortSignal.timeout(timeoutSec * 1000)])
          let onAbort
          const aborted = new Promise((_, reject) => {
            onAbort = () => reject(signal.reason)
            signal.addEventListener("abort", onAbort, { once: true })
          })
          let base
          try {
            base = await Promise.race([resolveUpstream(state, res), aborted])
          } finally {
            signal.removeEventListener("abort", onAbort)
          }
          signal.throwIfAborted()
          const r = await longTimeoutFetch(`${base}/v1/chat/completions`, {
            method: "POST",
            signal,
            headers: {
              "Content-Type": "application/json", Authorization: `Bearer ${state.apiKey}`,
              "X-GW-Timeout-Sec": String(timeoutSec),
            },
            body: JSON.stringify({ model, reasoning_effort: body.effort, stream: false, messages: [{ role: "user", content: prompt }] }),
          })
          const data = await r.json().catch(() => null)
          signal.throwIfAborted()
          if (r.ok && !data) throw new Error("Incomplete gateway response")
          const elapsedMs = Date.now() - started
          pushLog({ type: "test", model, ok: r.ok, elapsedMs, usage: null })
          return sendJson(res, r.status, { ok: r.ok, elapsedMs, data }, cors)
        } catch (err) {
          const status = err?.name === "TimeoutError" ? 504 : err?.code === "GW_BUSY" ? 503 : 502
          return sendJson(res, status, { ok: false, error: err?.message || String(err) }, cors)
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
        const state = store.get()
        const base = await resolveUpstream(state, res)
        await proxyToUpstream(req, res, base, `${pathname}${urlObj.search}`, state.apiKey, cors, null, {
          onAuthExpired: () => authMonitor.markAuthExpired(),
        })
      } catch (err) {
        const code = err?.code === "GW_BUSY" ? "GW_BUSY" : "GW_BROWSER_UNAVAILABLE"
        sendJson(res, 503, { error: { message: err?.message || code, code } }, { ...cors, "X-GW-Error-Tag": code })
      }
      return
    }

    return sendJson(res, 404, { error: { message: `Not found: ${pathname}`, code: "not_found" } }, cors)
  }

  const server = http.createServer((req, res) => {
    if (!listening) return sendJson(res, 503, { error: "gateway_stopping" })
    activeRequests++
    res.once("close", () => { activeRequests-- })
    handleRequest(req, res).catch((err) => {
      if (!res.headersSent && !res.destroyed && !res.writableEnded) {
        sendJson(res, 400, { error: { message: err?.message || "Invalid request", code: "GW_INVALID_REQUEST" } })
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
        resolve()
      })
    })
    // Only the owner may persist startup options or migrate an existing state.
    store.update(patch)
    listening = true
    authMonitor.startWatching()
  } catch (err) {
    if (server.listening) server.close()
    if (silentOnBusy && err?.code === "EADDRINUSE") {
      return { listening: false, port: listenPort, store, stop: async () => {} }
    }
    throw err
  }

  const onStdinEnd = () => stop().catch(() => {})
  const stop = () => {
    if (stopping) return stopping
    listening = false
    if (releaseOnStdinEnd) process.stdin?.off("end", onStdinEnd)
    stopping = Promise.all([
      authMonitor.stop(),
      supervisor?.stop(),
      new Promise(resolve => {
        server.close(() => resolve())
        server.closeAllConnections?.()
      }),
    ]).then(() => {})
    return stopping
  }

  if (releaseOnStdinEnd) process.stdin?.once("end", onStdinEnd)
  return { get listening() { return listening }, port: actualPort, store, authMonitor, stop }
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
