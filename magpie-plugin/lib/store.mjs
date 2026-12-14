import crypto from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import {
  DEFAULT_CDP_PORT,
  DEFAULT_LOCAL_PORT,
  DEFAULT_MODE,
  DEFAULT_PACE_SEC,
  DEFAULT_SLOTS,
  DEFAULT_TIMEOUT_SEC,
  DEFAULT_TOOL_BRIDGE,
  GEMINI_APP_URL,
  MAX_SLOTS,
  MAX_TIMEOUT_SEC,
  PROVIDER_ID,
} from "./constants.mjs"

export function defaultDataDir() {
  const explicit = String(process.env.GWM_MAGPIE_DIR || process.env.GWM_STATE_DIR || "").trim()
  if (explicit) return path.resolve(explicit)
  const xdg = String(process.env.XDG_CONFIG_HOME || "").trim()
  const base = xdg || path.join(os.homedir(), ".config")
  return path.join(base, PROVIDER_ID)
}

export function readStoredApiKey(dataDir = defaultDataDir()) {
  try {
    const stateFile = path.join(path.resolve(dataDir), "state.json")
    const parsed = JSON.parse(fs.readFileSync(stateFile, "utf8"))
    return typeof parsed?.apiKey === "string" ? parsed.apiKey : ""
  } catch {
    return ""
  }
}

export function generateApiKey() {
  return `gwm_${crypto.randomBytes(24).toString("hex")}`
}

export function generateUiToken() {
  return crypto.randomBytes(24).toString("hex")
}

export function maskSecret(value, head = 6, tail = 4) {
  const s = String(value || "")
  if (!s) return ""
  if (s.length <= head + tail + 3) return "*".repeat(Math.min(8, s.length))
  return `${s.slice(0, head)}...${s.slice(-tail)}`
}

export class StateStore {
  constructor(dataDir = defaultDataDir()) {
    this.dataDir = path.resolve(dataDir)
    this.stateFile = path.join(this.dataDir, "state.json")
    this.uiToken = generateUiToken()
    this._state = this._load()
  }

  _ensureDirs() {
    fs.mkdirSync(this.dataDir, { recursive: true, mode: 0o700 })
  }

  _defaults() {
    const cdpPort = Number(process.env.GWM_CDP_PORT) || DEFAULT_CDP_PORT
    const cdpUrl = String(process.env.GWM_CDP_URL || "").trim() || `http://127.0.0.1:${cdpPort}`
    return {
      port: Number(process.env.GWM_GATEWAY_PORT) || DEFAULT_LOCAL_PORT,
      cdpUrl,
      geminiUrl: GEMINI_APP_URL,
      slots: DEFAULT_SLOTS,
      defaultMode: DEFAULT_MODE,
      paceSec: DEFAULT_PACE_SEC,
      toolBridge: DEFAULT_TOOL_BRIDGE,
      apiKey: generateApiKey(),
      requireApiKey: true,
      timeoutSec: DEFAULT_TIMEOUT_SEC,
    }
  }

  _sanitize(raw) {
    const d = this._defaults()
    const merged = { ...d, ...(raw && typeof raw === "object" ? raw : {}) }
    if (!merged.apiKey || typeof merged.apiKey !== "string" || merged.apiKey.length < 32) {
      merged.apiKey = generateApiKey()
    }
    const slots = Number(merged.slots)
    merged.slots = Number.isInteger(slots) && slots >= 1 && slots <= MAX_SLOTS ? slots : DEFAULT_SLOTS
    const port = Number(merged.port)
    merged.port = Number.isInteger(port) && port >= 1 && port <= 65535 ? port : DEFAULT_LOCAL_PORT
    const paceSec = Number(merged.paceSec)
    merged.paceSec = Number.isFinite(paceSec) && paceSec >= 0 && paceSec <= 120 ? paceSec : DEFAULT_PACE_SEC
    const timeoutSec = Number(merged.timeoutSec)
    merged.timeoutSec =
      Number.isInteger(timeoutSec) && timeoutSec >= 1 && timeoutSec <= MAX_TIMEOUT_SEC
        ? timeoutSec
        : DEFAULT_TIMEOUT_SEC
    merged.defaultMode = merged.defaultMode === "chat" ? "chat" : "task"
    merged.toolBridge = Boolean(merged.toolBridge)
    merged.requireApiKey = merged.requireApiKey !== false
    return merged
  }

  _load() {
    this._ensureDirs()
    let existing = {}
    try {
      if (fs.existsSync(this.stateFile)) {
        existing = JSON.parse(fs.readFileSync(this.stateFile, "utf8")) || {}
      }
    } catch {
      existing = {}
    }
    const sanitized = this._sanitize(existing)
    this._save(sanitized)
    return sanitized
  }

  _save(next) {
    this._ensureDirs()
    const tmp = `${this.stateFile}.${process.pid}.${crypto.randomBytes(4).toString("hex")}.tmp`
    fs.writeFileSync(tmp, `${JSON.stringify(next, null, 2)}\n`, { mode: 0o600 })
    fs.renameSync(tmp, this.stateFile)
  }

  get() {
    return { ...this._state }
  }

  update(patch) {
    const next = this._sanitize({ ...this._state, ...patch })
    this._state = next
    this._save(next)
    return this.get()
  }

  rotateApiKey() {
    return this.update({ apiKey: generateApiKey() })
  }
}
