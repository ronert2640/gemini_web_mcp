import path from "node:path"
import { fileURLToPath, pathToFileURL } from "node:url"
import { DEFAULT_LOCAL_HOST, PROVIDER_ID, VIRTUAL_BASE_URL, VIRTUAL_HOST } from "./constants.mjs"

const HERE = path.dirname(fileURLToPath(import.meta.url))
const SERVER_PATH = path.join(HERE, "..", "server.mjs")
const V1_ENDPOINT_RE = /^\/(chat\/completions|responses|messages|models)(?:$|[/?])/

let localServerPromise = null
let localServerPort = null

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

/**
 * Resolve a plugin fetch URL into the remote GWM gateway target URL,
 * normalizing `/v1` insertion whether the user configured `http://host:port`,
 * `http://host:port/raw`, `http://host:port/v1`, or `http://host:port/raw/v1`.
 */
export function buildRemoteTargetUrl(url, remoteBaseUrl) {
  const raw = String(url || "")
  const base = String(remoteBaseUrl || "").replace(/\/+$/, "")
  const baseHasV1 = base.endsWith("/v1")

  if (raw.startsWith(VIRTUAL_BASE_URL)) {
    const suffix = raw.slice(VIRTUAL_BASE_URL.length)
    return baseHasV1 ? `${base}${suffix}` : `${base}/v1${suffix}`
  }

  if (/^https?:\/\//i.test(raw)) {
    try {
      const parsed = new URL(raw)
      if (parsed.hostname === VIRTUAL_HOST) {
        const pathAndQuery = `${parsed.pathname}${parsed.search}`
        if (baseHasV1 && (pathAndQuery === "/v1" || pathAndQuery.startsWith("/v1/"))) {
          return `${base}${pathAndQuery.slice(3)}`
        }
        if (!baseHasV1 && V1_ENDPOINT_RE.test(pathAndQuery)) {
          return `${base}/v1${pathAndQuery}`
        }
        return `${base}${pathAndQuery}`
      }
    } catch {}
    if (!baseHasV1 && raw.startsWith(base)) {
      const tail = raw.slice(base.length)
      if (V1_ENDPOINT_RE.test(tail)) {
        return `${base}/v1${tail}`
      }
    }
    return raw
  }

  const cleanPath = raw.startsWith("/") ? raw : `/${raw}`
  if (baseHasV1 && (cleanPath === "/v1" || cleanPath.startsWith("/v1/"))) {
    return `${base}${cleanPath.slice(3)}`
  }
  if (!baseHasV1 && V1_ENDPOINT_RE.test(cleanPath)) {
    return `${base}/v1${cleanPath}`
  }
  return `${base}${cleanPath}`
}

/**
 * Normalize Fetch API `(input, init)` arguments so `Request` objects retain
 * their `url`, `method`, `headers`, `body`, and `signal` when `init` is omitted.
 */
export async function unpackFetchArgs(reqInput, init = {}) {
  const isRequest = typeof Request === "function" && reqInput instanceof Request
  const url = typeof reqInput === "string" ? reqInput : reqInput?.url || ""
  const method = String(init?.method || (isRequest ? reqInput.method : reqInput?.method) || "GET").toUpperCase()
  const headers = new Headers(init?.headers !== undefined ? init.headers : isRequest ? reqInput.headers : undefined)
  const signal = init?.signal ?? (isRequest ? reqInput.signal : reqInput?.signal)

  let body = init?.body
  if (body === undefined && isRequest && method !== "GET" && method !== "HEAD" && reqInput.body !== null) {
    body = await reqInput.text()
  }

  return { url, method, headers, body, signal }
}

export async function probeExistingGateway(port) {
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

function syncServiceSettings(svc, serviceOpts = {}) {
  if (!svc || svc.reused) return
  const nextCdpUrl = serviceOpts.cdpPort ? `http://127.0.0.1:${Number(serviceOpts.cdpPort)}` : undefined
  if (svc.driver) {
    if (serviceOpts.slots !== undefined) svc.driver.slots = serviceOpts.slots
    if (nextCdpUrl) svc.driver.cdpUrl = nextCdpUrl
    if (serviceOpts.paceSec !== undefined) svc.driver.paceSec = serviceOpts.paceSec
  }
  if (svc.store?.get && svc.store?.update) {
    const cur = svc.store.get()
    const patch = {}
    if (serviceOpts.slots !== undefined && cur.slots !== serviceOpts.slots) patch.slots = serviceOpts.slots
    if (nextCdpUrl && cur.cdpUrl !== nextCdpUrl) patch.cdpUrl = nextCdpUrl
    if (serviceOpts.paceSec !== undefined && cur.paceSec !== serviceOpts.paceSec) patch.paceSec = serviceOpts.paceSec
    if (serviceOpts.defaultMode !== undefined && cur.defaultMode !== serviceOpts.defaultMode) {
      patch.defaultMode = serviceOpts.defaultMode
    }
    if (serviceOpts.toolBridge !== undefined && cur.toolBridge !== serviceOpts.toolBridge) {
      patch.toolBridge = serviceOpts.toolBridge
    }
    if (Object.keys(patch).length > 0) svc.store.update(patch)
  }
}

export async function stopLocalService() {
  const pending = localServerPromise
  localServerPromise = null
  localServerPort = null
  const svc = await pending?.catch(() => null)
  try {
    await svc?.stop?.()
  } catch {}
}

export async function ensureLocalService(port, serviceOpts = {}) {
  if (localServerPromise && localServerPort !== null && localServerPort !== port) {
    await stopLocalService()
  }

  if (!localServerPromise) {
    localServerPort = port
    localServerPromise = (async () => {
      if (await probeExistingGateway(port)) {
        return { port, reused: true, stop: async () => {} }
      }
      const m = await import(pathToFileURL(SERVER_PATH).href)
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
      localServerPort = null
      console.error(`[${PROVIDER_ID}] failed to start local gateway:`, err?.message || err)
      return null
    })
  }

  const svc = await localServerPromise
  if (svc) syncServiceSettings(svc, serviceOpts)
  return svc
}
