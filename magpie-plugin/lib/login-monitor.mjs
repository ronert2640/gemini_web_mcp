import { spawn } from "node:child_process"
import crypto from "node:crypto"
import { findGwmBinary } from "./constants.mjs"

const LOGIN_URL_RE = /(https?:\/\/[^\s"'<>]+\/login\/([0-9a-fA-F]{24,128}))/

function timingSafeTokenEqual(a, b) {
  const ba = Buffer.from(String(a || ""), "utf8")
  const bb = Buffer.from(String(b || ""), "utf8")
  if (ba.length === 0 || ba.length !== bb.length) return false
  return crypto.timingSafeEqual(ba, bb)
}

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
    runtimeDir = null,
    loginLeasePath = null,
    getLocalPort = null,
    isBusy = () => false,
    onChange = null,
    disableBackgroundWatch = false,
  }) {
    this.gwmBin = findGwmBinary(gwmBin)
    this.getState = getState
    this.runtimeDir = runtimeDir
    this.loginLeasePath = loginLeasePath
    this.getLocalPort = getLocalPort
    this.isBusy = isBusy
    this.onChange = onChange
    this.disableBackgroundWatch = disableBackgroundWatch
    this._publicServiceBase = null

    this._everAuthenticated = false
    this._state = {
      status: "unknown", // unknown | checking | authenticated | unauthenticated | expired | logging_in | browser_offline
      authenticated: null,
      availableModels: [],
      lastCheckedAt: null,
      reason: "正在检测 Google 网页登录状态…",
    }

    this._loginChild = null
    this._loginMeta = null
    this._loginDonePromise = null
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
    const env = { ...process.env }
    if (st.cdpUrl) env.GWM_CDP_URL = st.cdpUrl
    if (this.runtimeDir) {
      env.GWM_LOCK_DIR = this.runtimeDir
      env.GWM_RUNTIME_DIR = this.runtimeDir
    }
    if (this.loginLeasePath) env.GWM_LOGIN_LEASE_FILE = this.loginLeasePath
    return env
  }

  setPublicServiceBase(rawUrl) {
    const s = String(rawUrl || "").trim()
    if (!s) return
    try {
      const u = new URL(s)
      if (u.protocol !== "http:" && u.protocol !== "https:") return
      let p = u.pathname || "/"
      if (!p.endsWith("/")) p = p.replace(/[^/]*$/, "")
      this._publicServiceBase = `${u.origin}${p}`
    } catch {}
  }

  _resolvePublicLoginUrl(meta) {
    if (!meta) return null
    if (meta.tunnel && meta.directUrl) return meta.directUrl
    if (meta.token) {
      if (this._publicServiceBase) {
        return `${this._publicServiceBase}login/${meta.token}`
      }
      const localPort = typeof this.getLocalPort === "function" ? Number(this.getLocalPort()) : 0
      if (Number.isInteger(localPort) && localPort > 0) {
        return `http://127.0.0.1:${localPort}/login/${meta.token}`
      }
    }
    return meta.directUrl || meta.url || null
  }

  getActiveLoginUpstream(token) {
    if (!this._loginChild || this._loginChild.exitCode !== null) return null
    const meta = this._loginMeta
    if (!meta || !meta.token || !meta.upstreamOrigin) return null
    if (!timingSafeTokenEqual(meta.token, token)) return null
    return {
      token: meta.token,
      upstreamOrigin: meta.upstreamOrigin,
      upstreamPort: meta.upstreamPort,
    }
  }

  async _isCdpReachable(cdpUrl) {
    if (!cdpUrl) return false
    try {
      const res = await fetch(`${String(cdpUrl).replace(/\/+$/, "")}/json/version`, {
        signal: AbortSignal.timeout(1200),
      })
      return res.ok
    } catch {
      return false
    }
  }

  /**
   * Ensure a persistent dedicated Chrome is running via `gwm up` before `gwm login`,
   * so Chrome stays alive with the new Google session after the login page closes.
   */
  async _ensurePersistentChromeUp(cdpUrl, env) {
    if (!cdpUrl) return false
    if (await this._isCdpReachable(cdpUrl)) return true
    await new Promise((resolve) => {
      let settled = false
      const done = () => {
        if (settled) return
        settled = true
        clearTimeout(timer)
        resolve()
      }
      let child
      try {
        child = spawn(this.gwmBin, ["up", "--cdp-url", cdpUrl], {
          env,
          stdio: ["ignore", "ignore", "ignore"],
        })
      } catch {
        done()
        return
      }
      const timer = setTimeout(() => {
        try {
          child.kill("SIGTERM")
        } catch {}
        done()
      }, 15_000)
      child.once("error", done)
      child.once("exit", done)
    })
    for (let i = 0; i < 10; i++) {
      if (await this._isCdpReachable(cdpUrl)) return true
      await new Promise((r) => setTimeout(r, 300))
    }
    return false
  }

  getSnapshot() {
    const active = Boolean(this._loginChild && this._loginChild.exitCode === null)
    const status = active ? "logging_in" : this._state.status
    const needsLogin =
      !active && (status === "unauthenticated" || status === "expired" || status === "browser_offline")
    const publicUrl = active ? this._resolvePublicLoginUrl(this._loginMeta) : null
    return {
      status,
      authenticated: this._state.authenticated,
      availableModels: [...this._state.availableModels],
      lastCheckedAt: this._state.lastCheckedAt,
      reason: active
        ? "等待在弹出的网页中完成 Google 账号登录…"
        : this._state.reason,
      needsLogin,
      login: {
        active,
        url: publicUrl,
        directUrl: active ? (this._loginMeta?.directUrl || null) : null,
        proxyPath: active && this._loginMeta?.token ? `/login/${this._loginMeta.token}` : null,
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
  markAuthExpired(reason = "检测到上游返回 GW_NOT_AUTHENTICATED，登录已失效，请再次点击「弹出网页登录」重新授权") {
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
            ? `无法检测登录状态（${res.stderr.trim().slice(0, 140)}），请点击「弹出网页登录」`
            : "无法连接 gwm / 专用 Chrome，点击「弹出网页登录」将自动拉起浏览器",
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
          reason: "专用 Chrome 尚未启动或 CDP 不可达，点击「弹出网页登录」将自动拉起浏览器并打开登录页",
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
            ? `已登录 Google 账号（可用模型：${models.join(", ")}）`
            : "已登录 Google 账号",
        }
      } else {
        const wasAuthed = this._everAuthenticated
        this._state = {
          status: wasAuthed ? "expired" : "unauthenticated",
          authenticated: false,
          availableModels: [],
          lastCheckedAt: now,
          reason: wasAuthed
            ? "Google 登录态已失效，请再次点击「弹出网页登录」重新授权"
            : "尚未登录 Google 账号，请点击「弹出网页登录」输入账号密码",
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
    tunnel = false,
    timeoutSec = 900,
    webHost = "127.0.0.1",
  } = {}) {
    if (this._stopped) {
      return { ok: false, error: "AuthLoginManager stopped", auth: this.getSnapshot() }
    }
    if (this._loginChild && this._loginChild.exitCode === null) {
      return {
        ok: true,
        alreadyRunning: true,
        alreadyAuthenticated: false,
        url: this._resolvePublicLoginUrl(this._loginMeta),
        directUrl: this._loginMeta?.directUrl || null,
        proxyPath: this._loginMeta?.token ? `/login/${this._loginMeta.token}` : null,
        auth: this.getSnapshot(),
      }
    }

    const st = this.getState?.() || {}
    const env = this._buildEnv()
    // Launch a persistent Chrome via `gwm up` if CDP is offline so Chrome stays alive after login closes.
    if (st.cdpUrl) {
      await this._ensurePersistentChromeUp(st.cdpUrl, env).catch(() => {})
    }

    const effectiveForce = Boolean(
      force ||
        this._state.status === "unauthenticated" ||
        this._state.status === "expired" ||
        this._state.status === "browser_offline",
    )
    // Bind `gwm login --web` on loopback 127.0.0.1 by default; server.mjs reverse-proxies /login/<token>
    // & /ws/<token> over the Magpie same-port subpath so zero extra firewall ports need to be opened.
    const effectiveWebHost = tunnel ? "127.0.0.1" : (webHost || "127.0.0.1")
    const args = ["login", "--web", "--web-host", effectiveWebHost, "--timeout-sec", String(timeoutSec)]
    if (st.cdpUrl) args.push("--cdp-url", st.cdpUrl)
    if (effectiveForce) args.push("--force")
    if (tunnel) args.push("--tunnel")

    let child
    try {
      child = spawn(this.gwmBin, args, {
        env,
        stdio: ["ignore", "pipe", "pipe"],
      })
    } catch (err) {
      return {
        ok: false,
        error: `无法启动 gwm login (${this.gwmBin}): ${err?.message || err}`,
        auth: this.getSnapshot(),
      }
    }

    this._loginChild = child
    this._loginMeta = {
      url: null,
      directUrl: null,
      token: null,
      upstreamOrigin: null,
      upstreamPort: null,
      tunnel: Boolean(tunnel),
      startedAt: new Date().toISOString(),
      expiresInSec: Number(timeoutSec) || 900,
    }
    this._emit()

    let stdoutBuf = ""
    let stderrBuf = ""
    let resolveReady
    const readyPromise = new Promise((r) => {
      resolveReady = r
    })
    let readySettled = false
    const finishReady = (payload) => {
      if (readySettled) return
      readySettled = true
      clearTimeout(bootTimer)
      resolveReady(payload)
    }

    const bootTimeoutMs = tunnel ? 90_000 : 60_000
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
        error: `等待网页登录链接超时${stderrBuf.trim() ? `: ${stderrBuf.trim().slice(-240)}` : ""}`,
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
      if (!this._loginMeta?.directUrl) {
        const m = LOGIN_URL_RE.exec(stderrBuf)
        if (m) {
          const directUrl = m[1]
          const token = m[2]
          let upstreamOrigin = null
          let upstreamPort = null
          try {
            const parsedUrl = new URL(directUrl)
            if (parsedUrl.hostname === "127.0.0.1" || parsedUrl.hostname === "localhost") {
              upstreamOrigin = `http://127.0.0.1:${parsedUrl.port}`
              upstreamPort = Number(parsedUrl.port)
            }
          } catch {}
          this._loginMeta.directUrl = directUrl
          this._loginMeta.token = token
          this._loginMeta.upstreamOrigin = upstreamOrigin
          this._loginMeta.upstreamPort = upstreamPort
          this._loginMeta.url = this._resolvePublicLoginUrl(this._loginMeta)
          this._emit()
          finishReady({
            ok: true,
            alreadyRunning: false,
            alreadyAuthenticated: false,
            url: this._loginMeta.url,
            directUrl,
            proxyPath: `/login/${token}`,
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
              ? `Google 账号登录成功（可用模型：${models.join(", ")}）`
              : "Google 账号登录成功",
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

        // If user clicked "关闭链接" manually (or login process exited without verified authenticated=true),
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
          ? `启动 gwm login 失败: ${spawnErr.message || spawnErr}`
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
    try {
      child.kill("SIGTERM")
    } catch {}
    if (this._loginDonePromise) {
      await Promise.race([
        this._loginDonePromise,
        new Promise((r) => setTimeout(r, 2500)),
      ])
    }
    if (child.exitCode === null) {
      try {
        child.kill("SIGKILL")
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
