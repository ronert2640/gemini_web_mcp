import test, { after } from "node:test"
import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { once } from "node:events"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { CooperativeSlotPool, monotonicNowMs } from "../lib/slot-pool.mjs"
import { WorkerError } from "../lib/worker.mjs"

const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "agm-slot-pool-test-"))
after(() => {
  fs.rmSync(tmpRoot, { recursive: true, force: true })
})

function holdExternalFlock(args) {
  const child = spawn("/usr/bin/flock", [...args, "/bin/sh", "-c", "printf ready; read -r _"], {
    stdio: ["pipe", "pipe", "pipe"],
  })
  const closed = once(child, "close")
  return {
    child,
    async waitReady() {
      const [chunk] = await once(child.stdout, "data")
      assert.equal(String(chunk), "ready")
    },
    async release() {
      child.stdin.end()
      await closed
    },
  }
}

test("cooperative slot coexistence with external run-23 flock worker (shared global + exclusive slot)", async () => {
  const runtimeDir = path.join(tmpRoot, "coexist")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const globalLock = path.join(runtimeDir, "alpha-mcp.lock")
  const slot1Lock = path.join(runtimeDir, "alpha-mcp-1.lock")

  // Simulate an external run-23 worker holding shared alpha-mcp.lock + exclusive alpha-mcp-1.lock.
  const external = spawn(
    "/usr/bin/flock",
    ["-n", "-s", "-E", "75", globalLock, "/usr/bin/flock", "-n", "-E", "75", slot1Lock, "/bin/sh", "-c", "printf ready; read -r _"],
    { stdio: ["pipe", "pipe", "pipe"] },
  )
  const closed = once(external, "close")
  try {
    const [chunk] = await once(external.stdout, "data")
    assert.equal(String(chunk), "ready")

    const pool = new CooperativeSlotPool({
      slots: 5,
      runtimeDir,
      loginLeasePath: path.join(runtimeDir, "no-lease"),
      paceSec: 0,
      pollMs: 10,
    })

    // Our pool MUST coexist: skip busy slot 1 and acquire slot 2 concurrently!
    const acquiredSlots = []
    const l1 = await pool.acquireSlot({ skipPace: true })
    const l2 = await pool.acquireSlot({ skipPace: true })
    acquiredSlots.push(l1.slot, l2.slot)
    assert.ok(!acquiredSlots.includes(1), `must not steal slot 1 from external worker: ${acquiredSlots}`)
    assert.notEqual(l1.slot, l2.slot)

    // Probe health sees slot 1 + l1 + l2 busy, remaining 2 free.
    const health = await pool.probeHealth({
      fetchImpl: async (url) => {
        assert.ok(url.endsWith("/json/version"))
        return new Response(JSON.stringify({ Browser: "Chrome/130", "Protocol-Version": "1.3" }), { status: 200 })
      },
    })
    assert.equal(health.cdpReachable, true)
    assert.equal(health.totalSlots, 5)
    assert.equal(health.freeSlots, 2)
    assert.equal(health.busySlots, 3)
    assert.equal(health.slots.find((s) => s.slot === 1).busy, true)

    await l1.release()
    await l2.release()
  } finally {
    external.stdin.end()
    await closed
  }
})

test("full slot contention waits cleanly and supports AbortSignal cancellation", async () => {
  const runtimeDir = path.join(tmpRoot, "contention")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const pool = new CooperativeSlotPool({
    slots: 2,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceSec: 0,
    pollMs: 15,
  })

  const a = await pool.acquireSlot({ skipPace: true })
  const b = await pool.acquireSlot({ skipPace: true })

  // Cancelled waiter aborts cleanly with GW_CANCELLED.
  const ac = new AbortController()
  setTimeout(() => ac.abort(), 35)
  await assert.rejects(pool.acquireSlot({ signal: ac.signal, skipPace: true }), { tag: "GW_CANCELLED" })

  // Normal waiter acquires as soon as slot a is released.
  const waiting = pool.acquireSlot({ skipPace: true })
  setTimeout(() => a.release(), 35)
  const c = await waiting
  assert.equal(c.slot, a.slot)

  await b.release()
  await c.release()
})

test("respects /run/gemini-console/approved exclusive login lease on alpha-mcp.lock", async () => {
  const runtimeDir = path.join(tmpRoot, "lease")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const leaseFlag = path.join(runtimeDir, "approved")
  fs.writeFileSync(leaseFlag, "1\n")
  const globalLock = path.join(runtimeDir, "alpha-mcp.lock")

  // Desktop login console holds an EXCLUSIVE lock on alpha-mcp.lock.
  const exclusive = holdExternalFlock(["-n", "-x", "-E", "75", globalLock])
  await exclusive.waitReady()

  const pool = new CooperativeSlotPool({
    slots: 3,
    runtimeDir,
    loginLeasePath: leaseFlag,
    paceSec: 0,
    pollMs: 15,
  })

  const healthDuringLease = await pool.probeHealth({
    fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome" }), { status: 200 }),
  })
  assert.equal(healthDuringLease.loginLeaseActive, true)
  assert.equal(healthDuringLease.globalExclusiveLocked, true)
  assert.equal(healthDuringLease.freeSlots, 0)

  let acquired = false
  const waiter = pool.acquireSlot({ skipPace: true }).then((lease) => {
    acquired = true
    return lease
  })
  await new Promise((r) => setTimeout(r, 60))
  assert.equal(acquired, false, "must wait while desktop holds exclusive alpha-mcp.lock")

  // Release desktop login lock -> waiter immediately succeeds!
  await exclusive.release()
  const lease = await waiter
  assert.equal(acquired, true)
  await lease.release()
})

test("GW_PACE_FILE enforces monotonic spacing, 429 cooldown, stale-stamp discard, and private mode", async () => {
  const runtimeDir = path.join(tmpRoot, "pace")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const paceFile = path.join(runtimeDir, "pace.state")

  let fakeNow = 100_000
  const pool = new CooperativeSlotPool({
    slots: 2,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceFile,
    paceSec: 2,
    pollMs: 5,
    clock: () => fakeNow,
  })

  // First launch admitted; writes current + 2000 = 102000.
  assert.equal(await pool.admitPace(), true)
  assert.equal(fs.readFileSync(paceFile, "utf8").trim(), "102000")

  // Immediate second launch denied until 102000.
  fakeNow = 101_500
  assert.equal(await pool.admitPace(), false)

  // After 2s -> admitted.
  fakeNow = 102_000
  assert.equal(await pool.admitPace(), true)

  // Record 429 / GW_WEB_LIMIT -> 60s cooldown.
  fakeNow = 102_500
  assert.equal(await pool.recordFailure("web_limit"), true)
  assert.equal(fs.readFileSync(paceFile, "utf8").trim(), "162500")
  fakeNow = 162_499
  assert.equal(await pool.admitPace(), false)
  fakeNow = 162_500
  assert.equal(await pool.admitPace(), true)

  // Stale timestamp (> current + 60000, e.g. from previous boot) is discarded.
  fs.writeFileSync(paceFile, "999999999", { mode: 0o600 })
  fakeNow = 200_000
  assert.equal(await pool.admitPace(), true)

  // Unsafe permissions (0644) fail closed.
  fs.chmodSync(paceFile, 0o644)
  await assert.rejects(pool.admitPace(), { tag: "GW_INVALID_REQUEST" })
  fs.chmodSync(paceFile, 0o600)

  // Verify real Linux CLOCK_MONOTONIC returns positive integer milliseconds.
  assert.ok(Number.isInteger(monotonicNowMs()) && monotonicNowMs() > 0)
})

test("GW-MCP-03 strict tab isolation: probeHealth ONLY requests /json/version, never /json/list or WebSocket", async () => {
  const runtimeDir = path.join(tmpRoot, "gwmcp03")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const pool = new CooperativeSlotPool({
    slots: 5,
    runtimeDir,
    cdpUrl: "http://127.0.0.1:29229",
    loginLeasePath: path.join(runtimeDir, "no-lease"),
  })

  const visitedPaths = []
  const health = await pool.probeHealth({
    fetchImpl: async (url) => {
      const parsed = new URL(url)
      visitedPaths.push(parsed.pathname)
      if (parsed.pathname !== "/json/version") {
        assert.fail(`GW-MCP-03 VIOLATION: probeHealth touched forbidden CDP path ${parsed.pathname}`)
      }
      return new Response(
        JSON.stringify({
          Browser: "Chrome/131.0.0.0",
          "Protocol-Version": "1.3",
          webSocketDebuggerUrl: "ws://127.0.0.1:29229/devtools/browser/abc",
        }),
        { status: 200 },
      )
    },
  })

  assert.deepEqual(visitedPaths, ["/json/version"])
  assert.equal(health.cdpReachable, true)
  assert.equal(health.browser, "Chrome/131.0.0.0")
  assert.equal(health.freeSlots, 5)
})

test("withSlot records 60s GW_WEB_LIMIT cooldown on WorkerError('web_limit') and releases locks", async () => {
  const runtimeDir = path.join(tmpRoot, "withslot-429")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const paceFile = path.join(runtimeDir, "pace429.state")
  let fakeNow = 500_000
  const pool = new CooperativeSlotPool({
    slots: 2,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceFile,
    paceSec: 2,
    pollMs: 5,
    clock: () => fakeNow,
  })

  await assert.rejects(
    pool.withSlot(async () => {
      throw new WorkerError("web_limit")
    }),
    /web_limit/,
  )
  // Cooldown recorded: 500_000 + 60_000 = 560_000
  assert.equal(fs.readFileSync(paceFile, "utf8").trim(), "560000")
  // Both slot and global locks were released despite failure
  const health = await pool.probeHealth({
    fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome" }), { status: 200 }),
  })
  assert.equal(health.freeSlots, 2)
})
