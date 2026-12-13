import test, { after } from "node:test"
import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { once } from "node:events"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { CooperativeSlotPool, TaskDedup, monotonicNowMs } from "../lib/slot-pool.mjs"
import { WorkerError } from "../lib/worker.mjs"

const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "gwm-slot-pool-test-"))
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

test("P0-2: probeHealth uses read-only /proc/locks on Linux (zero flock acquisition, zero file creation, zero subprocesses)", async () => {
  const runtimeDir = path.join(tmpRoot, "proclocks-readonly")
  fs.mkdirSync(runtimeDir, { recursive: true })

  // Set an invalid flockBin to prove probeHealth NEVER spawns flock on Linux!
  const pool = new CooperativeSlotPool({
    slots: 5,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    flockBin: "/nonexistent/flock-must-not-run-during-probe",
  })

  // Missing lock files (ENOENT) MUST report busy: false and MUST NOT be created by probeHealth!
  const hEmpty = await pool.probeHealth({
    fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome/132" }), { status: 200 }),
  })
  assert.equal(hEmpty.globalExclusiveLocked, false)
  assert.equal(hEmpty.freeSlots, 5)
  assert.equal(hEmpty.busySlots, 0)
  assert.deepEqual(fs.readdirSync(runtimeDir), [], "probeHealth must NOT create lock files")

  // Concurrent /health polls must never collide or report false busy slots
  const concurrent = await Promise.all(
    Array.from({ length: 8 }, () =>
      pool.probeHealth({
        fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome/132" }), { status: 200 }),
      }),
    ),
  )
  for (const h of concurrent) {
    assert.equal(h.freeSlots, 5)
    assert.equal(h.globalExclusiveLocked, false)
  }

  // External flock on slot 2 -> read-only /proc/locks sees ONLY slot 2 busy, still zero subprocesses!
  const slot2Lock = path.join(runtimeDir, "alpha-mcp-2.lock")
  const holder = holdExternalFlock(["-n", "-x", "-E", "75", slot2Lock])
  await holder.waitReady()
  try {
    const hBusy = await pool.probeHealth({
      fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome/132" }), { status: 200 }),
    })
    assert.equal(hBusy.freeSlots, 4)
    assert.equal(hBusy.busySlots, 1)
    assert.equal(hBusy.slots.find((s) => s.slot === 2).busy, true)
    assert.equal(hBusy.slots.find((s) => s.slot === 1).busy, false)
  } finally {
    await holder.release()
  }
})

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

    // Probe health sees slot 1 + l1 + l2 busy, remaining 2 free, and shared global lock is NOT exclusive.
    const health = await pool.probeHealth({
      fetchImpl: async (url) => {
        assert.ok(url.endsWith("/json/version"))
        return new Response(JSON.stringify({ Browser: "Chrome/130", "Protocol-Version": "1.3" }), { status: 200 })
      },
    })
    assert.equal(health.cdpReachable, true)
    assert.equal(health.globalExclusiveLocked, false)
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

  // Releasing ONLY exclusive lock while login lease marker still exists MUST keep blocking!
  await exclusive.release()
  await new Promise((r) => setTimeout(r, 45))
  assert.equal(acquired, false, "must keep waiting while /run/gemini-console/approved marker still exists")

  // Removing the login lease marker -> waiter immediately succeeds!
  fs.unlinkSync(leaseFlag)
  const lease = await waiter
  assert.equal(acquired, true)
  await lease.release()
})

test("P1-02: login lease marker ALONE (without exclusive flock) blocks admission, reports 0 freeSlots, and rejects with GW_BROWSER_UNAVAILABLE", async () => {
  const runtimeDir = path.join(tmpRoot, "lease-marker-only")
  fs.mkdirSync(runtimeDir, { recursive: true })
  const leaseFlag = path.join(runtimeDir, "approved")
  fs.writeFileSync(leaseFlag, "1\n")

  let workerCalled = false
  const pool = new CooperativeSlotPool({
    slots: 3,
    runtimeDir,
    loginLeasePath: leaseFlag,
    paceSec: 0,
    pollMs: 10,
    loginLeaseWaitMs: 100,
    workerExecutor: async () => {
      workerCalled = true
      return { status: "SUCCESS", model: "gemini-4-carbon", effort: "default", response: "ok", usage: null }
    },
  })

  // No exclusive flock is held on alpha-mcp.lock, ONLY the marker file exists.
  const health = await pool.probeHealth({
    fetchImpl: async () => new Response(JSON.stringify({ Browser: "Chrome" }), { status: 200 }),
  })
  assert.equal(health.loginLeaseActive, true)
  assert.equal(health.globalExclusiveLocked, false)
  assert.equal(health.freeSlots, 0)
  assert.equal(health.busySlots, 3)

  // Caller timeout while marker exists -> rejects with GW_BROWSER_UNAVAILABLE (503), never invokes worker.
  await assert.rejects(pool.acquireSlot({ timeoutMs: 45, skipPace: true }), {
    tag: "GW_BROWSER_UNAVAILABLE",
    httpStatus: 503,
  })
  await assert.rejects(
    pool.runPrompt("hello", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 0.045 }),
    { tag: "GW_BROWSER_UNAVAILABLE", httpStatus: 503 },
  )
  assert.equal(workerCalled, false)

  // Even without caller timeoutMs, hitting loginLeaseWaitMs rejects with GW_BROWSER_UNAVAILABLE (503).
  await assert.rejects(pool.acquireSlot({ skipPace: true }), {
    tag: "GW_BROWSER_UNAVAILABLE",
    httpStatus: 503,
  })

  // Waiter blocks while marker exists alone, then acquires immediately once marker is removed.
  let acquired = false
  const waiter = pool.acquireSlot({ skipPace: true, timeoutMs: 1000 }).then((lease) => {
    acquired = true
    return lease
  })
  await new Promise((r) => setTimeout(r, 40))
  assert.equal(acquired, false)
  fs.unlinkSync(leaseFlag)
  const lease = await waiter
  assert.equal(acquired, true)
  await lease.release()
})

test("P1-03: TaskDedup coalesces concurrent identical mode=task calls, refcounts waiters, isolates timeouts/cancel, validates expect_json_object without duplicates, and bounds cache", async () => {
  const runtimeDir = path.join(tmpRoot, "task-dedup")
  fs.mkdirSync(runtimeDir, { recursive: true })

  let fakeNow = 10_000
  let workerCalls = 0
  let lastSignalAborted = false
  let releaseDriver = null

  const pool = new CooperativeSlotPool({
    slots: 3,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceSec: 0,
    pollMs: 10,
    clock: () => fakeNow,
    taskDedupWindowSec: 30,
    workerExecutor: async (req, signal) => {
      workerCalls += 1
      const callNum = workerCalls
      if (req.prompt === "WAIT_BARRIER") {
        await new Promise((resolve, reject) => {
          releaseDriver = () => resolve()
          signal.addEventListener("abort", () => {
            lastSignalAborted = true
            reject(signal.reason || new Error("aborted"))
          })
        })
      }
      if (req.prompt === "PROSE_THEN_JSON_CHECK") {
        return { status: "SUCCESS", model: req.model, effort: req.effort, response: "just plain prose", usage: null }
      }
      if (req.prompt === "VALID_JSON_PROMPT") {
        return { status: "SUCCESS", model: req.model, effort: req.effort, response: '{"ok":true}', usage: null }
      }
      return {
        status: "SUCCESS",
        model: req.model,
        effort: req.effort,
        response: `resp#${callNum}:${req.prompt}`,
        usage: null,
      }
    },
  })

  // 1. Concurrent identical mode="task" calls invoke the driver ONCE!
  const p1 = pool.runPrompt("WAIT_BARRIER", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  const p2 = pool.runPrompt("WAIT_BARRIER", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  const p3 = pool.runPrompt("WAIT_BARRIER", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  // Wait for worker to start
  while (!releaseDriver) await new Promise((r) => setTimeout(r, 5))
  assert.equal(workerCalls, 1)
  releaseDriver()
  releaseDriver = null
  const [r1, r2, r3] = await Promise.all([p1, p2, p3])
  assert.equal(workerCalls, 1)
  assert.equal(r1.text, "resp#1:WAIT_BARRIER")
  assert.equal(r2.text, "resp#1:WAIT_BARRIER")
  assert.equal(r3.text, "resp#1:WAIT_BARRIER")

  // 2. Subsequent identical call within 30s hits cache; after 30s window expires, invokes driver again.
  fakeNow += 29_000
  const cached = await pool.runPrompt("WAIT_BARRIER", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  assert.equal(workerCalls, 1)
  assert.equal(cached.text, "resp#1:WAIT_BARRIER")

  fakeNow += 2_000 // total 31s > 30s
  const pFresh = pool.runPrompt("WAIT_BARRIER", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  while (!releaseDriver) await new Promise((r) => setTimeout(r, 5))
  releaseDriver()
  releaseDriver = null
  const fresh = await pFresh
  assert.equal(workerCalls, 2)
  assert.equal(fresh.text, "resp#2:WAIT_BARRIER")

  // 3. Per-waiter timeout & cancellation with waiter refcounting:
  //    Waiter A aborts, Waiter B times out, Waiter C still succeeds!
  fakeNow += 35_000
  lastSignalAborted = false
  const acA = new AbortController()
  const wA = pool.runPrompt("WAIT_BARRIER", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    taskTimeoutSec: 5,
    signal: acA.signal,
  })
  const wB = pool.runPrompt("WAIT_BARRIER", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 0.03,
    taskTimeoutSec: 5,
  })
  const wC = pool.runPrompt("WAIT_BARRIER", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    taskTimeoutSec: 5,
  })
  while (!releaseDriver) await new Promise((r) => setTimeout(r, 5))
  acA.abort()
  await assert.rejects(wA, { tag: "GW_CANCELLED" })
  await assert.rejects(wB, { tag: "GW_TIMEOUT" })
  assert.equal(lastSignalAborted, false, "shared task MUST stay alive while waiter C remains")
  releaseDriver()
  releaseDriver = null
  const resC = await wC
  assert.equal(resC.text, "resp#3:WAIT_BARRIER")
  assert.equal(workerCalls, 3)

  // 4. When ALL waiters cancel (refcount drops to 0), shared task IS aborted cleanly.
  fakeNow += 35_000
  lastSignalAborted = false
  const acOnly = new AbortController()
  const wOnly = pool.runPrompt("WAIT_BARRIER", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    signal: acOnly.signal,
  })
  while (!releaseDriver) await new Promise((r) => setTimeout(r, 5))
  acOnly.abort()
  await assert.rejects(wOnly, { tag: "GW_CANCELLED" })
  await new Promise((r) => setTimeout(r, 20))
  assert.equal(lastSignalAborted, true, "shared task MUST abort once last waiter leaves")
  releaseDriver = null
  assert.equal(workerCalls, 4)

  // 5. expect_json_object post-validation without spawning duplicate persistent tasks!
  const proseRes = await pool.runPrompt("PROSE_THEN_JSON_CHECK", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    expectJsonObject: false,
  })
  assert.equal(proseRes.text, "just plain prose")
  assert.equal(workerCalls, 5)
  await assert.rejects(
    pool.runPrompt("PROSE_THEN_JSON_CHECK", {
      model: "gemini-4-carbon",
      mode: "task",
      effort: "default",
      timeoutSec: 5,
      expectJsonObject: true,
    }),
    { tag: "GW_RESPONSE_INCOMPLETE", httpStatus: 502 },
  )
  assert.equal(workerCalls, 5, "expect_json_object post-validation MUST NOT spawn a duplicate task")

  const jsonRes1 = await pool.runPrompt("VALID_JSON_PROMPT", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    expectJsonObject: false,
  })
  assert.equal(jsonRes1.text, '{"ok":true}')
  assert.equal(workerCalls, 6)
  const jsonRes2 = await pool.runPrompt("VALID_JSON_PROMPT", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    expectJsonObject: true,
  })
  assert.equal(jsonRes2.text, '{"ok":true}')
  assert.equal(workerCalls, 6, "valid JSON cached task reused for expect_json_object=true")

  // 6. mode="chat" is NEVER deduplicated.
  const chatBefore = workerCalls
  await pool.runPrompt("same-chat", { model: "gemini-4-carbon", mode: "chat", effort: "high", timeoutSec: 5 })
  await pool.runPrompt("same-chat", { model: "gemini-4-carbon", mode: "chat", effort: "high", timeoutSec: 5 })
  assert.equal(workerCalls, chatBefore + 2)

  // 7. Bounded cache strictly capped at maxEntries (default 256).
  const dedup = new TaskDedup({ windowSec: 30, clock: () => fakeNow })
  for (let i = 0; i < 270; i++) {
    await dedup.run({
      model: "gemini-4-carbon",
      prompt: `bounded-${i}`,
      timeoutSec: 5,
      execute: async () => ({ text: `v${i}`, model: "gemini-4-carbon", effort: "default", mode: "task", usage: null }),
    })
  }
  assert.equal(dedup.cachedLen(), 256)
})

test("GW_PACE_FILE enforces monotonic spacing, 429 cooldown, P2-3 dynamic stale-stamp window, and private mode", async () => {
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

  // P2-3: Large paceSec (90s) respects Math.max(60_000, paceSec * 1000) window
  pool.paceSec = 90
  fakeNow = 200_000
  assert.equal(await pool.admitPace(), true)
  assert.equal(fs.readFileSync(paceFile, "utf8").trim(), "290000")
  fakeNow = 210_000 // 290_000 is 80s ahead (> 60s, <= 90s) -> must NOT discard!
  assert.equal(await pool.admitPace(), false)

  // Stale timestamp (> current + max(60_000, paceSec * 1000)) is discarded.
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

test("P1-4: runPrompt enforces a single deadlineMs budget across slot-wait and worker execution", async () => {
  const runtimeDir = path.join(tmpRoot, "budget")
  fs.mkdirSync(runtimeDir, { recursive: true })

  let fakeNow = 10_000
  let capturedTimeoutSec = null
  const pool = new CooperativeSlotPool({
    slots: 1,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceSec: 0,
    pollMs: 10,
    clock: () => fakeNow,
    workerExecutor: async (req, signal) => {
      capturedTimeoutSec = req.timeout_sec
      if (req.prompt === "HANG") {
        await new Promise((_res, rej) => {
          signal.addEventListener("abort", () => rej(signal.reason || new Error("aborted")))
        })
      }
      return { status: "SUCCESS", model: req.model, effort: req.effort, response: "ok", usage: null }
    },
  })

  // Hold the only slot while clock advances 3.2s of a 5s budget -> worker must receive timeout_sec === 2!
  const lease = await pool.acquireSlot({ skipPace: true })
  const pending = pool.runPrompt("hello", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  await new Promise((r) => setTimeout(r, 25))
  fakeNow = 13_200 // 1.8s remaining
  await lease.release()
  const out = await pending
  assert.equal(out.text, "ok")
  assert.equal(capturedTimeoutSec, 2, "worker timeout_sec must reflect remaining budget after slot wait")

  // If budget expires during execution, runPrompt aborts worker with GW_TIMEOUT within single budget
  let realClock = 100_000
  pool.clock = () => realClock
  const lease2 = await pool.acquireSlot({ skipPace: true })
  const t0 = Date.now()
  const hangPromise = pool.runPrompt("HANG", { model: "gemini-4-carbon", mode: "task", effort: "default", timeoutSec: 5 })
  await new Promise((r) => setTimeout(r, 20))
  realClock = 104_920 // Only 80ms left!
  await lease2.release()
  await assert.rejects(hangPromise, { tag: "GW_TIMEOUT" })
  const elapsed = Date.now() - t0
  assert.ok(elapsed < 1000, `expected prompt abort within remaining 80ms budget, took ${elapsed}ms`)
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

test("R2-P1-01: TaskDedup and CooperativeSlotPool.runPrompt coalesce distinct nonce-framed prompts via explicit dedupKey", async () => {
  const runtimeDir = path.join(tmpRoot, "task-dedup-logical-key")
  fs.mkdirSync(runtimeDir, { recursive: true })

  let fakeNow = 20_000
  let workerCalls = 0
  let releaseWorker = null
  const seenPrompts = []

  const pool = new CooperativeSlotPool({
    slots: 2,
    runtimeDir,
    loginLeasePath: path.join(runtimeDir, "no-lease"),
    paceSec: 0,
    pollMs: 10,
    clock: () => fakeNow,
    taskDedupWindowSec: 30,
    workerExecutor: async (req) => {
      workerCalls += 1
      seenPrompts.push(req.prompt)
      if (workerCalls === 1) {
        await new Promise((resolve) => {
          releaseWorker = resolve
        })
      }
      return {
        status: "SUCCESS",
        model: req.model,
        effort: req.effort,
        response: `exec#${workerCalls}`,
        usage: null,
      }
    },
  })

  // Concurrent calls with DIFFERENT random nonce prompts but IDENTICAL dedupKey -> 1 execution
  const p1 = pool.runPrompt("<<<GW_MSG_1111111111111111 role=user>>>\nhi\n<<<GW_END_1111111111111111>>>", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    dedupKey: "canonical-key-alpha",
  })
  const p2 = pool.runPrompt("<<<GW_MSG_2222222222222222 role=user>>>\nhi\n<<<GW_END_2222222222222222>>>", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    dedupKey: "canonical-key-alpha",
  })
  while (!releaseWorker) await new Promise((r) => setTimeout(r, 5))
  releaseWorker()
  const [r1, r2] = await Promise.all([p1, p2])
  assert.equal(workerCalls, 1)
  assert.equal(r1.text, "exec#1")
  assert.equal(r2.text, "exec#1")
  assert.ok(seenPrompts[0].includes("1111111111111111"))

  // Immediate retry with a THIRD nonce and same dedupKey -> cache hit, still 1 execution
  const r3 = await pool.runPrompt("<<<GW_MSG_3333333333333333 role=user>>>\nhi\n<<<GW_END_3333333333333333>>>", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    dedupKey: "canonical-key-alpha",
  })
  assert.equal(workerCalls, 1)
  assert.equal(r3.text, "exec#1")

  // Different dedupKey -> fresh execution
  const r4 = await pool.runPrompt("<<<GW_MSG_4444444444444444 role=user>>>\nhi2\n<<<GW_END_4444444444444444>>>", {
    model: "gemini-4-carbon",
    mode: "task",
    effort: "default",
    timeoutSec: 5,
    dedupKey: "canonical-key-beta",
  })
  assert.equal(workerCalls, 2)
  assert.equal(r4.text, "exec#2")
})
