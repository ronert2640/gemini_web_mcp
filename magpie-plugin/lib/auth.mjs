import crypto from "node:crypto"
import { gatewayProof, readStoredApiKey } from "./store.mjs"
import { DEFAULT_LOCAL_HOST, PACKAGE_VERSION, PROVIDER_ID, VIRTUAL_BASE_URL, VIRTUAL_HOST } from "./constants.mjs"

const V1_ENDPOINT_RE = /^\/(chat\/completions|responses|messages|models)(?:$|[/?])/

let localServer = null
let lifecycle = Promise.resolve()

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
    let baseOrigin = ""
    try {
      baseOrigin = new URL(base).origin
    } catch {}
    try {
      const parsed = new URL(raw)
      if (parsed.origin === baseOrigin) {
        if (!baseHasV1 && raw.startsWith(base)) {
          const tail = raw.slice(base.length)
          if (V1_ENDPOINT_RE.test(tail)) return `${base}/v1${tail}`
        }
        return raw
      }
    } catch {}
    throw new Error(`Refusing to send remote credentials to untrusted origin: ${raw}`)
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

export async function probeExistingGateway(port, dataDir, { allowRetire = true } = {}) {
  const base = `http://${DEFAULT_LOCAL_HOST}:${port}`
  const nonce = crypto.randomBytes(16).toString("hex")
  const unavailable = {
    listening: false, port,
    error: `Cannot verify or replace the gateway on port ${port}. Restart Magpie to load v${PACKAGE_VERSION}.`,
  }
  let data
  try {
    const res = await fetch(base + "/health", {
      headers: { "X-GWM-Challenge": nonce }, redirect: "error", signal: AbortSignal.timeout(1200),
    })
    if (!res.ok) return unavailable
    data = await res.json()
  } catch (err) {
    return err?.cause?.code === "ECONNREFUSED" || err?.code === "ECONNREFUSED" ? null : unavailable
  }
  if (data?.ok !== true || data.service !== PROVIDER_ID || typeof data.version !== "string" || !/^\d+\.\d+\.\d+$/.test(data.version)) return unavailable
  if (typeof data.instanceId !== "string" || !/^[a-f0-9]{32}$/.test(data.instanceId)) return unavailable
  const key = readStoredApiKey(dataDir)
  if (!key || data.proof !== gatewayProof(key, data.version, port, data.instanceId, nonce)) return unavailable
  if (data.version === PACKAGE_VERSION) return { port, reused: true, listening: true }
  // A still-running older host must never retire the upgraded gateway.
  if (!allowRetire || data.version.localeCompare(PACKAGE_VERSION, "en", { numeric: true }) >= 0) return unavailable
  try {
    const res = await fetch(base + "/api/internal/retire", {
      method: "POST", headers: { "X-GWM-Retire": gatewayProof(key, data.version, port, data.instanceId) },
      redirect: "error", signal: AbortSignal.timeout(1500),
    })
    if (res.status === 409) return { listening: false, port, error: "Gateway busy. Retry after active requests finish." }
    if (res.ok && (await res.json()).ok === true) return null
  } catch {}
  return unavailable
}

// Serialize changes to the single owned listener, including shutdown during an in-flight bind.
function transition(fn) {
  const result = lifecycle.then(fn)
  lifecycle = result.then(() => {}, () => {})
  return result
}

async function stopOwned() {
  await localServer?.stop()
  localServer = null
}

export function stopLocalService() {
  return transition(stopOwned)
}

export function ensureLocalService(port, options = {}) {
  return transition(async () => {
    if (localServer && localServer.port !== port) await stopOwned()
    if (localServer && !localServer.listening) {
      return { port, listening: false, error: "This gateway has retired. Restart Magpie to use the updated plugin." }
    }
    const { cdpPort, slots, paceSec, defaultMode, toolBridge } = options
    const settings = { cdpUrl: cdpPort ? `http://127.0.0.1:${Number(cdpPort)}` : undefined, slots, paceSec, defaultMode, toolBridge }
    const signature = JSON.stringify(settings)
    if (localServer) {
      if (signature !== localServer.lastSyncedKey) {
        const current = localServer.store.get()
        const patch = Object.entries(settings).filter(([k, v]) => v !== undefined && current[k] !== v)
        if (patch.length) localServer.store.update(Object.fromEntries(patch))
        localServer.lastSyncedKey = signature
      }
      return localServer
    }

    const existing = await probeExistingGateway(port, options.dataDir)
    if (existing) return existing
    const { startServer } = await import("../server.mjs")
    const svc = await startServer({
      ...options, port, host: DEFAULT_LOCAL_HOST, silentOnBusy: true,
      releaseOnStdinEnd: Boolean(process.versions?.bun || process.env.MAGPIE_PLUGIN_HOST),
    })
    if (!svc.listening) {
      return (await probeExistingGateway(port, options.dataDir, { allowRetire: false })) ?? svc
    }
    localServer = svc
    localServer.lastSyncedKey = signature
    return svc
  })
}
