import http from "node:http"
import https from "node:https"
import { Readable } from "node:stream"
import {
  DEFAULT_CDP_PORT,
  DEFAULT_LOCAL_HOST,
  DEFAULT_LOCAL_PORT,
  DEFAULT_MODE,
  DEFAULT_MODELS,
  DEFAULT_PACE_SEC,
  DEFAULT_SLOTS,
  DEFAULT_TOOL_BRIDGE,
  MAX_SLOTS,
  NPM_CHAT,
  PROVIDER_ID,
  PROVIDER_NAME,
  VIRTUAL_BASE_URL,
  buildModelsListResponse,
  toConfigModel,
} from "./lib/constants.mjs"
import {
  buildRemoteTargetUrl,
  ensureLocalService,
  parseAuthConfig,
  stopLocalService,
  unpackFetchArgs,
} from "./lib/auth.mjs"
import { defaultDataDir, readStoredApiKey } from "./lib/store.mjs"
import { AuthLoginManager } from "./lib/login-monitor.mjs"

const GEMINI_PATH_RE = /^\/(?:(?:raw|text)\/)?v1beta\/models\/([^/:]+):(streamGenerateContent|generateContent)$/
let gatewayWatch = null

function getOption(magpie, pluginOptions, key, fallback) {
  try {
    const val = magpie?.option?.(PROVIDER_ID, key)
    if (val !== undefined) return val
  } catch {}
  if (pluginOptions && pluginOptions[key] !== undefined) return pluginOptions[key]
  return fallback
}

function getBoolOption(magpie, pluginOptions, key, fallback = false) {
  const v = getOption(magpie, pluginOptions, key, fallback)
  if (typeof v === "boolean") return v
  if (v === "true" || v === "1") return true
  if (v === "false" || v === "0") return false
  return fallback
}

function getNumberOption(magpie, pluginOptions, key, fallback, { min = 0, max = Infinity, integer = false } = {}) {
  const raw = getOption(magpie, pluginOptions, key, fallback)
  // Guard against Magpie boolean switches (true/false) coercing to 1/0!
  if (typeof raw === "boolean" || raw === null || raw === "") return fallback
  const n = Number(raw)
  if (!Number.isFinite(n) || n < min || n > max) return fallback
  if (integer && !Number.isInteger(n)) return fallback
  return n
}

function isLocalProxyEnabled(magpie, pluginOptions) {
  const fallback = pluginOptions?.localProxy ?? pluginOptions?.local_proxy ?? true
  return getBoolOption(magpie, pluginOptions, "local_proxy", Boolean(fallback))
}

function envDefaultCdpPort() {
  const fromPort = Number(process.env.GWM_CDP_PORT)
  if (Number.isInteger(fromPort) && fromPort >= 1 && fromPort <= 65535) return fromPort
  const fromUrl = String(process.env.GWM_CDP_URL || "").trim()
  if (fromUrl) {
    try {
      const p = Number(new URL(fromUrl).port)
      if (Number.isInteger(p) && p >= 1 && p <= 65535) return p
    } catch {}
  }
  return DEFAULT_CDP_PORT
}

function watchLocalService(magpie, pluginOptions) {
  if (pluginOptions?.disableWatch) return
  let seenOn = false
  const tick = async () => {
    const wanted = isLocalProxyEnabled(magpie, pluginOptions)
    const port = getNumberOption(magpie, pluginOptions, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
    const hasExplicitCdp = getOption(magpie, pluginOptions, "cdp_port", undefined) !== undefined
    const cdpPort = hasExplicitCdp
      ? getNumberOption(magpie, pluginOptions, "cdp_port", envDefaultCdpPort(), { min: 1, max: 65535, integer: true })
      : undefined
    const hasExplicitSlots = getOption(magpie, pluginOptions, "slots", undefined) !== undefined
    const slots = hasExplicitSlots
      ? getNumberOption(magpie, pluginOptions, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
      : undefined
    const hasExplicitPace = getOption(magpie, pluginOptions, "pace_sec", undefined) !== undefined
    const paceSec = hasExplicitPace
      ? getNumberOption(magpie, pluginOptions, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
      : undefined
    const rawMode = getOption(magpie, pluginOptions, "default_mode", undefined)
    const defaultMode = rawMode !== undefined ? (String(rawMode) === "chat" ? "chat" : "task") : undefined
    const hasExplicitBridge = getOption(magpie, pluginOptions, "tool_bridge", undefined) !== undefined
    const toolBridge = hasExplicitBridge
      ? getBoolOption(magpie, pluginOptions, "tool_bridge", DEFAULT_TOOL_BRIDGE)
      : undefined
    if (wanted) {
      seenOn = true
      await ensureLocalService(port, {
        slots,
        cdpPort,
        paceSec,
        defaultMode,
        toolBridge,
        runtimeDir: pluginOptions?.runtimeDir,
        paceFile: pluginOptions?.paceFile,
        loginLeasePath: pluginOptions?.loginLeasePath,
        dataDir: pluginOptions?.dataDir,
        gwmBin: pluginOptions?.gwmBin,
        upstreamUrl: pluginOptions?.upstreamUrl,
      })
    } else if (seenOn) {
      await stopLocalService()
    }
  }
  if (gatewayWatch) clearInterval(gatewayWatch)
  gatewayWatch = setInterval(() => tick().catch(() => {}), 2500)
  gatewayWatch.unref?.()
  return tick().catch(() => {})
}

/** Fetch via node:http(s) with timeout: 0 so Node 22 Undici's 300s headersTimeout/bodyTimeout never aborts >5m requests. */
function longTimeoutFetch(url, init = {}) {
  const target = url instanceof URL ? url : new URL(typeof url === "string" ? url : url?.url || String(url))
  if (target.protocol !== "http:" && target.protocol !== "https:") {
    return Promise.reject(new TypeError(`Unsupported protocol: ${target.protocol}`))
  }
  const method = String(init?.method || "GET").toUpperCase()
  const signal = init?.signal
  const abortReason = () => signal?.reason ?? new DOMException("Aborted", "AbortError")
  if (signal?.aborted) return Promise.reject(abortReason())

  const reqHeaders = {}
  const srcHeaders = init?.headers
  if (srcHeaders) {
    if (srcHeaders instanceof Headers || typeof srcHeaders.forEach === "function") {
      srcHeaders.forEach((value, key) => { reqHeaders[key.toLowerCase()] = value })
    } else if (Array.isArray(srcHeaders)) {
      for (const [k, v] of srcHeaders) if (v !== undefined) reqHeaders[String(k).toLowerCase()] = v
    } else {
      for (const [k, v] of Object.entries(srcHeaders)) if (v !== undefined) reqHeaders[k.toLowerCase()] = v
    }
  }
  delete reqHeaders.host
  delete reqHeaders.connection
  delete reqHeaders["transfer-encoding"]

  let reqBody = null
  if (init?.body !== undefined && init?.body !== null && method !== "GET" && method !== "HEAD") {
    const b = init.body
    if (typeof b === "string") reqBody = Buffer.from(b, "utf8")
    else if (Buffer.isBuffer(b)) reqBody = b
    else if (b instanceof ArrayBuffer) reqBody = Buffer.from(b)
    else if (ArrayBuffer.isView(b)) reqBody = Buffer.from(b.buffer, b.byteOffset, b.byteLength)
    else return Promise.reject(new TypeError("Unsupported request body type"))
    reqHeaders["content-length"] = String(reqBody.byteLength)
  } else {
    delete reqHeaders["content-length"]
  }

  return new Promise((resolve, reject) => {
    let settled = false
    let resRef = null
    let req = null
    const cleanup = () => signal?.removeEventListener?.("abort", onAbort)
    const rejectOnce = (err) => {
      if (settled) return
      settled = true
      cleanup()
      reject(err)
    }
    const onAbort = () => {
      const err = abortReason()
      req?.destroy(err)
      resRef?.destroy(err)
      rejectOnce(err)
    }
    signal?.addEventListener?.("abort", onAbort, { once: true })

    const transport = target.protocol === "https:" ? https : http
    req = transport.request(target, { method, headers: reqHeaders, timeout: 0 }, (res) => {
      resRef = res
      const status = res.statusCode || 200
      const resHeaders = new Headers()
      for (const [k, v] of Object.entries(res.headers)) {
        if (Array.isArray(v)) for (const item of v) resHeaders.append(k, item)
        else if (v !== undefined) resHeaders.set(k, String(v))
      }
      const noBody = method === "HEAD" || status === 101 || status === 204 || status === 205 || status === 304
      res.once("end", cleanup)
      res.once("close", cleanup)
      let stream = null
      if (noBody) {
        res.resume()
      } else {
        res.once("error", cleanup)
        stream = Readable.toWeb(res)
      }
      if (settled) {
        res.destroy()
        return
      }
      settled = true
      resolve(new Response(stream, { status, statusText: res.statusMessage || "", headers: resHeaders }))
    })
    req.setTimeout(0)
    req.on("socket", (socket) => socket.setTimeout(0))
    req.on("error", (err) => {
      if (settled) {
        if (resRef && !resRef.destroyed) resRef.destroy(err)
      } else {
        rejectOnce(err)
      }
    })
    if (reqBody !== null) req.end(reqBody)
    else req.end()
  })
}

export const GwmPlugin = async (input = {}, options = {}) => {
  const magpie = input?.magpie
  const fetchImpl = options.fetchImpl || options.fetch || longTimeoutFetch
  // Lazy activation: do NOT write state.json, bind 127.0.0.1:14330, or schedule auth probes
  // on unsigned-in plugin load. Start the local service watcher only once an account signs in
  // or an authenticated request arrives.
  let localWatchActivated = false
  const activateLocalWatch = () => {
    if (localWatchActivated || options?.disableWatch) return
    localWatchActivated = true
    watchLocalService(magpie, options)
  }

  return {
    auth: {
      provider: PROVIDER_ID,
      options: [
        {
          key: "local_proxy",
          type: "boolean",
          label: "Local Rust Gateway",
          labels: { zh: "启用本机 Rust 网关" },
          description: "Run the bundled loopback Rust gwm engine on 127.0.0.1 to drive your local Chrome profile",
          descriptions: { zh: "在本机 127.0.0.1 运行内置 Rust gwm 引擎，用于连接专用 Chrome 浏览器" },
          default: true,
        },
        {
          key: "tool_bridge",
          type: "boolean",
          label: "Experimental Tool Call Bridge",
          labels: { zh: "实验性工具调用桥接" },
          description: "Enable XML prompt bridge for OpenAI/Anthropic function tools (off by default)",
          descriptions: { zh: "开启后通过提示词桥接模拟 OpenAI / Anthropic 工具调用（默认关闭）" },
          default: DEFAULT_TOOL_BRIDGE,
        },
      ],
      methods: [
        {
          type: "oauth",
          label: "Sign in with Google via Web Login (Recommended)",
          labels: { zh: "弹出网页登录 Google 账号（推荐）" },
          async authorize(_inputs, ctx) {
            const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
            const cdpPort = getNumberOption(magpie, options, "cdp_port", envDefaultCdpPort(), { min: 1, max: 65535, integer: true })
            const slots = getNumberOption(magpie, options, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
            const paceSec = getNumberOption(magpie, options, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
            const defaultMode = String(getOption(magpie, options, "default_mode", DEFAULT_MODE)) === "chat" ? "chat" : "task"
            const toolBridge = getBoolOption(magpie, options, "tool_bridge", DEFAULT_TOOL_BRIDGE)
            const svc = await ensureLocalService(port, {
              slots,
              cdpPort,
              paceSec,
              defaultMode,
              toolBridge,
              runtimeDir: options.runtimeDir,
              paceFile: options.paceFile,
              loginLeasePath: options.loginLeasePath,
              dataDir: options.dataDir,
              gwmBin: options.gwmBin,
              upstreamUrl: options.upstreamUrl,
            })
            const monitor =
              svc?.authMonitor ||
              new AuthLoginManager({
                gwmBin: options.gwmBin,
                getState: () => ({ cdpUrl: `http://127.0.0.1:${cdpPort}` }),
                runtimeDir: options.runtimeDir,
                loginLeasePath: options.loginLeasePath,
                disableBackgroundWatch: true,
              })
            const onAbort = () => {
              monitor.cancelWebLogin().catch(() => {})
            }
            if (ctx?.signal?.aborted) {
              await monitor.cancelWebLogin().catch(() => {})
              return { type: "failed", error: "Sign-in cancelled" }
            }
            ctx?.signal?.addEventListener?.("abort", onAbort, { once: true })
            // Always pass `force: true` when the user explicitly clicks Web Login:
            // opens the interactive browser login window immediately (<1s) for both first-time sign-in
            // and re-login / account switching. (Users who want to bind without a popup have method #2.)
            const started = await monitor.startWebLogin({ force: true, timeoutSec: 900 })
            if (ctx?.signal?.aborted) {
              await monitor.cancelWebLogin().catch(() => {})
              return { type: "failed", error: "Sign-in cancelled" }
            }
            if (!started.ok) {
              throw new Error(started.error || "Failed to start Web Login; verify Chrome is installed")
            }
            return {
              url: started.url || "",
              method: "auto",
              instructions:
                "Sign in to your Google account in the opened page; after login completes, close the page to finish binding.",
              async callback(_code, cbCtx) {
                const onCbAbort = () => {
                  monitor.cancelWebLogin().catch(() => {})
                }
                if (cbCtx?.signal?.aborted) {
                  await monitor.cancelWebLogin().catch(() => {})
                  return { type: "failed", error: "Sign-in cancelled" }
                }
                cbCtx?.signal?.addEventListener?.("abort", onCbAbort, { once: true })
                try {
                  const done = await monitor.waitForLoginCompletion()
                  if (cbCtx?.signal?.aborted) {
                    return { type: "failed", error: "Sign-in cancelled" }
                  }
                  if (done?.authenticated) {
                    activateLocalWatch()
                    return { type: "success", key: "local" }
                  }
                  return {
                    type: "failed",
                    error: done?.reason || "Google sign-in not detected yet; please try again",
                  }
                } finally {
                  cbCtx?.signal?.removeEventListener?.("abort", onCbAbort)
                }
              },
            }
          },
        },
        {
          type: "api",
          label: "Local Chrome CDP (Already Signed In)",
          labels: { zh: "本机已有登录态（直接绑定）" },
          prompts: [
            {
              type: "text",
              key: "key",
              message: 'Enter "local" to bind your existing local Chrome CDP session',
              messages: { zh: '输入 "local" 以直接绑定本机已登录的 Chrome 会话' },
              placeholder: "local",
            },
          ],
          async callback(inputs = {}) {
            activateLocalWatch()
            return { type: "success", key: String(inputs?.key || "local").trim() || "local" }
          },
        },
        {
          type: "api",
          label: "Remote GWM Gateway (SSH Tunnel + Bearer Token)",
          labels: { zh: "远端 GWM 网关（SSH 隧道 + 令牌）" },
          prompts: [
            {
              type: "text",
              key: "baseUrl",
              message: "Remote GWM gateway base URL (e.g. http://127.0.0.1:8765/raw)",
              messages: { zh: "远端 GWM 网关地址（例如 http://127.0.0.1:8765/raw）" },
              placeholder: "http://127.0.0.1:8765/raw",
            },
            {
              type: "text",
              key: "token",
              message: "Bearer token (GWM_GATEWAY_TOKEN)",
              messages: { zh: "网关访问令牌（GWM_GATEWAY_TOKEN）" },
              placeholder: "gwm_...",
            },
          ],
          async callback(inputs = {}) {
            const baseUrl = String(inputs?.baseUrl || "").trim().replace(/\/+$/, "")
            if (!/^https?:\/\//i.test(baseUrl)) {
              return { type: "failed", error: "Remote gateway URL must start with http:// or https://" }
            }
            const apiKey = String(inputs?.token || inputs?.apiKey || "").trim()
            return { type: "success", key: JSON.stringify({ baseUrl, apiKey }) }
          },
        },
      ],
      async loader(getAuth) {
        const stored =
          typeof getAuth === "function" ? await Promise.resolve().then(() => getAuth()).catch(() => null) : getAuth
        if (!stored) return {}
        const parsedAuth = parseAuthConfig(stored.key || stored.access || stored)

        return {
          apiKey: parsedAuth.apiKey || "gwm-magpie-local",
          baseURL: VIRTUAL_BASE_URL,
          async fetch(reqInput, init = {}) {
            const { url, method, headers, body: rawReqBody, signal } = await unpackFetchArgs(reqInput, init)

            // Remote GWM gateway mode
            if (parsedAuth.mode === "remote") {
              const target = buildRemoteTargetUrl(url, parsedAuth.baseUrl)
              if (parsedAuth.apiKey && !headers.has("authorization")) {
                headers.set("authorization", `Bearer ${parsedAuth.apiKey}`)
              }
              try {
                if (parsedAuth.apiKey && GEMINI_PATH_RE.test(new URL(target).pathname) && !headers.has("x-goog-api-key")) {
                  headers.set("x-goog-api-key", parsedAuth.apiKey)
                }
              } catch {}
              const forwardInit = { ...init, method, headers, signal }
              if (rawReqBody !== undefined && method !== "GET" && method !== "HEAD") forwardInit.body = rawReqBody
              return fetchImpl(target, forwardInit)
            }

            // Local mode: delegate straight to the local sidecar (backed by single-binary Rust `gwm gateway`)
            if (!isLocalProxyEnabled(magpie, options) && !options.upstreamUrl) {
              return new Response(
                JSON.stringify({
                  error: {
                    message: "Local GWM proxy is disabled (enable local_proxy or configure a remote gateway URL)",
                    code: "GW_BROWSER_UNAVAILABLE",
                  },
                }),
                { status: 503, headers: { "Content-Type": "application/json; charset=utf-8" } },
              )
            }
            const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
            const cdpPort = getNumberOption(magpie, options, "cdp_port", envDefaultCdpPort(), { min: 1, max: 65535, integer: true })
            const slots = getNumberOption(magpie, options, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
            const paceSec = getNumberOption(magpie, options, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
            const defaultMode = String(getOption(magpie, options, "default_mode", DEFAULT_MODE)) === "chat" ? "chat" : "task"
            const toolBridge = getBoolOption(magpie, options, "tool_bridge", DEFAULT_TOOL_BRIDGE)

            const parsedUrl = new URL(url, `http://${DEFAULT_LOCAL_HOST}:${port}`)
            if (method === "GET" && parsedUrl.pathname.endsWith("/models")) {
              return new Response(JSON.stringify(buildModelsListResponse()), {
                status: 200,
                headers: { "Content-Type": "application/json; charset=utf-8" },
              })
            }

            activateLocalWatch()
            const svc = await ensureLocalService(port, {
              slots,
              cdpPort,
              paceSec,
              defaultMode,
              toolBridge,
              runtimeDir: options.runtimeDir,
              paceFile: options.paceFile,
              loginLeasePath: options.loginLeasePath,
              dataDir: options.dataDir,
              gwmBin: options.gwmBin,
              upstreamUrl: options.upstreamUrl,
            })
            if (!svc || (svc.listening === false && !svc.reused)) {
              return new Response(
                JSON.stringify({
                  error: {
                    message: "Local GWM sidecar gateway is unavailable or port is occupied",
                    code: "GW_BROWSER_UNAVAILABLE",
                  },
                }),
                { status: 503, headers: { "Content-Type": "application/json; charset=utf-8" } },
              )
            }
            const activePort = svc.port || port
            // Magpie always sends OpenAI harness fields (max_tokens, stream_options, temperature, etc.)
            // to @ai-sdk/openai-compatible providers; route /v1/* through Rust gwm's lossless /raw/v1/* profile.
            const forwardPath = parsedUrl.pathname.startsWith("/v1/")
              ? `/raw${parsedUrl.pathname}`
              : parsedUrl.pathname
            const target = `http://${DEFAULT_LOCAL_HOST}:${activePort}${forwardPath}${parsedUrl.search}`
            const localApiKey = svc?.store?.get?.()?.apiKey || readStoredApiKey(options.dataDir || defaultDataDir())
            if (localApiKey) {
              headers.set("authorization", `Bearer ${localApiKey}`)
            } else if (headers.get("authorization") === "Bearer gwm-magpie-local") {
              headers.delete("authorization")
            }
            if (!headers.has("content-type")) headers.set("content-type", "application/json")
            const forwardInit = { ...init, method, headers, signal }
            if (rawReqBody !== undefined && method !== "GET" && method !== "HEAD") forwardInit.body = rawReqBody
            const upstreamRes = await fetchImpl(target, forwardInit)
            // Translate GW_NOT_AUTHENTICATED into HTTP 401 so Magpie's gateway immediately marks the
            // account as lapsed ("Sign-in required") and shows its native "Sign in again" button.
            if (upstreamRes.headers?.get?.("x-gw-error-tag") === "GW_NOT_AUTHENTICATED" && upstreamRes.status !== 401) {
              const errBody = await upstreamRes.text().catch(() => "")
              const outHeaders = new Headers(upstreamRes.headers)
              outHeaders.delete("content-length")
              return new Response(errBody, { status: 401, headers: outHeaders })
            }
            return upstreamRes
          },
        }
      },
      async usage(getAuth, _provider, opts = {}) {
        const stored =
          typeof getAuth === "function" ? await Promise.resolve().then(() => getAuth()).catch(() => null) : getAuth
        if (!stored) {
          return {
            plan: "Gemini Web",
            signIn: "expired",
            error: "Google Web sign-in required; sign in first",
            windows: [],
            actions: [],
          }
        }
        const parsedAuth = parseAuthConfig(stored?.key || stored?.access || stored)
        if (parsedAuth.mode === "remote") {
          return { plan: "Remote GWM", signIn: "kept", windows: [] }
        }
        activateLocalWatch()
        const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
        const cdpPort = getNumberOption(magpie, options, "cdp_port", envDefaultCdpPort(), { min: 1, max: 65535, integer: true })
        const svc = await ensureLocalService(port, {
          cdpPort,
          runtimeDir: options.runtimeDir,
          paceFile: options.paceFile,
          loginLeasePath: options.loginLeasePath,
          dataDir: options.dataDir,
          gwmBin: options.gwmBin,
          upstreamUrl: options.upstreamUrl,
        })
        const monitor =
          svc?.authMonitor ||
          new AuthLoginManager({
            gwmBin: options.gwmBin,
            getState: () => ({ cdpUrl: `http://127.0.0.1:${cdpPort}` }),
            runtimeDir: options.runtimeDir,
            loginLeasePath: options.loginLeasePath,
            disableBackgroundWatch: true,
          })
        let snap = monitor.getSnapshot()
        if (opts?.asked || snap.authenticated === null) {
          snap = await monitor.probeAuthNow({ force: Boolean(opts?.asked) })
        }
        if (snap.authenticated === true) {
          return {
            plan: "Gemini Web",
            signIn: "kept",
            windows: [],
            actions: [
              {
                id: "clear-login",
                label: "Clear Google Sign-In",
                labels: { zh: "清除登录状态" },
                confirm: "Clear Google Web sign-in cookies in the dedicated Chrome profile? You will need to sign in again.",
                confirms: { zh: "确定清除专用 Chrome 里的 Google 登录状态？（清除后将提示重新登录）" },
              },
            ],
          }
        }
        return {
          plan: "Gemini Web",
          signIn: "expired",
          error: "Google Web sign-in has expired; sign in again",
          windows: [],
          actions: [],
        }
      },
      async action(getAuth, _provider, req = {}) {
        if (req?.id !== "clear-login") {
          throw new Error(`Unsupported action: ${req?.id || "unknown"}`)
        }
        const stored =
          typeof getAuth === "function" ? await Promise.resolve().then(() => getAuth()).catch(() => null) : getAuth
        if (!stored) {
          return {
            message: "No local Google Web sign-in is configured.",
            messages: { zh: "当前尚未绑定本机 Google 登录态。" },
          }
        }
        const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
        const cdpPort = getNumberOption(magpie, options, "cdp_port", envDefaultCdpPort(), { min: 1, max: 65535, integer: true })
        const svc = await ensureLocalService(port, {
          cdpPort,
          runtimeDir: options.runtimeDir,
          paceFile: options.paceFile,
          loginLeasePath: options.loginLeasePath,
          dataDir: options.dataDir,
          gwmBin: options.gwmBin,
          upstreamUrl: options.upstreamUrl,
        })
        const monitor =
          svc?.authMonitor ||
          new AuthLoginManager({
            gwmBin: options.gwmBin,
            getState: () => ({ cdpUrl: `http://127.0.0.1:${cdpPort}` }),
            runtimeDir: options.runtimeDir,
            loginLeasePath: options.loginLeasePath,
            disableBackgroundWatch: true,
          })
        await monitor.clearChromeLogin()
        return {
          message: "Cleared Google Web sign-in. Click Sign in again to authorize.",
          messages: { zh: "已清除专用 Chrome 中的 Google 登录状态，请点击「重新登录」弹出网页重新授权。" },
        }
      },
    },

    async config(config) {
      config.provider ??= {}
      const existing = config.provider[PROVIDER_ID] ?? {}
      const defaultMap = Object.fromEntries(DEFAULT_MODELS.map((m) => [m.id, toConfigModel(m)]))
      config.provider[PROVIDER_ID] = {
        name: PROVIDER_NAME,
        npm: NPM_CHAT,
        api: VIRTUAL_BASE_URL,
        ...existing,
        models: { ...defaultMap, ...(existing.models ?? {}) },
      }
    },

    provider: {
      id: PROVIDER_ID,
      async models(providerOrGetAuth) {
        const provider = typeof providerOrGetAuth === "object" && providerOrGetAuth !== null ? providerOrGetAuth : {}
        const base = Object.fromEntries(DEFAULT_MODELS.map((m) => [m.id, toConfigModel(m)]))
        return { ...base, ...(provider.models ?? {}) }
      },
    },
  }
}
