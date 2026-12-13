import { spawn } from "node:child_process"
import fs from "node:fs"
import { open, readFile, stat } from "node:fs/promises"
import path from "node:path"
import { setTimeout as sleep } from "node:timers/promises"
import {
  DEFAULT_CDP_PORT,
  DEFAULT_LOCK_PREFIX,
  DEFAULT_LOGIN_LEASE_PATH,
  DEFAULT_PACE_SEC,
  DEFAULT_SLOTS,
  MAX_SLOTS,
  makeGwmError,
  workerErrorTag,
} from "./constants.mjs"
import { executeRequest, resolveCdpEndpoints } from "./worker.mjs"

export const COOLDOWN_SEC = Object.freeze({
  GW_WEB_LIMIT: 60,
  GW_WEB_NETWORK: 8,
  GW_WEB_BANNER: 8,
  GW_WEB_GENERATION: 8,
  GW_WEB_ERROR: 8,
  GW_BUSY: 2,
})

const FLOCK_BUSY_EXIT = 75
const DEFAULT_POLL_MS = 50
const DEFAULT_LOGIN_LEASE_WAIT_MS = 900_000
const PROC_FLOCK_LINE_RE = /^\d+:\s+FLOCK\s+ADVISORY\s+(WRITE|READ)\s+\d+\s+([0-9a-f]+:[0-9a-f]+:\d+)\b/

/**
 * Linux CLOCK_MONOTONIC in milliseconds (matches Python `int(time.monotonic() * 1000)`).
 */
export function monotonicNowMs() {
  return Number(process.hrtime.bigint() / 1_000_000n)
}

export function resolveRuntimeDir(explicitDir = null) {
  const dir =
    String(explicitDir || "").trim() ||
    String(process.env.GWM_RUNTIME_DIR || "").trim() ||
    String(process.env.XDG_RUNTIME_DIR || "").trim() ||
    `/run/user/${typeof process.getuid === "function" ? process.getuid() : 0}`
  if (!path.isAbsolute(dir)) {
    throw makeGwmError("GW_INVALID_REQUEST", "Runtime directory must be absolute", 503)
  }
  return dir
}

function resolveFlockBin(explicitBin = null) {
  if (explicitBin) return explicitBin
  if (fs.existsSync("/usr/bin/flock")) return "/usr/bin/flock"
  if (fs.existsSync("/bin/flock")) return "/bin/flock"
  return "flock"
}

/**
 * Format a Linux `stat(2)` `st_dev`/`st_ino` into the `/proc/locks` `<major>:<minor>:<ino>` key.
 */
export function formatProcLockKey(st) {
  const d = BigInt(st.dev)
  const major = Number(((d >> 8n) & 0xfffn) | ((d >> 32n) & ~0xfffn))
  const minor = Number((d & 0xffn) | ((d >> 12n) & 0xffffff00n))
  return `${major.toString(16).padStart(2, "0")}:${minor.toString(16).padStart(2, "0")}:${st.ino}`
}

/**
 * Parse held Linux `flock(2)` advisory locks from `/proc/locks` content.
 * Waiting locks (`->`) are excluded so only currently held locks are reported.
 */
export function parseProcFlocks(text) {
  const writes = new Set()
  const allLocks = new Set()
  for (const line of String(text || "").split("\n")) {
    const m = PROC_FLOCK_LINE_RE.exec(line)
    if (!m) continue
    const mode = m[1]
    const key = m[2].toLowerCase()
    allLocks.add(key)
    if (mode === "WRITE") writes.add(key)
  }
  return { writes, allLocks }
}

/**
 * Acquire a Linux `flock(2)` on an already-open file descriptor via `/usr/bin/flock`.
 * Because Linux `flock(2)` attaches to the open file description inherited by FD 3,
 * the lock remains held by the parent process after `flock` exits until `fh.close()`.
 */
async function tryFlockFd(fd, { shared = false, flockBin = resolveFlockBin() } = {}) {
  const args = ["-n", shared ? "-s" : "-x", "-E", String(FLOCK_BUSY_EXIT), "3"]
  const code = await new Promise((resolve, reject) => {
    const child = spawn(flockBin, args, {
      stdio: ["ignore", "ignore", "ignore", fd],
    })
    child.once("error", reject)
    child.once("close", (status) => resolve(status))
  })
  if (code === 0) return true
  if (code === FLOCK_BUSY_EXIT) return false
  throw makeGwmError("GW_BROWSER_UNAVAILABLE", `flock failed with exit code ${code}`, 503)
}

async function openRegularLockFile(filePath, { requirePrivate = false } = {}) {
  const { O_CREAT, O_RDWR, O_NOFOLLOW, O_NONBLOCK } = fs.constants
  let fh
  try {
    fh = await open(filePath, O_RDWR | O_CREAT | O_NOFOLLOW | O_NONBLOCK, 0o600)
    const st = await fh.stat()
    if (!st.isFile()) {
      throw makeGwmError("GW_INVALID_REQUEST", `Lock path is not a regular file: ${filePath}`, 503)
    }
    if (requirePrivate) {
      const uid = typeof process.getuid === "function" ? process.getuid() : st.uid
      if (st.uid !== uid || (st.mode & 0o077) !== 0 || st.nlink !== 1) {
        throw makeGwmError("GW_INVALID_REQUEST", `Unsafe pace file permissions or link count: ${filePath}`, 400)
      }
    }
    return fh
  } catch (err) {
    await fh?.close().catch(() => {})
    if (err?.tag) throw err
    throw makeGwmError("GW_BROWSER_UNAVAILABLE", `Unable to open lock file ${filePath}: ${err?.message || err}`, 503)
  }
}

async function tryAcquireFileLock(filePath, { shared = false, flockBin = resolveFlockBin() } = {}) {
  const fh = await openRegularLockFile(filePath)
  try {
    const ok = await tryFlockFd(fh.fd, { shared, flockBin })
    if (!ok) {
      await fh.close().catch(() => {})
      return null
    }
    return fh
  } catch (err) {
    await fh.close().catch(() => {})
    throw err
  }
}

async function sleepAbortable(ms, signal) {
  if (signal?.aborted) throw makeGwmError("GW_CANCELLED", "Slot acquisition cancelled", 499)
  try {
    await sleep(ms, undefined, signal ? { signal } : undefined)
  } catch (err) {
    if (signal?.aborted || err?.name === "AbortError" || err?.code === "ABORT_ERR") {
      throw makeGwmError("GW_CANCELLED", "Slot acquisition cancelled", 499)
    }
    throw err
  }
}

export class CooperativeSlotPool {
  constructor({
    slots = DEFAULT_SLOTS,
    runtimeDir = null,
    lockPrefix = DEFAULT_LOCK_PREFIX,
    loginLeasePath = DEFAULT_LOGIN_LEASE_PATH,
    paceFile = null,
    paceSec = DEFAULT_PACE_SEC,
    pollMs = DEFAULT_POLL_MS,
    loginLeaseWaitMs = DEFAULT_LOGIN_LEASE_WAIT_MS,
    flockBin = null,
    procLocksPath = "/proc/locks",
    clock = monotonicNowMs,
    cdpUrl = null,
    cdpPort = DEFAULT_CDP_PORT,
    geminiUrl = null,
    selectors = null,
    workerExecutor = executeRequest,
  } = {}) {
    const n = Number(slots)
    if (!Number.isInteger(n) || n < 1 || n > MAX_SLOTS) {
      throw makeGwmError("GW_INVALID_REQUEST", `slots must be an integer 1..${MAX_SLOTS}`, 400)
    }
    this.slots = n
    this.runtimeDir = resolveRuntimeDir(runtimeDir)
    this.lockPrefix = String(lockPrefix || DEFAULT_LOCK_PREFIX)
    this.loginLeasePath = loginLeasePath === null ? null : String(loginLeasePath)
    this.paceFile =
      paceFile !== null && paceFile !== undefined
        ? String(paceFile).trim() || null
        : String(process.env.GW_PACE_FILE || process.env.GWM_PACE_FILE || "").trim() || null
    this.paceSec = Number.isFinite(Number(paceSec)) && Number(paceSec) >= 0 ? Number(paceSec) : DEFAULT_PACE_SEC
    this.pollMs = Math.max(5, Number(pollMs) || DEFAULT_POLL_MS)
    this.loginLeaseWaitMs = Math.max(100, Number(loginLeaseWaitMs) || DEFAULT_LOGIN_LEASE_WAIT_MS)
    this.flockBin = resolveFlockBin(flockBin)
    this.procLocksPath = procLocksPath
    this.clock = clock
    this.cdpUrl = cdpUrl || `http://127.0.0.1:${Number(cdpPort) || DEFAULT_CDP_PORT}`
    this.geminiUrl = geminiUrl
    this.selectors = selectors
    this.workerExecutor = workerExecutor
    this._cursor = 0
    this._inProcessNextAllowedMs = 0
  }

  globalLockPath() {
    return path.join(this.runtimeDir, `${this.lockPrefix}.lock`)
  }

  slotLockPath(slot) {
    return path.join(this.runtimeDir, `${this.lockPrefix}-${slot}.lock`)
  }

  isLoginLeaseActive() {
    if (!this.loginLeasePath) return false
    try {
      return fs.existsSync(this.loginLeasePath)
    } catch {
      return false
    }
  }

  /**
   * Matches `bridge.py` `admit()` monotonic pacing & 429 cooldown protocol.
   * Returns `true` when launch is admitted (or cooldown recorded), `false` if caller must wait.
   */
  async admitPace({ failure = null } = {}) {
    const delaySec = failure ? COOLDOWN_SEC[failure] ?? this.paceSec : this.paceSec
    if (!this.paceFile) {
      const now = this.clock()
      if (!failure && now < this._inProcessNextAllowedMs) return false
      this._inProcessNextAllowedMs = Math.max(this._inProcessNextAllowedMs, now + Math.round(delaySec * 1000))
      return true
    }

    const fh = await openRegularLockFile(this.paceFile, { requirePrivate: true })
    try {
      const locked = await tryFlockFd(fh.fd, { shared: false, flockBin: this.flockBin })
      if (!locked) return false
      const buf = Buffer.alloc(64)
      const { bytesRead } = await fh.read(buf, 0, buf.length, 0)
      const raw = buf.subarray(0, bytesRead).toString("utf8").trim()
      const current = this.clock()
      const maxWindowMs = Math.max(60_000, Math.round(this.paceSec * 1000))
      let after = raw ? Number.parseInt(raw, 10) : 0
      if (!Number.isFinite(after) || after < 0 || after > current + maxWindowMs) {
        after = 0
      }
      if (!failure && current < after) {
        return false
      }
      const nextStamp = String(Math.max(after, current + Math.round(delaySec * 1000)))
      const out = Buffer.from(nextStamp, "utf8")
      await fh.write(out, 0, out.length, 0)
      await fh.truncate(out.length)
      return true
    } finally {
      await fh.close().catch(() => {})
    }
  }

  async recordFailure(tagOrLabel, signal = null) {
    const tag = workerErrorTag(tagOrLabel)
    if (!(tag in COOLDOWN_SEC)) return false
    for (let attempt = 0; attempt < 100; attempt++) {
      if (signal?.aborted) return false
      const ok = await this.admitPace({ failure: tag })
      if (ok) return true
      await sleep(10)
    }
    return false
  }

  /**
   * Acquire a cooperative shared global lock + exclusive slot lock (`1..slots`).
   * Coexists cleanly with external `run-next`/`run-23` workers without patching.
   */
  async acquireSlot({ signal = null, timeoutMs = null, skipPace = false } = {}) {
    if (!fs.existsSync(this.runtimeDir)) {
      throw makeGwmError("GW_BROWSER_UNAVAILABLE", `Runtime lock directory missing: ${this.runtimeDir}`, 503)
    }
    const deadline = timeoutMs !== null && timeoutMs !== undefined ? this.clock() + timeoutMs : Infinity
    const leaseDeadline = this.clock() + this.loginLeaseWaitMs

    while (true) {
      if (signal?.aborted) throw makeGwmError("GW_CANCELLED", "Slot acquisition cancelled", 499)
      if (this.clock() >= deadline) throw makeGwmError("GW_TIMEOUT", "Timed out waiting for a free browser slot", 504)

      // 1. Acquire shared lock on alpha-mcp.lock.
      // If a human desktop login lease holds an exclusive lock on alpha-mcp.lock,
      // wait patiently while /run/gemini-console/approved is active (or until timeout/abort).
      const globalFh = await tryAcquireFileLock(this.globalLockPath(), {
        shared: true,
        flockBin: this.flockBin,
      })
      if (!globalFh) {
        if (this.isLoginLeaseActive() && this.clock() >= leaseDeadline) {
          throw makeGwmError("GW_BUSY", "Timed out waiting for exclusive desktop login lease", 429)
        }
        await sleepAbortable(this.pollMs, signal)
        continue
      }

      // 2. Scan slots 1..N round-robin for an available exclusive slot lock.
      let slotFh = null
      let chosenSlot = null
      const start = this._cursor % this.slots
      try {
        for (let i = 0; i < this.slots; i++) {
          const slot = ((start + i) % this.slots) + 1
          const candidate = await tryAcquireFileLock(this.slotLockPath(slot), {
            shared: false,
            flockBin: this.flockBin,
          })
          if (candidate) {
            slotFh = candidate
            chosenSlot = slot
            this._cursor = slot % this.slots
            break
          }
        }

        if (!slotFh) {
          await globalFh.close().catch(() => {})
          await sleepAbortable(this.pollMs, signal)
          continue
        }

        // 3. Enforce monotonic launch spacing & 429 cooldown via GW_PACE_FILE.
        if (!skipPace) {
          const admitted = await this.admitPace()
          if (!admitted) {
            await slotFh.close().catch(() => {})
            await globalFh.close().catch(() => {})
            await sleepAbortable(this.pollMs, signal)
            continue
          }
        }
      } catch (err) {
        await slotFh?.close().catch(() => {})
        await globalFh.close().catch(() => {})
        throw err
      }

      let released = false
      const release = async () => {
        if (released) return
        released = true
        await slotFh.close().catch(() => {})
        await globalFh.close().catch(() => {})
      }

      return {
        slot: chosenSlot,
        release,
        recordFailure: (tagOrLabel) => this.recordFailure(tagOrLabel),
      }
    }
  }

  async withSlot(work, { signal = null, timeoutMs = null, skipPace = false } = {}) {
    const lease = await this.acquireSlot({ signal, timeoutMs, skipPace })
    try {
      return await work(lease.slot)
    } catch (err) {
      const tag = err?.tag || workerErrorTag(err?.message)
      if (tag in COOLDOWN_SEC) {
        await lease.recordFailure(tag).catch(() => {})
      }
      throw err
    } finally {
      await lease.release()
    }
  }

  /**
   * Execute a Gemini Web prompt through an acquired cooperative slot, enforcing
   * a single wall-clock deadline across slot wait + worker execution.
   */
  async runPrompt(
    promptText,
    {
      model,
      mode = "task",
      effort = mode === "task" ? "default" : "high",
      timeoutSec = 600,
      expectJsonObject = undefined,
      signal = null,
      cdpUrl = this.cdpUrl,
      geminiUrl = this.geminiUrl,
      selectors = this.selectors,
    } = {},
  ) {
    const totalMs = Math.max(1, Math.round(Number(timeoutSec) * 1000))
    const deadlineMs = this.clock() + totalMs

    return this.withSlot(
      async (slot) => {
        const remainingMs = deadlineMs - this.clock()
        if (remainingMs <= 0) {
          throw makeGwmError("GW_TIMEOUT", "Request timeout budget exhausted while waiting for slot", 504)
        }
        const remainingSec = Math.max(1, Math.ceil(remainingMs / 1000))
        const req = {
          prompt: promptText,
          model,
          effort,
          timeout_sec: remainingSec,
          ...(mode === "task" ? { mode: "task" } : {}),
          ...(expectJsonObject !== undefined ? { expect_json_object: Boolean(expectJsonObject) } : {}),
        }

        const budgetAc = new AbortController()
        const budgetTimer = setTimeout(
          () => budgetAc.abort(makeGwmError("GW_TIMEOUT", "Request timed out", 504)),
          Math.max(1, remainingMs),
        )
        const execSignal = signal ? AbortSignal.any([signal, budgetAc.signal]) : budgetAc.signal

        try {
          const result = await this.workerExecutor(req, execSignal, {
            cdpUrl,
            geminiUrl: geminiUrl || undefined,
            slot: String(slot),
            selectors,
            expectJsonObject,
          })
          return {
            text: result.response,
            model: result.model,
            effort: result.effort,
            mode,
            slot,
            usage: null,
          }
        } catch (err) {
          if (budgetAc.signal.aborted && !signal?.aborted) {
            throw makeGwmError("GW_TIMEOUT", "Request timed out", 504)
          }
          throw err
        } finally {
          clearTimeout(budgetTimer)
        }
      },
      { signal, timeoutMs: totalMs },
    )
  }

  /**
   * Read-only lock inspection via Linux `/proc/locks` — zero `flock` acquisition,
   * zero file creation, zero subprocesses, never collides with `run-23` / `bridge.py` / `gwm`.
   */
  async _probeLocksReadOnly() {
    const content = await readFile(this.procLocksPath, "utf8")
    const { writes, allLocks } = parseProcFlocks(content)

    let globalExclusiveLocked = false
    try {
      const st = await stat(this.globalLockPath(), { bigint: true })
      globalExclusiveLocked = writes.has(formatProcLockKey(st))
    } catch (err) {
      if (err?.code !== "ENOENT") globalExclusiveLocked = true
    }

    const slotStatuses = []
    for (let slot = 1; slot <= this.slots; slot++) {
      let busy = false
      try {
        const st = await stat(this.slotLockPath(slot), { bigint: true })
        busy = allLocks.has(formatProcLockKey(st))
      } catch (err) {
        if (err?.code !== "ENOENT") busy = true
      }
      slotStatuses.push({ slot, busy })
    }

    return { globalExclusiveLocked, slotStatuses }
  }

  /**
   * Non-Linux fallback when `/proc/locks` is unavailable.
   */
  async _probeLocksFallback() {
    let globalExclusiveLocked = false
    const slotStatuses = []

    try {
      const probeGlobal = await tryAcquireFileLock(this.globalLockPath(), {
        shared: true,
        flockBin: this.flockBin,
      })
      if (probeGlobal) {
        await probeGlobal.close().catch(() => {})
      } else {
        globalExclusiveLocked = true
      }
    } catch {
      globalExclusiveLocked = true
    }

    for (let slot = 1; slot <= this.slots; slot++) {
      let busy = true
      try {
        const probe = await tryAcquireFileLock(this.slotLockPath(slot), {
          shared: false,
          flockBin: this.flockBin,
        })
        if (probe) {
          busy = false
          await probe.close().catch(() => {})
        }
      } catch {
        busy = true
      }
      slotStatuses.push({ slot, busy })
    }

    return { globalExclusiveLocked, slotStatuses }
  }

  /**
   * STRICT GW-MCP-03 INVARIANT:
   * Only probes `GET /json/version` and local lock status (read-only via `/proc/locks` on Linux).
   * NEVER calls `/json/list`, NEVER opens CDP WebSockets, NEVER acquires `flock` on Linux,
   * and NEVER touches or inspects any active `about:blank#gw-mcp-*` task tabs!
   */
  async probeHealth({ cdpUrl = this.cdpUrl, fetchImpl = globalThis.fetch, signal = null } = {}) {
    const { httpBase } = resolveCdpEndpoints({ cdpUrl })
    let cdpReachable = false
    let browser = null
    let protocolVersion = null
    let cdpError = null

    try {
      const probeSignal = signal ? AbortSignal.any([signal, AbortSignal.timeout(1500)]) : AbortSignal.timeout(1500)
      const res = await fetchImpl(`${httpBase}/json/version`, {
        method: "GET",
        signal: probeSignal,
        redirect: "error",
      })
      if (res.ok) {
        const info = await res.json().catch(() => null)
        if (info && typeof info === "object") {
          cdpReachable = true
          browser = info.Browser || null
          protocolVersion = info["Protocol-Version"] || null
        }
      } else {
        cdpError = `HTTP ${res.status}`
      }
    } catch (err) {
      cdpError = err?.message || "CDP unreachable"
    }

    const loginLeaseActive = this.isLoginLeaseActive()
    let globalExclusiveLocked = false
    let slotStatuses = []

    if (fs.existsSync(this.runtimeDir)) {
      const useProcLocks = Boolean(this.procLocksPath && fs.existsSync(this.procLocksPath))
      const probed = useProcLocks ? await this._probeLocksReadOnly() : await this._probeLocksFallback()
      globalExclusiveLocked = probed.globalExclusiveLocked
      slotStatuses = probed.slotStatuses
    } else {
      for (let slot = 1; slot <= this.slots; slot++) {
        slotStatuses.push({ slot, busy: true })
      }
    }

    const freeSlots = globalExclusiveLocked ? 0 : slotStatuses.filter((s) => !s.busy).length

    return {
      cdpUrl: httpBase,
      cdpReachable,
      browser,
      protocolVersion,
      cdpError,
      loginLeaseActive,
      globalExclusiveLocked,
      totalSlots: this.slots,
      freeSlots,
      busySlots: this.slots - freeSlots,
      slots: slotStatuses,
    }
  }
}
