import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { fileURLToPath } from "node:url"

const HERE = path.dirname(fileURLToPath(import.meta.url))

export const PROVIDER_ID = "gemini-web-mcp"
export const PROVIDER_NAME = "gemini-web-mcp"
export const PACKAGE_NAME = "@arnoldluo/gemini-web-mcp"
export const PACKAGE_VERSION = "2.1.0"

export const VIRTUAL_HOST = "gemini-web-mcp.local"
export const VIRTUAL_BASE_URL = `https://${VIRTUAL_HOST}/v1`

export const DEFAULT_LOCAL_HOST = "127.0.0.1"
export const DEFAULT_LOCAL_PORT = 14330
export const DEFAULT_CDP_PORT = 29329
export const DEFAULT_SLOTS = 5
export const MAX_SLOTS = 12
export const DEFAULT_MODE = "regular"
export const MODES = Object.freeze(["chat", "regular", "task"])
export const EFFORTS = Object.freeze(["low", "medium", "high"])
export const DEFAULT_PACE_SEC = 2
export const DEFAULT_TOOL_BRIDGE = false
export const DEFAULT_TIMEOUT_SEC = 3600
export const MAX_TIMEOUT_SEC = 7200

export const NPM_CHAT = "@ai-sdk/openai-compatible"
export const GEMINI_APP_URL = "https://gemini.google.com/app"

export const BASE_MODELS = Object.freeze([
  {
    id: "gemini-4-carbon",
    label: "Gemini 4 Carbon",
    description: "Deep reasoning & complex coding (configured mode, default high effort; follows client reasoning_effort)",
  },
  {
    id: "gemini-4-neon",
    label: "Gemini 4 Neon",
    description: "Balanced deep thinking & long-context analysis (configured mode, default high effort; follows client reasoning_effort)",
  },
  {
    id: "gemini-4-hydrogen",
    label: "Gemini 4 Hydrogen",
    description: "Fast everyday responses (configured mode, default low effort; follows client reasoning_effort)",
  },
  {
    id: "gemini-auto",
    label: "Gemini Auto",
    description: "Temporary Chat with model and thinking level selected by the website",
    reasoning: false,
  },
])

export const DEFAULT_MODELS = Object.freeze(
  [...BASE_MODELS, ...BASE_MODELS.filter((base) => base.reasoning !== false).map((base) => ({
    id: `${base.id}-regular`,
    baseModel: base.id,
    label: `${base.label} (Saved Chat)`,
    description: "Regular conversation saved in Gemini history; follows client reasoning_effort (low, medium, high)",
  }))].map((base) => ({
    id: base.id,
    baseModel: base.baseModel ?? base.id,
    name: base.baseModel || base.reasoning === false ? base.label : `${base.label} (Configured mode · may save history)`,
    description: base.description,
    context: 1_000_000,
    output: 65_536,
    reasoning: base.reasoning ?? true,
    attachment: false,
    tool_call: true,
  })),
)

export function toConfigModel(m) {
  return {
    id: m.id,
    name: m.name,
    attachment: Boolean(m.attachment),
    reasoning: Boolean(m.reasoning),
    ...(m.reasoning && { variants: Object.fromEntries(EFFORTS.map(reasoningEffort => [reasoningEffort, { reasoningEffort }])) }),
    temperature: true,
    tool_call: Boolean(m.tool_call),
    limit: { context: m.context || 1_000_000, output: m.output || 65_536 },
    modalities: { input: ["text"], output: ["text"] },
  }
}

export function buildModelsListResponse() {
  return {
    object: "list",
    data: DEFAULT_MODELS.map((m) => ({
      id: m.id,
      object: "model",
      created: 0,
      owned_by: "gemini-web-mcp",
      supported_reasoning_efforts: m.reasoning ? EFFORTS : [],
    })),
  }
}

/** Platform-specific bundled binary filename inside `magpie-plugin/bin/`. */
export function bundledBinaryName(platform = process.platform, arch = process.arch) {
  const ext = platform === "win32" ? ".exe" : ""
  return `gwm-${platform}-${arch}${ext}`
}

/** Locate the single-binary Rust `gwm` executable (prefers Mode 3 bundled binary inside `bin/`). */
export function findGwmBinary(explicitPath = null, { binDir = path.resolve(HERE, "..", "bin") } = {}) {
  const bundled = path.join(binDir, bundledBinaryName())
  if (!explicitPath && !process.env.GWM_BIN && fs.existsSync(bundled)) {
    try {
      fs.accessSync(bundled, fs.constants.X_OK)
      return bundled
    } catch {
      try {
        fs.chmodSync(bundled, 0o755)
        fs.accessSync(bundled, fs.constants.X_OK)
        return bundled
      } catch {}
    }
  }
  const candidates = [
    explicitPath,
    process.env.GWM_BIN,
    bundled,
    path.resolve(HERE, "..", "..", "target", "release", "gwm"),
    path.resolve(HERE, "..", "..", "rust", "target", "release", "gwm"),
    path.join(os.homedir(), ".local", "bin", "gwm"),
  ].filter(Boolean)
  for (const c of candidates) {
    try {
      fs.accessSync(c, fs.constants.X_OK)
      return c
    } catch {}
  }
  return "gwm"
}
