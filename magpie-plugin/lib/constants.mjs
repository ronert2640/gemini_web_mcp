import fs from "node:fs"
import path from "node:path"
import { fileURLToPath } from "node:url"

const HERE = path.dirname(fileURLToPath(import.meta.url))

export const PROVIDER_ID = "gwm-magpie-plugin"
export const PROVIDER_NAME = "GWM Gemini Web"
export const PACKAGE_NAME = "gwm-magpie-plugin"
export const PACKAGE_VERSION = "1.0.0"

export const VIRTUAL_HOST = "gwm-magpie-plugin.local"
export const VIRTUAL_BASE_URL = `https://${VIRTUAL_HOST}/v1`

export const DEFAULT_LOCAL_HOST = "127.0.0.1"
export const DEFAULT_LOCAL_PORT = 14330
export const DEFAULT_CDP_PORT = 29229
export const DEFAULT_SLOTS = 5
export const MAX_SLOTS = 12
export const DEFAULT_MODE = "task"
export const DEFAULT_PACE_SEC = 2
export const DEFAULT_TOOL_BRIDGE = false
export const DEFAULT_TIMEOUT_SEC = 600
export const MAX_TIMEOUT_SEC = 7200
export const DEFAULT_TIMEOUT_MS = DEFAULT_TIMEOUT_SEC * 1000
export const DEFAULT_TASK_DEDUP_SEC = 30
export const TASK_DEDUP_MAX_ENTRIES = 256
export const PROMPT_REF_PREFIX = "GW_PROMPT_REF:"
export const MAX_PROMPT_BYTES = 2 ** 21
export const SSE_HEARTBEAT_MS = 10_000

export const NPM_CHAT = "@ai-sdk/openai-compatible"
export const NPM_RESPONSES = "@ai-sdk/openai"
export const NPM_ANTHROPIC = "@ai-sdk/anthropic"

export const GEMINI_APP_URL = "https://gemini.google.com/app"
export const DEFAULT_LOGIN_LEASE_PATH = "/run/gemini-console/approved"
export const DEFAULT_LOCK_PREFIX = "alpha-mcp"

export const BASE_MODELS = Object.freeze([
  {
    id: "gemini-4-carbon",
    label: "Gemini 4 Carbon",
    description: "Gemini Web 4 Carbon (Pro / Ultra)",
  },
  {
    id: "gemini-4-neon",
    label: "Gemini 4 Neon",
    description: "Gemini Web 4 Neon (deep reasoning, Pro / Ultra)",
  },
  {
    id: "gemini-4-hydrogen",
    label: "Gemini 4 Hydrogen",
    description: "Gemini Web 4 Hydrogen (fast, standard signed-in accounts)",
  },
])

export const BASE_MODEL_IDS = Object.freeze(BASE_MODELS.map((m) => m.id))
export const EFFORT_LEVELS = Object.freeze(["low", "medium", "high"])
export const VALID_MODES = Object.freeze(["task", "chat"])

const SUFFIX_SPECS = Object.freeze([
  {
    suffix: "",
    nameSuffix: "",
    mode: null,
    effort: null,
    descriptionSuffix: "Default mode (Tasks unless thinking effort is set)",
  },
  {
    suffix: "-task",
    nameSuffix: " (Task)",
    mode: "task",
    effort: "default",
    descriptionSuffix: "Explicit native Gemini Task mode",
  },
  {
    suffix: "-high",
    nameSuffix: " (Chat High)",
    mode: "chat",
    effort: "high",
    descriptionSuffix: "Temporary chat with high thinking effort",
  },
  {
    suffix: "-chat",
    nameSuffix: " (Chat)",
    mode: "chat",
    effort: "high",
    descriptionSuffix: "Temporary chat (defaults to high thinking effort)",
  },
  {
    suffix: "-chat-high",
    nameSuffix: " (Chat High)",
    mode: "chat",
    effort: "high",
    descriptionSuffix: "Temporary chat with explicit high thinking effort",
  },
  {
    suffix: "-chat-med",
    nameSuffix: " (Chat Medium)",
    mode: "chat",
    effort: "medium",
    descriptionSuffix: "Temporary chat with explicit medium thinking effort",
  },
  {
    suffix: "-chat-low",
    nameSuffix: " (Chat Low)",
    mode: "chat",
    effort: "low",
    descriptionSuffix: "Temporary chat with explicit low thinking effort",
  },
])

export const DEFAULT_MODELS = Object.freeze(
  BASE_MODELS.flatMap((base) =>
    SUFFIX_SPECS.map((spec) => ({
      id: `${base.id}${spec.suffix}`,
      baseModel: base.id,
      name: `${base.label}${spec.nameSuffix}`,
      description: `${base.description} — ${spec.descriptionSuffix}`,
      routeMode: spec.mode,
      routeEffort: spec.effort,
      context: 1_000_000,
      output: 65_536,
      reasoning: true,
      attachment: false,
      tool_call: true,
    })),
  ),
)

export const MODEL_BY_ID = new Map(DEFAULT_MODELS.map((m) => [m.id, m]))

export const WORKER_ERROR_TAGS = Object.freeze({
  invalid_request: "GW_INVALID_REQUEST",
  browser_unavailable: "GW_BROWSER_UNAVAILABLE",
  unsafe_page: "GW_UNSAFE_PAGE",
  not_authenticated: "GW_NOT_AUTHENTICATED",
  fresh_chat_required: "GW_FRESH_CHAT_REQUIRED",
  selection_unavailable: "GW_SELECTION_UNAVAILABLE",
  selection_mismatch: "GW_SELECTION_MISMATCH",
  unsafe_ui: "GW_UNSAFE_UI",
  prompt_mismatch: "GW_PROMPT_MISMATCH",
  web_error: "GW_WEB_ERROR",
  web_idle: "GW_WEB_IDLE",
  web_limit: "GW_WEB_LIMIT",
  web_network: "GW_WEB_NETWORK",
  web_blocked: "GW_WEB_BLOCKED",
  web_banner: "GW_WEB_BANNER",
  web_generation: "GW_WEB_GENERATION",
  web_refusal: "GW_WEB_REFUSAL",
  response_incomplete: "GW_RESPONSE_INCOMPLETE",
  fragment_unacknowledged: "GW_FRAGMENT_UNACKNOWLEDGED",
  timeout: "GW_TIMEOUT",
  cancelled: "GW_CANCELLED",
  cleanup_failed: "GW_CLEANUP_FAILED",
  internal_error: "GW_INTERNAL_ERROR",
  temporary_unavailable: "GW_TEMPORARY_UNAVAILABLE",
  task_unavailable: "GW_TASK_UNAVAILABLE",
  task_incomplete: "GW_TASK_INCOMPLETE",
  task_permission: "GW_TASK_PERMISSION",
  busy: "GW_BUSY",
  limit: "GW_LIMIT",
  unauthorized: "GW_UNAUTHORIZED",
})

export const ALLOWED_ERROR_TAGS = new Set([...Object.values(WORKER_ERROR_TAGS), "GW_WORKER_FAILED"])

export function workerErrorTag(label) {
  const raw = String(label || "").trim()
  if (ALLOWED_ERROR_TAGS.has(raw)) return raw
  return WORKER_ERROR_TAGS[raw] || "GW_WORKER_FAILED"
}

export function httpStatusForTag(tag) {
  switch (tag) {
    case "GW_INVALID_REQUEST":
      return 400
    case "GW_UNAUTHORIZED":
    case "GW_NOT_AUTHENTICATED":
      return 401
    case "GW_WEB_LIMIT":
    case "GW_BUSY":
    case "GW_LIMIT":
      return 429
    case "GW_TIMEOUT":
      return 504
    case "GW_CANCELLED":
      return 499
    case "GW_BROWSER_UNAVAILABLE":
      return 503
    default:
      return 502
  }
}

export function makeGwmError(tagOrLabel, message = null, httpStatus = null) {
  const tag = workerErrorTag(tagOrLabel)
  const err = new Error(message || tag)
  err.tag = tag
  err.code = tag
  err.httpStatus = httpStatus ?? httpStatusForTag(tag)
  return err
}

export function loadIconDataUri() {
  try {
    const buf = fs.readFileSync(path.join(HERE, "..", "page", "icon.png"))
    return `data:image/png;base64,${buf.toString("base64")}`
  } catch {
    return ""
  }
}

export function stripProviderPrefix(modelId) {
  const s = String(modelId || "").trim()
  if (!s) return BASE_MODEL_IDS[0]
  const slash = s.indexOf("/")
  if (slash > 0) {
    const prefix = s.slice(0, slash).toLowerCase()
    if (
      prefix === PROVIDER_ID ||
      prefix === "gwm" ||
      prefix === "models" ||
      prefix.includes("gemini") ||
      prefix.includes("google")
    ) {
      return s.slice(slash + 1)
    }
  }
  return s
}

function normalizeEffort(value) {
  if (value === undefined || value === null) return undefined
  if (typeof value !== "string") {
    throw makeGwmError("GW_INVALID_REQUEST", `Unsupported reasoning effort: ${value}`, 400)
  }
  const s = value.trim().toLowerCase()
  if (!s) {
    throw makeGwmError("GW_INVALID_REQUEST", "Reasoning effort must not be empty", 400)
  }
  if (s === "med") return "medium"
  if (s === "low" || s === "medium" || s === "high" || s === "default") return s
  throw makeGwmError("GW_INVALID_REQUEST", `Unsupported reasoning effort: ${value}`, 400)
}

function normalizeMode(value) {
  if (value === undefined || value === null) return undefined
  if (typeof value !== "string") {
    throw makeGwmError("GW_INVALID_REQUEST", `Unsupported mode: ${value}`, 400)
  }
  const s = value.trim().toLowerCase()
  if (s === "task" || s === "chat") return s
  throw makeGwmError("GW_INVALID_REQUEST", `Unsupported mode: ${value}`, 400)
}

/**
 * Route a requested model ID (base or explicit suffix) + optional mode/effort
 * into a verified `{ model, mode, effort, requestedModel }` tuple.
 *
 * Invariant: `(mode === "task") === (effort === "default")`.
 */
export function routeModel(rawModel, { mode, effort, defaultMode = DEFAULT_MODE } = {}) {
  const requestedModel = stripProviderPrefix(rawModel)
  const reqMode = normalizeMode(mode)
  const reqEffort = normalizeEffort(effort)
  const fallbackMode = normalizeMode(defaultMode) || DEFAULT_MODE

  if (!requestedModel || typeof requestedModel !== "string") {
    throw makeGwmError("GW_INVALID_REQUEST", "Model is required", 400)
  }

  let base = requestedModel
  let resolvedMode = reqMode
  let resolvedEffort = reqEffort

  // Check explicit suffixes longest-first so `-chat-high` beats `-high` and `-chat`.
  if (base.endsWith("-chat-high")) {
    if (resolvedMode === "task") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=task with -chat-high", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "high") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -chat-high`, 400)
    }
    base = base.slice(0, -"-chat-high".length)
    resolvedMode = "chat"
    resolvedEffort = "high"
  } else if (base.endsWith("-chat-med")) {
    if (resolvedMode === "task") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=task with -chat-med", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "medium") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -chat-med`, 400)
    }
    base = base.slice(0, -"-chat-med".length)
    resolvedMode = "chat"
    resolvedEffort = "medium"
  } else if (base.endsWith("-chat-low")) {
    if (resolvedMode === "task") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=task with -chat-low", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "low") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -chat-low`, 400)
    }
    base = base.slice(0, -"-chat-low".length)
    resolvedMode = "chat"
    resolvedEffort = "low"
  } else if (base.endsWith("-task")) {
    if (resolvedMode === "chat") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=chat with -task", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "default") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -task`, 400)
    }
    base = base.slice(0, -"-task".length)
    resolvedMode = "task"
    resolvedEffort = "default"
  } else if (base.endsWith("-high")) {
    if (resolvedMode === "task") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=task with -high", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "high") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -high`, 400)
    }
    base = base.slice(0, -"-high".length)
    resolvedMode = "chat"
    resolvedEffort = "high"
  } else if (base.endsWith("-chat")) {
    if (resolvedMode === "task") throw makeGwmError("GW_INVALID_REQUEST", "Conflicting mode=task with -chat", 400)
    if (resolvedEffort !== undefined && resolvedEffort !== "high") {
      throw makeGwmError("GW_INVALID_REQUEST", `Conflicting effort=${resolvedEffort} with -chat`, 400)
    }
    base = base.slice(0, -"-chat".length)
    resolvedMode = "chat"
    resolvedEffort = "high"
  }

  if (!BASE_MODEL_IDS.includes(base)) {
    throw makeGwmError("GW_INVALID_REQUEST", `Unsupported model: ${rawModel}`, 400)
  }

  if (resolvedMode === undefined) {
    if (resolvedEffort !== undefined && resolvedEffort !== "default") {
      resolvedMode = "chat"
    } else if (resolvedEffort === "default") {
      resolvedMode = "task"
    } else {
      resolvedMode = fallbackMode
    }
  }

  if (resolvedEffort === undefined) {
    resolvedEffort = resolvedMode === "task" ? "default" : "high"
  }

  if ((resolvedMode === "task") !== (resolvedEffort === "default")) {
    throw makeGwmError(
      "GW_INVALID_REQUEST",
      `Invalid mode/effort combination: mode=${resolvedMode}, effort=${resolvedEffort}`,
      400,
    )
  }

  return {
    model: base,
    mode: resolvedMode,
    effort: resolvedEffort,
    requestedModel,
  }
}

export function toConfigModel(m) {
  return {
    id: m.id,
    name: m.name,
    attachment: Boolean(m.attachment),
    reasoning: Boolean(m.reasoning),
    temperature: true,
    tool_call: Boolean(m.tool_call),
    limit: {
      context: m.context || 1_000_000,
      output: m.output || 65_536,
    },
    modalities: {
      input: ["text"],
      output: ["text"],
    },
  }
}
