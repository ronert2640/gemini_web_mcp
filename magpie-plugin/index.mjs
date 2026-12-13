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
  VIRTUAL_BASE_URL,
  makeGwmError,
  toConfigModel,
} from "./lib/constants.mjs"
import {
  buildRemoteTargetUrl,
  ensureLocalService,
  parseAuthConfig,
  stopLocalService,
  unpackFetchArgs,
} from "./lib/auth.mjs"
import { CooperativeSlotPool, TaskDedup } from "./lib/slot-pool.mjs"
import { defaultDataDir, readStoredApiKey } from "./lib/store.mjs"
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

const GEMINI_PATH_RE = /^\/(?:(?:raw|text)\/)?v1beta\/models\/([^/:]+):(streamGenerateContent|generateContent)$/

let gatewayWatch = null
let directPoolRef = null
let directPoolSig = ""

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

function isLocalProxyEnabled(magpie, pluginOptions) {
  const fallback =
    pluginOptions?.localProxy !== undefined
      ? pluginOptions.localProxy
      : pluginOptions?.local_proxy !== undefined
        ? pluginOptions.local_proxy
        : true
  return getBoolOption(magpie, pluginOptions, "local_proxy", Boolean(fallback))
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
    } else if (seenOn) {
      await stopLocalService()
    }
  }
  if (gatewayWatch) clearInterval(gatewayWatch)
  gatewayWatch = setInterval(() => tick().catch(() => {}), 2500)
  gatewayWatch.unref?.()
  return tick().catch(() => {})
}

function parseRouteAndBody(pathname, body, { defaultMode }) {
  const rawMode = pathname.startsWith("/raw/")
  const normalized = pathname.replace(/^\/(?:raw|text)(?=\/)/, "")

  const geminiMatch = GEMINI_PATH_RE.exec(pathname)
  if (geminiMatch) {
    let modelFromPath
    try {
      modelFromPath = decodeURIComponent(geminiMatch[1])
    } catch {
      throw makeGwmError("GW_INVALID_REQUEST", "Malformed URL encoding in model path", 400)
    }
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

function protocolForPathname(pathname) {
  if (pathname.endsWith("/messages")) return "anthropic"
  if (pathname.endsWith("/responses")) return "responses"
  if (GEMINI_PATH_RE.test(pathname)) return "gemini"
  return "chat"
}

export const GwmPlugin = async (input = {}, options = {}) => {
  const magpie = input?.magpie
  const fetchImpl = options.fetchImpl || globalThis.fetch
  const pluginTaskDedup =
    options.taskDedup ||
    new TaskDedup(options.taskDedupWindowSec !== undefined ? { windowSec: options.taskDedupWindowSec } : {})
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
          description: `Loopback port for the local gateway and console (default ${DEFAULT_LOCAL_PORT})`,
          default: DEFAULT_LOCAL_PORT,
        },
        {
          key: "cdp_port",
          type: "number",
          label: "Chrome CDP Port",
          description: `Local Chrome remote debugging port (default ${DEFAULT_CDP_PORT})`,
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
          label: "Remote GWM Gateway (SSH Tunnel + Bearer Token)",
          prompts: [
            {
              type: "text",
              key: "baseUrl",
              message: "Remote GWM gateway base URL (e.g. http://127.0.0.1:8765 or http://127.0.0.1:8765/raw)",
              placeholder: "http://127.0.0.1:8765",
            },
            {
              type: "text",
              key: "token",
              message: "Bearer token (GEMINI_WEB_GATEWAY_TOKEN)",
              placeholder: "gwm_...",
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
          apiKey: parsedAuth.apiKey || "gwm-magpie-local",
          baseURL: VIRTUAL_BASE_URL,
          async fetch(reqInput, init = {}) {
            const { url, method, headers, body: rawReqBody, signal } = await unpackFetchArgs(reqInput, init)

            // Remote GWM gateway mode (e.g., SSH tunnel + Bearer token)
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
              if (rawReqBody !== undefined && method !== "GET" && method !== "HEAD") {
                forwardInit.body = rawReqBody
              }
              return fetchImpl(target, forwardInit)
            }

            // Local Chrome CDP mode: read dynamic options on every request
            const localProxyEnabled = isLocalProxyEnabled(magpie, options)
            const port = getNumberOption(magpie, options, "port", DEFAULT_LOCAL_PORT, { min: 1, max: 65535, integer: true })
            const cdpPort = getNumberOption(magpie, options, "cdp_port", DEFAULT_CDP_PORT, { min: 1, max: 65535, integer: true })
            const slots = getNumberOption(magpie, options, "slots", DEFAULT_SLOTS, { min: 1, max: MAX_SLOTS, integer: true })
            const paceSec = getNumberOption(magpie, options, "pace_sec", DEFAULT_PACE_SEC, { min: 0, max: 120 })
            const defaultMode = String(getOption(magpie, options, "default_mode", DEFAULT_MODE)) === "chat" ? "chat" : "task"
            const toolBridge = getBoolOption(magpie, options, "tool_bridge", DEFAULT_TOOL_BRIDGE)

            const parsedUrl = (() => {
              try {
                return new URL(url, `http://${DEFAULT_LOCAL_HOST}:${port}`)
              } catch {
                return new URL("/v1/chat/completions", `http://${DEFAULT_LOCAL_HOST}:${port}`)
              }
            })()
            const pathname = parsedUrl.pathname

            if (method === "GET" && pathname.endsWith("/models")) {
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
                  const target = `http://${DEFAULT_LOCAL_HOST}:${port}${pathname}${parsedUrl.search}`
                  const localApiKey = readStoredApiKey(options.dataDir || defaultDataDir())
                  if (localApiKey) headers.set("authorization", `Bearer ${localApiKey}`)
                  if (!headers.has("content-type")) headers.set("content-type", "application/json")
                  const forwardInit = { ...init, method, headers, signal }
                  if (rawReqBody !== undefined && method !== "GET" && method !== "HEAD") {
                    forwardInit.body = rawReqBody
                  }
                  return fetchImpl(target, forwardInit)
                }
                if (!svc?.driver) {
                  return buildProtocolErrorResponse(
                    protocolForPathname(pathname),
                    makeGwmError("GW_BROWSER_UNAVAILABLE", "GWM local service is not running", 503),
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
              const bodyText =
                typeof rawReqBody === "string"
                  ? rawReqBody
                  : rawReqBody instanceof Uint8Array
                    ? Buffer.from(rawReqBody).toString("utf8")
                    : rawReqBody instanceof ArrayBuffer
                      ? Buffer.from(rawReqBody).toString("utf8")
                      : ""
              body = bodyText ? JSON.parse(bodyText) : {}
            } catch {
              return buildProtocolErrorResponse(
                protocolForPathname(pathname),
                makeGwmError("GW_INVALID_REQUEST", "Invalid JSON request body", 400),
              )
            }

            let parsed
            let hdrExpectJson
            let reqTimeoutSec
            try {
              parsed = parseRouteAndBody(pathname, body, { defaultMode })
              hdrExpectJson = parseExpectJsonHeader(headers.get("x-gw-expect-json"))
              reqTimeoutSec = parseTimeoutHeader(headers.get("x-gw-timeout-sec"), timeoutSec, timeoutSec)
            } catch (err) {
              return buildProtocolErrorResponse(protocolForPathname(pathname), err)
            }

            const expectJsonObject = hdrExpectJson !== undefined ? hdrExpectJson : parsed.expectJsonObject
            const activeTaskDedup = activeDriver?.taskDedup instanceof TaskDedup ? activeDriver.taskDedup : pluginTaskDedup

            return executeProtocolRequest(parsed, activeDriver, {
              toolBridge,
              timeoutSec: reqTimeoutSec,
              taskTimeoutSec: timeoutSec,
              taskDedup: activeTaskDedup,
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
