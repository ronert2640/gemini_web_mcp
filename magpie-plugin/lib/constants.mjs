import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { fileURLToPath } from "node:url"

const HERE = path.dirname(fileURLToPath(import.meta.url))

export const PROVIDER_ID = "gemini-web-mcp"
export const PROVIDER_NAME = "gemini-web-mcp"
export const PACKAGE_NAME = "@arnoldluo/gemini-web-mcp"
export const PACKAGE_VERSION = "2.0.2"

export const VIRTUAL_HOST = "gemini-web-mcp.local"
export const VIRTUAL_BASE_URL = `https://${VIRTUAL_HOST}/v1`

export const DEFAULT_LOCAL_HOST = "127.0.0.1"
export const DEFAULT_LOCAL_PORT = 14330
export const DEFAULT_CDP_PORT = 29329
export const DEFAULT_SLOTS = 5
export const MAX_SLOTS = 12
export const DEFAULT_MODE = "task"
export const DEFAULT_PACE_SEC = 2
export const DEFAULT_TOOL_BRIDGE = false
export const DEFAULT_TIMEOUT_SEC = 1200
export const MAX_TIMEOUT_SEC = 7200

export const NPM_CHAT = "@ai-sdk/openai-compatible"
export const GEMINI_APP_URL = "https://gemini.google.com/app"

export const BASE_MODELS = Object.freeze([
  { id: "gemini-4-carbon", label: "Gemini 4 Carbon", description: "Gemini Web 4 Carbon (Pro / Ultra)" },
  { id: "gemini-4-neon", label: "Gemini 4 Neon", description: "Gemini Web 4 Neon (deep reasoning, Pro / Ultra)" },
  { id: "gemini-4-hydrogen", label: "Gemini 4 Hydrogen", description: "Gemini Web 4 Hydrogen (fast, standard accounts)" },
])

const SUFFIX_SPECS = Object.freeze([
  { suffix: "", nameSuffix: "", descriptionSuffix: "Default mode (Tasks unless thinking effort is set)" },
  { suffix: "-task", nameSuffix: " (Task)", descriptionSuffix: "Explicit native Gemini Task mode" },
  { suffix: "-high", nameSuffix: " (High)", descriptionSuffix: "Quick temporary chat with high thinking effort" },
  { suffix: "-chat", nameSuffix: " (Chat)", descriptionSuffix: "Temporary chat (defaults to high thinking effort)" },
  { suffix: "-chat-high", nameSuffix: " (Chat High)", descriptionSuffix: "Temporary chat with explicit high thinking effort" },
  { suffix: "-chat-med", nameSuffix: " (Chat Medium)", descriptionSuffix: "Temporary chat with explicit medium thinking effort" },
  { suffix: "-chat-low", nameSuffix: " (Chat Low)", descriptionSuffix: "Temporary chat with explicit low thinking effort" },
])

export const DEFAULT_MODELS = Object.freeze(
  BASE_MODELS.flatMap((base) =>
    SUFFIX_SPECS.map((spec) => ({
      id: `${base.id}${spec.suffix}`,
      baseModel: base.id,
      name: `${base.label}${spec.nameSuffix}`,
      description: `${base.description} — ${spec.descriptionSuffix}`,
      context: 1_000_000,
      output: 65_536,
      reasoning: true,
      attachment: false,
      tool_call: true,
    })),
  ),
)

export function toConfigModel(m) {
  return {
    id: m.id,
    name: m.name,
    attachment: Boolean(m.attachment),
    reasoning: Boolean(m.reasoning),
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
