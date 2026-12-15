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
  const n = Number(getOption(magpie, pluginOptions, key, fallback))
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

export const GwmPlugin = async (input = {}, options = {}) => {
  const magpie = input?.magpie
  const fetchImpl = options.fetchImpl || globalThis.fetch
  watchLocalService(magpie, options)

  return {
    auth: {
      provider: PROVIDER_ID,
      options: [
        { key: "local_proxy", type: "boolean", label: "Local Sidecar Gateway & Console", description: "Run loopback HTTP gateway (Rust gwm) and Magpie sidebar console on 127.0.0.1", default: true },
        { key: "port", type: "number", label: "Sidecar Port", description: `Loopback port for the local console (default ${DEFAULT_LOCAL_PORT})`, default: DEFAULT_LOCAL_PORT },
        { key: "cdp_port", type: "number", label: "Chrome CDP Port", description: `Local Chrome remote debugging port (default ${DEFAULT_CDP_PORT})`, default: DEFAULT_CDP_PORT },
        { key: "slots", type: "number", label: "Cooperative Slot Count", description: "Number of cooperative flock browser slots (1–12, default 5)", default: DEFAULT_SLOTS },
        {
          key: "default_mode",
          type: "select",
          label: "Default Execution Mode",
          description: "Default mode when bare model ID is requested without explicit effort",
          default: DEFAULT_MODE,
          options: [
            { value: "task", label: "Native Task (default)" },
            { value: "chat", label: "Temporary Chat" },
          ],
        },
        { key: "pace_sec", type: "number", label: "Launch Pacing (seconds)", description: "Minimum monotonic spacing between slot launches (default 2s)", default: DEFAULT_PACE_SEC },
        { key: "tool_bridge", type: "boolean", label: "Tool Call Bridge", description: "Optional XML prompt bridge for OpenAI/Anthropic function tools (off by default)", default: DEFAULT_TOOL_BRIDGE },
      ],
      methods: [
        {
          type: "oauth",
          label: "Sign in with Google via Web Login (Recommended)",
          labels: { zh: "弹出网页登录 Google 账号（推荐）" },
          async authorize() {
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
            if (monitor.getSnapshot().authenticated === true) {
              return {
                url: "",
                method: "auto",
                opened: true,
                instructions: "已检测到专用 Chrome 处于已登录状态，正在自动完成 Magpie 绑定…",
                async callback() {
                  return { type: "success", key: "local" }
                },
              }
            }
            const started = await monitor.startWebLogin({ force: false, timeoutSec: 900 })
            if (!started.ok) {
              throw new Error(started.error || "无法启动网页登录，请确认系统已安装 Chrome")
            }
            if (started.alreadyAuthenticated) {
              return {
                url: "",
                method: "auto",
                opened: true,
                instructions: "已检测到专用 Chrome 处于已登录状态，正在自动完成 Magpie 绑定…",
                async callback() {
                  return { type: "success", key: "local" }
                },
              }
            }
            return {
              url: started.url || "",
              method: "auto",
              instructions:
                "请在弹出的网页中输入 Google 账号密码完成登录；登录成功后页面将自动倒计时关闭（或手动点击「关闭链接」），Magpie 将自动更新为已登录状态。",
              async callback() {
                const done = await monitor.waitForLoginCompletion()
                if (done?.authenticated) {
                  return { type: "success", key: "local" }
                }
                return {
                  type: "failed",
                  error: done?.reason || "尚未检测到 Google 登录成功，请重新点击登录",
                }
              },
            }
          },
        },
        {
          type: "api",
          label: "Local Chrome CDP (Already Signed In)",
          labels: { zh: "本机已有登录态（直接绑定）" },
          prompts: [{ type: "text", key: "key", message: 'Enter "local" to bind existing local Chrome CDP session', placeholder: "local" }],
          async callback(inputs = {}) {
            return { type: "success", key: String(inputs?.key || "local").trim() || "local" }
          },
        },
        {
          type: "api",
          label: "Remote GWM Gateway (SSH Tunnel + Bearer Token)",
          labels: { zh: "远端 GWM 网关（SSH 隧道 + 令牌）" },
          prompts: [
            { type: "text", key: "baseUrl", message: "Remote GWM gateway base URL (e.g. http://127.0.0.1:8765/raw)", placeholder: "http://127.0.0.1:8765/raw" },
            { type: "text", key: "token", message: "Bearer token (GWM_GATEWAY_TOKEN)", placeholder: "gwm_..." },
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
            return fetchImpl(target, forwardInit)
          },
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
