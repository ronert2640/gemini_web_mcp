import path from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import {
  DEFAULT_CDP_PORT,
  DEFAULT_LOCAL_HOST,
  DEFAULT_LOCAL_PORT,
  DEFAULT_MODE,
  DEFAULT_MODELS,
  DEFAULT_PACE_SEC,
  DEFAULT_SLOTS,
  DEFAULT_TIMEOUT_SEC,
  DEFAULT_TOOL_BRIDGE,
  MAX_SLOTS,
  NPM_CHAT,
  PROVIDER_ID,
  PROVIDER_NAME,
  makeAgmError,
  toConfigModel,
} from "./lib/constants.mjs"
import { CooperativeSlotPool } from "./lib/slot-pool.mjs"
import { StateStore, defaultDataDir } from "./lib/store.mjs"
import {
  buildModelsListResponse,
  buildProtocolErrorResponse,
  executeProtocolRequest,
  parseAnthropicRequest,
  parseChatRequest,
  parseGeminiRequest,
  parseResponsesRequest,
  parseTimeoutHeader,
} from "./lib/translator.mjs"

export const VIRTUAL_BASE_URL = "https://agm-magpie-plugin.local/v1"
const HERE = path.dirname(fileURLToPath(import.meta.url))
const GEMINI_PATH_RE = /^\/(?:(?:raw|text)\/)?v1beta\/models\/([^/:]+):(streamGenerateContent|generateContent)$/

let localServerPromise = null
let gatewayWatch = null
let directPoolRef = null
let directPoolSig = ""

function getOption(magpie, pluginOptions, key, fallback) {
  if (pluginOptions && pluginOptions[key] !== undefined) return pluginOptions[key]
  try {
    const val = magpie?.option?.(PROVIDER_ID, key)
    return val === undefined ? fallback : val
  } catch {
    return fallback
  }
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

function getDirectPool({ slots, cdpPort, paceSec, runtimeDir, paceFile, loginLeasePath, workerExecutor }) {
  const sig = JSON.stringify({ slots, cdpPort, paceSec, runtimeDir, paceFile, loginLeasePath })
  if (!directPoolRef || directPoolSig !== sig || workerExecutor) {
    directPoolRef = new CooperativeSlotPool({
      slots,
      cdpPort,
      paceSec,
      runtimeDir,
      paceFile,
      loginLeasePath,
      ...(workerExecutor ? { workerExecutor } : {}),
    })
    directPoolSig = sig
  }
  return directPoolRef
}

async function probeExistingGateway(port) {
  try {
    const res = await fetch(`http://${DEFAULT_LOCAL_HOST}:${port}/health`, {
      signal: AbortSignal.timeout(1200),
    })
    if (!res.ok) return false
    const data = await res.json().catch(() => null)
    return Boolean(data?.ok && data?.service === PROVIDER_ID)
  } catch {
    return false
  }
}

function ensureLocalService(port, serviceOpts = {}) {
  if (!localServerPromise) {
    localServerPromise = (async () => {
      if (await probeExistingGateway(port)) {
        return { port, reused: true, stop: async () => {} }
      }
      const m = await import(pathToFileURL(path.join(HERE, "server.mjs")).href)
      return m.startServer({
        port,
        slots: serviceOpts.slots,
        cdpPort: serviceOpts.cdpPort,
        defaultMode: serviceOpts.defaultMode,
        paceSec: serviceOpts.paceSec,
        toolBridge: serviceOpts.toolBridge,
        runtimeDir: serviceOpts.runtimeDir,
        paceFile: serviceOpts.paceFile,
        loginLeasePath: serviceOpts.loginLeasePath,
        dataDir: serviceOpts.dataDir,
        driver: serviceOpts.driver,
        silentOnBusy: true,
        releaseOnStdinEnd: Boolean(process.versions?.bun || process.env.MAGPIE_PLUGIN_HOST),
      })
    })().catch((err) => {
      localServerPromise = null
      console.error(`[${PROVIDER_ID}] failed to start local gateway:`, err?.message || err)
      return null
    })
  }
  return localServerPromise
}

export async function stopLocalService() {
  const pending = localServerPromise
  localServerPromise = null
  const svc = await pending?.catch(() => null)
  try {
    await svc?.stop?.()
  } catch {}
}

function isLocalProxyEnabled(magpie, pluginOptions) {
  if (pluginOptions?.localProxy === false || pluginOptions?.local_proxy === false) return false
  if (pluginOptions?.localProxy === true || pluginOptions?.local_proxy === true) return true
  return getBoolOption(magpie, pluginOptions, "local_proxy", true)
}

function watchLocalService(magpie, pluginOptions) {
  if (pluginOptions?.disableWatch) return
  let seenOn = false
  const tick = async () => {
    const wanted = isLocalProxyEnabled(magpie, pluginOptions)
    const port = getNumberOption(magpie, pluginOptions, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
    const slots = getNumberOption(magpie, pluginOptions, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
    const cdpPort = getNumberOption(magpie, pluginOptions, "cdp_port", DEFAULT_CDP_PORT, { min: 1, max: 65535, integer: true })
    const paceSec = getNumberOption(magpie, pluginOptions, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
    const defaultMode = String(getOption(magpie, pluginOptions, "default_mode", DEFAULT_MODE)) === "chat" ? "chat" : "task"
    const toolBridge = getBoolOption(magpie, pluginOptions, "tool_bridge", DEFAULT_TOOL_BRIDGE)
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
        driver: pluginOptions?.driver,
      })
    } else if (seenOn && localServerPromise) {
      await stopLocalService()
    }
  }
  if (gatewayWatch) clearInterval(gatewayWatch)
  gatewayWatch = setInterval(() => tick().catch(() => {}), 2500)
  gatewayWatch.unref?.()
  return tick().catch(() => {})
}

/**
 * Parse stored Magpie auth credential into `{ mode: "local" }` or
 * `{ mode: "remote", baseUrl, apiKey }`.
 */
export function parseAuthConfig(rawKey) {
  if (rawKey && typeof rawKey === "object") {
    const baseUrl = String(rawKey.baseUrl || rawKey.url || "").trim().replace(/\/+$/, "")
    const apiKey = String(rawKey.apiKey || rawKey.token || rawKey.access || "").trim()
    if (baseUrl) return { mode: "remote", baseUrl, apiKey }
    if (rawKey.key) return parseAuthConfig(rawKey.key)
    return { mode: "local", apiKey }
  }
  const s = String(rawKey || "").trim()
  if (!s || s.toLowerCase() === "local") return { mode: "local", apiKey: "" }
  if (s.startsWith("{")) {
    try {
      const parsed = JSON.parse(s)
      if (parsed && typeof parsed === "object") {
        const baseUrl = String(parsed.baseUrl || parsed.url || "").trim().replace(/\/+$/, "")
        const apiKey = String(parsed.apiKey || parsed.token || "").trim()
        if (baseUrl) return { mode: "remote", baseUrl, apiKey }
      }
    } catch {}
  }
  const spaceMatch = /^(https?:\/\/\S+)\s+(\S+)$/i.exec(s)
  if (spaceMatch) {
    return { mode: "remote", baseUrl: spaceMatch[1].replace(/\/+$/, ""), apiKey: spaceMatch[2] }
  }
  if (/^https?:\/\//i.test(s)) {
    return { mode: "remote", baseUrl: s.replace(/\/+$/, ""), apiKey: "" }
  }
  return { mode: "local", apiKey: s }
}

function buildRemoteTargetUrl(url, remoteBaseUrl) {
  const raw = String(url || "")
  const base = remoteBaseUrl.replace(/\/+$/, "")
  const baseHasV1 = base.endsWith("/v1")
  if (raw.startsWith(VIRTUAL_BASE_URL)) {
    const suffix = raw.slice(VIRTUAL_BASE_URL.length)
    if (baseHasV1) return `${base}${suffix}`
    return `${base}/v1${suffix}`
  }
  if (/^https?:\/\//i.test(raw)) {
    try {
      const parsed = new URL(raw)
      if (parsed.hostname === "agm-magpie-plugin.local") {
        const pathAndQuery = `${parsed.pathname}${parsed.search}`
        if (baseHasV1 && pathAndQuery.startsWith("/v1/")) {
          return `${base}${pathAndQuery.slice(3)}`
        }
        return `${base}${pathAndQuery}`
      }
    } catch {}
    return raw
  }
  const cleanPath = raw.startsWith("/") ? raw : `/${raw}`
  if (baseHasV1 && cleanPath.startsWith("/v1/")) return `${base}${cleanPath.slice(3)}`
  return `${base}${cleanPath}`
}

function headerValue(headersLike, name) {
  if (!headersLike) return undefined
  const lower = name.toLowerCase()
  if (headersLike instanceof Headers) return headersLike.get(lower) ?? undefined
  for (const [k, v] of Object.entries(headersLike)) {
    if (k.toLowerCase() === lower) return Array.isArray(v) ? v[0] : v
  }
  return undefined
}

function parseRouteAndBody(pathname, body, { defaultMode }) {
  const rawMode = pathname.startsWith("/raw/")
  const normalized = pathname.replace(/^\/(?:raw|text)(?=\/)/, "")

  const geminiMatch = GEMINI_PATH_RE.exec(pathname)
  if (geminiMatch) {
    const modelFromPath = decodeURIComponent(geminiMatch[1])
    const isStream = geminiMatch[2] === "streamGenerateContent"
    return parseGeminiRequest(body, modelFromPath, { defaultMode, rawMode, stream: isStream })
  }
  if (normalized === "/v1/messages" || normalized.endsWith("/messages")) {
    return parseAnthropicRequest(body, { defaultMode, rawMode })
  }
  if (normalized === "/v1/responses" || normalized.endsWith("/responses")) {
    return parseResponsesRequest(body, { defaultMode, rawMode })
  }
  return parseChatRequest(body, { defaultMode, rawMode })
}

export const AgmPlugin = async (input = {}, options = {}) => {
  const magpie = input?.magpie
  const fetchImpl = options.fetchImpl || globalThis.fetch
  watchLocalService(magpie, options)

  return {
    auth: {
      provider: PROVIDER_ID,
      options: [
        {
          key: "local_proxy",
          type: "boolean",
          label: "Local Sidecar Gateway & Console",
          description: "Run loopback HTTP gateway and Magpie sidebar console on 127.0.0.1",
          default: true,
        },
        {
          key: "port",
          type: "number",
          label: "Sidecar Port",
          description: "Loopback port for the local gateway and console (default 14329)",
          default: DEFAULT_LOCAL_PORT,
        },
        {
          key: "cdp_port",
          type: "number",
          label: "Chrome CDP Port",
          description: "Local Chrome remote debugging port (default 29229)",
          default: DEFAULT_CDP_PORT,
        },
        {
          key: "slots",
          type: "number",
          label: "Cooperative Slot Count",
          description: "Number of cooperative Linux flock browser slots (1–12, default 5)",
          default: DEFAULT_SLOTS,
        },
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
        {
          key: "pace_sec",
          type: "number",
          label: "Launch Pacing (seconds)",
          description: "Minimum monotonic spacing between slot launches (default 2s)",
          default: DEFAULT_PACE_SEC,
        },
        {
          key: "tool_bridge",
          type: "boolean",
          label: "Tool Call Bridge",
          description: "Optional XML prompt bridge for OpenAI/Anthropic function tools (off by default)",
          default: DEFAULT_TOOL_BRIDGE,
        },
      ],
      methods: [
        {
          type: "api",
          label: "Local Chrome CDP (Cooperative 5-Slot Pool)",
          prompts: [
            {
              type: "text",
              key: "key",
              message: 'Enter "local" to use your local Chrome CDP session via cooperative flock slots',
              placeholder: "local",
            },
          ],
          async callback(inputs = {}) {
            const raw = String(inputs?.key || "local").trim() || "local"
            return { type: "success", key: raw }
          },
        },
        {
          type: "api",
          label: "Remote AGM Gateway (SSH Tunnel + Bearer Token)",
          prompts: [
            {
              type: "text",
              key: "baseUrl",
              message: "Remote AGM gateway base URL (e.g. http://127.0.0.1:8765 or http://127.0.0.1:8765/raw)",
              placeholder: "http://127.0.0.1:8765",
            },
            {
              type: "text",
              key: "token",
              message: "Bearer token (GEMINI_WEB_GATEWAY_TOKEN)",
              placeholder: "agm_...",
            },
          ],
          async callback(inputs = {}) {
            const baseUrl = String(inputs?.baseUrl || "").trim().replace(/\/+$/, "")
            if (!/^https?:\/\//i.test(baseUrl)) {
              return { type: "failed", error: "Remote gateway URL must start with http:// or https://" }
            }
            const apiKey = String(inputs?.token || inputs?.apiKey || "").trim()
            return {
              type: "success",
              key: JSON.stringify({ baseUrl, apiKey }),
            }
          },
        },
      ],
      async loader(getAuth) {
        const stored =
          typeof getAuth === "function" ? await Promise.resolve().then(() => getAuth()).catch(() => null) : getAuth
        if (!stored) return {}

        const parsedAuth = parseAuthConfig(stored.key || stored.access || stored)

        return {
          apiKey: parsedAuth.apiKey || "agm-magpie-local",
          baseURL: parsedAuth.mode === "remote" ? parsedAuth.baseUrl : VIRTUAL_BASE_URL,
          async fetch(reqInput, init = {}) {
            const url = typeof reqInput === "string" ? reqInput : reqInput?.url || ""
            const signal = init?.signal || (typeof reqInput === "object" ? reqInput?.signal : undefined)

            // Remote AGM gateway mode (e.g., SSH tunnel + Bearer token)
            if (parsedAuth.mode === "remote") {
              const target = buildRemoteTargetUrl(url, parsedAuth.baseUrl)
              const headers = new Headers(init?.headers || {})
              if (parsedAuth.apiKey && !headers.has("authorization")) {
                headers.set("authorization", `Bearer ${parsedAuth.apiKey}`)
              }
              if (parsedAuth.apiKey && GEMINI_PATH_RE.test(new URL(target).pathname) && !headers.has("x-goog-api-key")) {
                headers.set("x-goog-api-key", parsedAuth.apiKey)
              }
              return fetchImpl(target, { ...init, headers, signal })
            }

            // Local Chrome CDP mode: read dynamic options on every request
            const localProxyEnabled = isLocalProxyEnabled(magpie, options)
            const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
            const cdpPort = getNumberOption(magpie, options, "cdp_port", DEFAULT_CDP_PORT, { min: 1, max: 65535, integer: true })
            const slots = getNumberOption(magpie, options, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
            const paceSec = getNumberOption(magpie, options, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
            const defaultMode = String(getOption(magpie, options, "default_mode", DEFAULT_MODE)) === "chat" ? "chat" : "task"
            const toolBridge = getBoolOption(magpie, options, "tool_bridge", DEFAULT_TOOL_BRIDGE)

            const reqMethod = String(init?.method || (typeof reqInput === "object" ? reqInput?.method : "") || "GET").toUpperCase()
            const pathname = (() => {
              try {
                return new URL(url, `http://${DEFAULT_LOCAL_HOST}:${port}`).pathname
              } catch {
                return "/v1/chat/completions"
              }
            })()

            if (reqMethod === "GET" && pathname.endsWith("/models")) {
              return new Response(JSON.stringify(buildModelsListResponse()), {
                status: 200,
                headers: { "Content-Type": "application/json; charset=utf-8" },
              })
            }

            let activeDriver = options.driver || null
            let timeoutSec = DEFAULT_TIMEOUT_SEC

            if (!activeDriver) {
              if (localProxyEnabled) {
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
                })
                if (svc?.reused) {
                  const target = `http://${DEFAULT_LOCAL_HOST}:${port}${pathname}`
                  const localApiKey = new StateStore(options.dataDir || defaultDataDir()).get().apiKey
                  const headers = new Headers(init?.headers || {})
                  if (localApiKey) headers.set("authorization", `Bearer ${localApiKey}`)
                  if (!headers.has("content-type")) headers.set("content-type", "application/json")
                  return fetchImpl(target, { ...init, headers, signal })
                }
                if (!svc?.driver) {
                  return buildProtocolErrorResponse(
                    "chat",
                    makeAgmError("GW_BROWSER_UNAVAILABLE", "AGM local service is not running", 503),
                  )
                }
                activeDriver = svc.driver
                timeoutSec = svc.store?.get?.().timeoutSec || DEFAULT_TIMEOUT_SEC
              } else {
                activeDriver = getDirectPool({
                  slots,
                  cdpPort,
                  paceSec,
                  runtimeDir: options.runtimeDir,
                  paceFile: options.paceFile,
                  loginLeasePath: options.loginLeasePath,
                  workerExecutor: options.workerExecutor,
                })
              }
            }

            let body = {}
            try {
              const rawBody =
                typeof init?.body === "string"
                  ? init.body
                  : init?.body instanceof Uint8Array
                    ? Buffer.from(init.body).toString("utf8")
                    : ""
              body = rawBody ? JSON.parse(rawBody) : {}
            } catch {
              return buildProtocolErrorResponse(
                "chat",
                makeAgmError("GW_INVALID_REQUEST", "Invalid JSON request body", 400),
              )
            }

            let parsed
            try {
              parsed = parseRouteAndBody(pathname, body, { defaultMode })
            } catch (err) {
              const proto = pathname.endsWith("/messages")
                ? "anthropic"
                : pathname.endsWith("/responses")
                  ? "responses"
                  : GEMINI_PATH_RE.test(pathname)
                    ? "gemini"
                    : "chat"
              return buildProtocolErrorResponse(proto, err)
            }

            const expectJsonHdr = String(headerValue(init?.headers, "x-gw-expect-json") || "").toLowerCase()
            const expectJsonObject = expectJsonHdr === "1" || expectJsonHdr === "true" || parsed.expectJsonObject
            const reqTimeoutSec = parseTimeoutHeader(headerValue(init?.headers, "x-gw-timeout-sec"), timeoutSec)

            return executeProtocolRequest(parsed, activeDriver, {
              toolBridge,
              timeoutSec: reqTimeoutSec,
              expectJsonObject,
              heartbeatMs: options.heartbeatMs,
              signal,
              onComplete({ model, usage }) {
                // Honest usage: NEVER fabricate token counts. Only forward if real non-null usage exists.
                if (usage !== null && usage !== undefined && typeof magpie?.usage === "function") {
                  try {
                    magpie.usage(PROVIDER_ID, {
                      model,
                      inputTokens: usage.inputTokens,
                      outputTokens: usage.outputTokens,
                    })
                  } catch {}
                }
              },
            })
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
