import { browserStateDir } from "./store.mjs"
import { spawn } from "node:child_process"
import { findGwmBinary } from "./constants.mjs"

// Gateway errors use different fields for Chat, Responses and Messages.
export function gatewayErrorCode(event) {
  return event?.error?.code ?? (event?.type === "error" ? event.code ?? event.error?.type : undefined)
}

const LOGIN_URL_RE = /(https?:\/\/[^\s"'<>]+\/login\/[0-9a-fA-F]{48})(?=\s)/

function parseJsonLoose(text) {
  const s = String(text || "").trim()
  if (!s) return null
  try {
    return JSON.parse(s)
  } catch {}
  const first = s.indexOf("{")
  const last = s.lastIndexOf("}")
  if (first >= 0 && last > first) {
    try {
      return JSON.parse(s.slice(first, last + 1))
    } catch {}
  }
  return null
}

/**
 * Manages interactive `gwm login --web` popup sessions and live Gemini Web auth status monitoring.
 * - Spawns bundled Rust `gwm login --web` (zero cookie extraction, real Chrome manual sign-in).
 * - Immediately flips to `expired` when upstream traffic emits `GW_NOT_AUTHENTICATED`.
 * - Runs non-intrusive `gwm doctor --probe-ui --json` checks on demand, after login closes, and periodically when idle.
 */
export class AuthLoginManager {
  constructor({
    gwmBin = null,
    getState,
    dataDir,
    runtimeDir = null,
    loginLeasePath = null,
    isBusy = () => false,
    onChange = null,
    disableBackgroundWatch = false,
  }) {
    this.gwmBin = findGwmBinary(gwmBin)
    this.stateDir = browserStateDir(dataDir)
    this.getState = getState
    this.runtimeDir = runtimeDir
    this.loginLeasePath = loginLeasePath
    this.isBusy = isBusy
    this.onChange = onChange
    this.disableBackgroundWatch = disableBackgroundWatch

    this._everAuthenticated = false
    this._state = {
      status: "unknown", // unknown | checking | authenticated | unauthenticated | expired | logging_in | browser_offline
      authenticated: null,
      availableModels: [],
      lastCheckedAt: null,
      reason: "Checking Google Web sign-in status…",
    }

    this._loginChild = null
    this._loginMeta = null
    this._loginDonePromise = null
    this._cancelRequested = false
    this._probeInFlight = null
    this._watchTimer = null
    this._initialTimer = null
    this._stopped = false
  }

  _emit() {
    try {
      this.onChange?.(this.getSnapshot())
    } catch {}
  }

  _buildEnv() {
    const st = this.getState?.() || {}
    const env = { ...process.env, GWM_STATE_DIR: this.stateDir }
    if (st.cdpUrl) env.GWM_CDP_URL = st.cdpUrl
    if (this.runtimeDir) {
      env.GWM_LOCK_DIR = this.runtimeDir
      env.GWM_RUNTIME_DIR = this.runtimeDir
    }
    if (this.loginLeasePath) env.GWM_LOGIN_LEASE_FILE = this.loginLeasePath
    return env
  }

  getSnapshot() {
    const active = Boolean(this._loginChild && this._loginChild.exitCode === null)
    const status = active ? "logging_in" : this._state.status
    const needsLogin =
      !active && (status === "unauthenticated" || status === "expired" || status === "browser_offline")
    return {
      status,
      authenticated: this._state.authenticated,
      availableModels: [...this._state.availableModels],
      lastCheckedAt: this._state.lastCheckedAt,
      reason: active
        ? "Waiting for Google sign-in in the opened browser page…"
        : this._state.reason,
      needsLogin,
      login: {
        active,
        url: active ? (this._loginMeta?.url || null) : null,
        tunnel: active ? Boolean(this._loginMeta?.tunnel) : false,
        startedAt: active ? (this._loginMeta?.startedAt || null) : null,
        expiresInSec: active ? Number(this._loginMeta?.expiresInSec || 900) : 0,
      },
    }
  }

  startWatching({ initialDelayMs = 1500, intervalMs = 5 * 60 * 1000 } = {}) {
    if (this.disableBackgroundWatch || this._stopped) return
    this.stopWatching()
    this._initialTimer = setTimeout(() => {
      this._initialTimer = null
      if (!this._stopped && !this._loginChild && !this.isBusy()) {
        this.probeAuthNow().catch(() => {})
      }
    }, initialDelayMs)
    this._initialTimer.unref?.()

    this._watchTimer = setInterval(() => {
      if (!this._stopped && !this._loginChild && !this.isBusy()) {
        this.probeAuthNow().catch(() => {})
      }
    }, intervalMs)
    this._watchTimer.unref?.()
  }

  stopWatching() {
    if (this._initialTimer) {
      clearTimeout(this._initialTimer)
      this._initialTimer = null
    }
    if (this._watchTimer) {
      clearInterval(this._watchTimer)
      this._watchTimer = null
    }
  }

  /** Called immediately when any proxied LLM response emits GW_NOT_AUTHENTICATED. */
  markAuthExpired(reason = "Google Web sign-in has expired; please sign in again") {
    this._everAuthenticated = true
    this._state = {
      status: "expired",
      authenticated: false,
      availableModels: [],
      lastCheckedAt: new Date().toISOString(),
      reason,
    }
    this._emit()
    return this.getSnapshot()
  }

  /**
   * Clear Google Web session cookies & origin storage inside the dedicated Chrome profile over loopback CDP,
   * and immediately flip auth state to expired so Magpie shows "Sign in again".
   */
  async clearChromeLogin() {
    await this.cancelWebLogin().catch(() => {})
    const st = this.getState?.() || {}
    const cdpBase = String(st.cdpUrl || "").trim().replace(/\/+$/, "")
    let cdpCleared = false
    if (cdpBase && typeof WebSocket === "function") {
      try {
        const listRes = await fetch(`${cdpBase}/json/list`, { signal: AbortSignal.timeout(2500) })
        if (listRes.ok) {
          const targets = await listRes.json()
          const pageTargets = Array.isArray(targets)
            ? targets.filter((t) => t?.type === "page" && t?.webSocketDebuggerUrl)
            : []
          const primary =
            pageTargets.find((t) => /gemini\.google\.com|accounts\.google\.com/i.test(String(t?.url || ""))) ||
            pageTargets[0]
          const sendCdpBatch = (wsUrl, cmds) =>
            new Promise((resolve) => {
              const ws = new WebSocket(wsUrl)
              const timer = setTimeout(() => {
                try { ws.close() } catch {}
                resolve(false)
              }, 3500)
              const pending = new Set(cmds.map((_, i) => i + 1))
              let ok = true
              ws.addEventListener("open", () => {
                cmds.forEach((c, idx) => ws.send(JSON.stringify({ id: idx + 1, method: c.method, params: c.params || {} })))
              })
              ws.addEventListener("message", (ev) => {
                try {
                  const msg = JSON.parse(String(ev.data || ""))
                  if (pending.delete(msg?.id)) {
                    if (msg.error || !msg.result || msg.result.errorText) ok = false
                    if (!pending.size) {
                      clearTimeout(timer)
                      try { ws.close() } catch {}
                      resolve(ok)
                    }
                  }
                } catch {}
              })
              ws.addEventListener("error", () => {
                clearTimeout(timer)
                resolve(false)
              })
            })

          if (primary?.webSocketDebuggerUrl) {
            cdpCleared = await sendCdpBatch(primary.webSocketDebuggerUrl, [
              { method: "Network.enable" },
              { method: "Network.clearBrowserCookies" },
              { method: "Storage.clearDataForOrigin", params: { origin: "https://gemini.google.com", storageTypes: "all" } },
              { method: "Storage.clearDataForOrigin", params: { origin: "https://accounts.google.com", storageTypes: "all" } },
              { method: "Page.navigate", params: { url: "about:blank" } },
            ])
          }
          // Also reset any additional open Gemini/Google account tabs so warm tabs don't retain stale UI state
          const extraTabs = pageTargets.filter(
            (t) =>
              t !== primary &&
              /gemini\.google\.com|accounts\.google\.com/i.test(String(t?.url || "")),
          )
          const resets = await Promise.all(
            extraTabs.map((t) => sendCdpBatch(t.webSocketDebuggerUrl, [{ method: "Page.navigate", params: { url: "about:blank" } }])),
          )
          cdpCleared = cdpCleared && resets.every(Boolean)
        }
      } catch { cdpCleared = false }
    }
    if (!cdpCleared) return { ok: false, cdpCleared, auth: this.getSnapshot() }
    this.markAuthExpired("Google Web sign-in cleared; please sign in again")
    return { ok: true, cdpCleared, auth: this.getSnapshot() }
  }

  /** Run a live `gwm doctor --probe-ui --json` check against the dedicated Chrome CDP endpoint. */
  async probeAuthNow({ force = false } = {}) {
    if (this._stopped) return this.getSnapshot()
    if (this._loginChild && this._loginChild.exitCode === null && !force) {
      return this.getSnapshot()
    }
    if (this._probeInFlight) return this._probeInFlight

    this._state = {
      ...this._state,
      status: this._state.authenticated === true ? this._state.status : "checking",
    }
    this._emit()

    const run = (async () => {
      const st = this.getState?.() || {}
      const env = this._buildEnv()
      const doctorArgs = ["doctor", "--probe-ui", "--json"]
      if (st.cdpUrl) doctorArgs.push("--cdp-url", st.cdpUrl)
      const res = await new Promise((resolve) => {
        let stdout = ""
        let stderr = ""
        let settled = false
        let child
        try {
          child = spawn(this.gwmBin, doctorArgs, {
            env,
            stdio: ["ignore", "pipe", "pipe"],
          })
        } catch (err) {
          resolve({ code: -1, stdout: "", stderr: err?.message || String(err) })
          return
        }
        const finish = (code) => {
          if (settled) return
          settled = true
          clearTimeout(timer)
          resolve({ code, stdout, stderr })
        }
        const timer = setTimeout(() => {
          try {
            child.kill("SIGKILL")
          } catch {}
          finish(-2)
        }, 45_000)
        child.stdout?.on("data", (c) => {
          stdout += c.toString("utf8")
          if (stdout.length > 65_536) stdout = stdout.slice(-65_536)
        })
        child.stderr?.on("data", (c) => {
          stderr += c.toString("utf8")
          if (stderr.length > 16_384) stderr = stderr.slice(-16_384)
        })
        child.once("error", (err) => {
          stderr += `\n${err?.message || err}`
          finish(-1)
        })
        child.once("exit", (code) => finish(code ?? -1))
      })

      const now = new Date().toISOString()
      const parsed = parseJsonLoose(res.stdout)
      if (!parsed || !Array.isArray(parsed.checks)) {
        this._state = {
          status: "browser_offline",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: res.stderr.trim()
            ? `Unable to check sign-in status (${res.stderr.trim().slice(0, 140)})`
            : "Dedicated Chrome is offline; sign in via Web Login to launch it",
        }
        this._emit()
        return this.getSnapshot()
      }

      const cdpCheck = parsed.checks.find((c) => c.name === "cdp_probe")
      const uiCheck = parsed.checks.find((c) => c.name === "account_ui_probe")

      if (cdpCheck && !cdpCheck.ok) {
        this._state = {
          status: "browser_offline",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: "Dedicated Chrome is not running; sign in via Web Login to launch it",
        }
        this._emit()
        return this.getSnapshot()
      }

      if (uiCheck?.detail === "GW_WEB_BLOCKED" || uiCheck?.detail === "GW_WEB_LIMIT") {
        const blocked = uiCheck.detail === "GW_WEB_BLOCKED"
        this._state = {
          status: blocked ? "web_blocked" : "web_limited",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: blocked
            ? "Gemini Web access denied (403); check browser network and account access"
            : "Gemini Web rate limit; wait for the cooldown before retrying",
        }
        this._emit()
        return this.getSnapshot()
      }

      const detailObj = parseJsonLoose(uiCheck?.detail)
      const authed = Boolean(detailObj ? detailObj.authenticated === true : uiCheck?.ok)
      const models = Array.isArray(detailObj?.available_models)
        ? detailObj.available_models.filter((m) => typeof m === "string")
        : []

      if (authed) {
        this._everAuthenticated = true
        this._state = {
          status: "authenticated",
          authenticated: true,
          availableModels: models,
          lastCheckedAt: now,
          reason: models.length
            ? `Signed in to Google (${models.join(", ")})`
            : "Signed in to Google",
        }
      } else {
        const wasAuthed = this._everAuthenticated
        this._state = {
          status: wasAuthed ? "expired" : "unauthenticated",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: wasAuthed
            ? "Google Web sign-in has expired; please sign in again"
            : "Not signed in to Google yet; sign in via Web Login",
        }
      }
      this._emit()
      return this.getSnapshot()
    })().finally(() => {
      this._probeInFlight = null
    })

    this._probeInFlight = run
    return run
  }

  /**
   * Launch bundled `gwm login --web` (or `--tunnel`) and return the one-time interactive Web Login URL.
   * When the login page closes, automatically updates auth status (and re-probes Chrome if closed manually).
   */
  async startWebLogin({
    force = false,
    tunnel = true,
    pagePort,
    timeoutSec = 900,
    webHost = process.env.GWM_LOGIN_WEB_HOST || "127.0.0.1",
  } = {}) {
    if (this._stopped) {
      return { ok: false, error: "AuthLoginManager stopped", auth: this.getSnapshot() }
    }
    // Magpie can take over a pending legacy login. Recheck after waiting because
    // two simultaneous clicks may both have observed the same old process.
    if (pagePort && this._loginChild && !this._loginMeta?.pagePort) {
      await this.cancelWebLogin()
      if (this._stopped) return { ok: false, error: "AuthLoginManager stopped", auth: this.getSnapshot() }
    }
    if (this._loginChild && this._loginChild.exitCode === null) {
      if (pagePort !== this._loginMeta?.pagePort) {
        return { ok: false, error: "Another login method is active", auth: this.getSnapshot() }
      }
      const ready = await this._loginMeta.ready
      return { ...ready, alreadyRunning: true }
    }

    const st = this.getState?.() || {}
    const effectiveForce = Boolean(
      force ||
        this._state.status === "unauthenticated" ||
        this._state.status === "expired" ||
        this._state.status === "browser_offline",
    )
    const args = ["login", "--web", "--web-host", webHost, "--timeout-sec", String(timeoutSec)]
    if (st.cdpUrl) args.push("--cdp-url", st.cdpUrl)
    if (effectiveForce) args.push("--force")
    if (tunnel) args.push("--tunnel")

    const env = this._buildEnv()
    if (pagePort) {
      args.push("--web-port", String(pagePort))
      env.GWM_MAGPIE_LOGIN_PORT = String(pagePort)
    }
    let child
    try {
      child = spawn(this.gwmBin, args, {
        env,
        stdio: ["ignore", "pipe", "pipe"],
      })
    } catch (err) {
      return {
        ok: false,
        error: `Failed to start gwm login (${this.gwmBin}): ${err?.message || err}`,
        auth: this.getSnapshot(),
      }
    }

    this._cancelRequested = false
    this._loginChild = child
    this._loginMeta = {
      pagePort,
      url: null,
      tunnel: Boolean(tunnel),
      startedAt: new Date().toISOString(),
      expiresInSec: Number(timeoutSec) || 900,
    }
    let stdoutBuf = ""
    let stderrBuf = ""
    let resolveReady
    const readyPromise = new Promise((r) => {
      resolveReady = r
    })
    this._loginMeta.ready = readyPromise
    let readySettled = false
    const finishReady = (payload) => {
      if (readySettled) return
      readySettled = true
      clearTimeout(bootTimer)
      resolveReady(payload)
    }

    // First use may download cloudflared and retry public endpoint registration.
    const bootTimeoutMs = tunnel ? 360_000 : 60_000
    const bootTimer = setTimeout(() => {
      if (this._loginChild === child) {
        this._loginChild = null
        this._loginMeta = null
      }
      try {
        if (child.exitCode === null) child.kill("SIGTERM")
      } catch {}
      finishReady({
        ok: false,
        error: `Timed out waiting for Web Login URL${stderrBuf.trim() ? `: ${stderrBuf.trim().slice(-240)}` : ""}`,
        auth: this.getSnapshot(),
      })
    }, bootTimeoutMs)

    child.stdout?.on("data", (chunk) => {
      stdoutBuf += chunk.toString("utf8")
      if (stdoutBuf.length > 32_768) stdoutBuf = stdoutBuf.slice(-32_768)
    })

    child.stderr?.on("data", (chunk) => {
      stderrBuf += chunk.toString("utf8")
      if (stderrBuf.length > 32_768) stderrBuf = stderrBuf.slice(-32_768)
      if (this._loginChild === child && !this._cancelRequested && !this._loginMeta.url) {
        const m = LOGIN_URL_RE.exec(stderrBuf)
        if (m && (!tunnel || m[1].startsWith("https://"))) {
          this._loginMeta.url = m[1]
          this._emit()
          finishReady({
            ok: true,
            alreadyRunning: false,
            alreadyAuthenticated: false,
            url: m[1],
            auth: this.getSnapshot(),
          })
        }
      }
    })

    this._loginDonePromise = new Promise((resolveDone) => {
      const handleExit = async (code, spawnErr = null) => {
        if (this._loginChild === child) {
          this._loginChild = null
          this._loginMeta = null
        }
        const parsed = parseJsonLoose(stdoutBuf)
        const now = new Date().toISOString()

        if (this._cancelRequested || parsed?.cancelled === true) {
          this._cancelRequested = false
          finishReady({ ok: false, error: "Sign-in cancelled", auth: this.getSnapshot() })
          resolveDone({ authenticated: false, reason: "Sign-in cancelled" })
          return
        }

        if (parsed && parsed.authenticated === true) {
          const models = Array.isArray(parsed.available_models)
            ? parsed.available_models.filter((m) => typeof m === "string")
            : []
          this._everAuthenticated = true
          this._state = {
            status: "authenticated",
            authenticated: true,
            availableModels: models,
            lastCheckedAt: now,
            reason: models.length
              ? `Signed in to Google (${models.join(", ")})`
              : "Signed in to Google",
          }
          this._emit()
          finishReady({
            ok: true,
            alreadyAuthenticated: Boolean(parsed.already_authenticated),
            url: null,
            availableModels: models,
            auth: this.getSnapshot(),
          })
          resolveDone(this.getSnapshot())
          return
        }

        // If user clicked "Close Link" manually (or login process exited without verified authenticated=true),
        // immediately probe live Chrome auth state so the UI reflects truth accurately.
        if (!spawnErr && !this._stopped) {
          const probed = await this.probeAuthNow({ force: true }).catch(() => this.getSnapshot())
          finishReady({
            ok: Boolean(probed.authenticated),
            alreadyAuthenticated: false,
            url: null,
            error: probed.authenticated
              ? undefined
              : (stderrBuf.trim().slice(-240) || probed.reason || `gwm login exited with code ${code}`),
            auth: probed,
          })
          resolveDone(probed)
          return
        }

        const errMsg = spawnErr
          ? `Failed to start gwm login: ${spawnErr.message || spawnErr}`
          : stderrBuf.trim().slice(-240) || `gwm login exited with code ${code}`
        this._state = {
          status: this._everAuthenticated ? "expired" : "unauthenticated",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: errMsg,
        }
        this._emit()
        finishReady({ ok: false, error: errMsg, auth: this.getSnapshot() })
        resolveDone(this.getSnapshot())
      }

      child.once("error", (err) => handleExit(-1, err))
      child.once("exit", (code) => handleExit(code ?? -1, null))
    })

    this._emit()
    return readyPromise
  }

  async waitForLoginCompletion() {
    if (this._loginDonePromise) {
      return this._loginDonePromise
    }
    return this.getSnapshot()
  }

  async cancelWebLogin() {
    const child = this._loginChild
    if (!child || child.exitCode !== null) {
      return this.getSnapshot()
    }
    this._cancelRequested = true
    try {
      child.kill("SIGTERM")
    } catch {}
    const done = this._loginDonePromise
    if (done) {
      await Promise.race([
        done,
        new Promise((r) => setTimeout(r, 2500)),
      ])
    }
    if (this._loginChild === child && child.exitCode === null) {
      try {
        if (child.kill("SIGKILL")) await done
      } catch {}
    }
    return this.getSnapshot()
  }

  async stop() {
    this._stopped = true
    this.stopWatching()
    await this.cancelWebLogin()
  }
}
