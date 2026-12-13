import test from "node:test"
import assert from "node:assert/strict"
import { PassThrough } from "node:stream"
import { runInNewContext } from "node:vm"
import {
  JSON_OBJECT_SENTINEL,
  UI_LIMIT,
  WorkerError,
  closeTarget,
  contextParts,
  executeRequest,
  isValidJsonObjectText,
  resolveCdpEndpoints,
  runRequest,
  runWorker,
  validateRequest,
  windowTargetParams,
} from "../lib/worker.mjs"
import { pageOperation, readMenuOption, renderMarkdown } from "../lib/page.mjs"
import { DEFAULT_SELECTORS, mergeSelectors } from "../lib/selectors.mjs"

const baseChatReq = {
  prompt: "hello",
  model: "gemini-4-carbon",
  effort: "high",
  timeout_sec: 5,
}

const baseTaskReq = {
  prompt: "hello task",
  model: "gemini-4-neon",
  effort: "default",
  mode: "task",
  timeout_sec: 10,
}

function makeFixture(signal, opts = {}) {
  const {
    reply = "Result",
    mode = "chat",
    queryMatches = true,
    postedPath = "/app",
    failOn = null,
    temporaryError = false,
    closeFails = false,
  } = opts
  const modelRows = ["gemini-4-carbon", "gemini-4-neon", "gemini-4-hydrogen", "auto"]
  const effortRows = ["low", "medium", "high"]
  const calls = []
  let model = "gemini-4-hydrogen"
  let effort = "low"
  let menu = false
  let submenu = false
  let responses = 0
  let path = "/app"
  let body = reply
  const tab = {
    async call(operation, args) {
      signal.throwIfAborted()
      calls.push(operation)
      if (failOn === operation) throw new WorkerError("web_generation")
      switch (operation) {
        case "ready":
          return { ready: true, responses, queries: responses }
        case "temporary":
          if (temporaryError) throw new WorkerError("temporary_unavailable")
          return { active: true }
        case "task":
          return { active: true }
        case "open-menu":
          menu = true
          return { clicked: true }
        case "menu":
          return {
            models: menu ? modelRows.map((v) => [v, v === model]) : [],
            efforts: submenu ? effortRows.map((v) => [v, v === effort]) : [],
          }
        case "model":
          model = args.value
          menu = false
          return { clicked: true }
        case "effort-menu":
          submenu = true
          return { clicked: true }
        case "effort":
          effort = args.value
          return { clicked: true }
        case "fill":
          return {}
        case "send":
          assert.equal(menu, false)
          assert.equal(submenu, false)
          responses += 1
          path = postedPath
          body = typeof reply === "function" ? reply(args.text) : reply
          return { submitted: true }
        case "state":
          return {
            path,
            task: mode === "task",
            responses,
            queries: responses,
            body,
            complete: true,
            generating: false,
            queryMatches,
            temporary: mode !== "task",
          }
        default:
          assert.fail(`unexpected op ${operation}`)
      }
    },
    async escape() {
      calls.push("escape")
      menu = false
      submenu = false
    },
    async clearDraft() {
      calls.push("clear-draft")
    },
    async close() {
      calls.push("close")
      if (closeFails) throw new WorkerError("cleanup_failed")
    },
  }
  return { calls, tab }
}

test("resolveCdpEndpoints parameterizes cdpUrl and cdpPort cleanly", () => {
  assert.deepEqual(resolveCdpEndpoints({ cdpUrl: "http://127.0.0.1:29333/" }), {
    httpBase: "http://127.0.0.1:29333",
    wsBase: "ws://127.0.0.1:29333",
    host: "127.0.0.1:29333",
  })
  assert.deepEqual(resolveCdpEndpoints({ cdpPort: 29444 }), {
    httpBase: "http://127.0.0.1:29444",
    wsBase: "ws://127.0.0.1:29444",
    host: "127.0.0.1:29444",
  })
  assert.throws(() => resolveCdpEndpoints({ cdpUrl: "ftp://127.0.0.1:29229" }), /invalid_request/)
})

test("windowTargetParams accepts slots 1..12 and rejects invalid slots", () => {
  for (let s = 1; s <= 12; s++) {
    const p = windowTargetParams("about:blank#gw-mcp-test", String(s))
    assert.equal(p.url, "about:blank#gw-mcp-test")
    assert.equal(p.newWindow, true)
    assert.equal(typeof p.left, "number")
    assert.equal(typeof p.top, "number")
  }
  for (const bad of ["0", "13", "-1", "abc", ""]) {
    assert.throws(() => windowTargetParams("about:blank#gw-mcp-test", bad), /invalid_request/)
  }
})

test("validateRequest enforces strict bounds and optional expect_json_object", () => {
  assert.deepEqual(validateRequest(baseChatReq), baseChatReq)
  assert.deepEqual(validateRequest(baseTaskReq), baseTaskReq)
  assert.deepEqual(validateRequest({ ...baseChatReq, expect_json_object: true }), {
    ...baseChatReq,
    expect_json_object: true,
  })
  for (const invalid of [
    null,
    [],
    { ...baseChatReq, model: "gpt-5" },
    { ...baseChatReq, effort: "default" },
    { ...baseTaskReq, effort: "high" },
    { ...baseChatReq, timeout_sec: 0 },
    { ...baseChatReq, timeout_sec: 7201 },
    { ...baseChatReq, expect_json_object: "yes" },
    { ...baseChatReq, prompt: "   " },
    { ...baseChatReq, extra: 1 },
  ]) {
    assert.throws(() => validateRequest(invalid), /invalid_request/)
  }
})

test("contextParts 24k UUID-ack chunking preserves exact text and UTF-16 surrogates across shifts", () => {
  assert.deepEqual(contextParts("short", "tok"), [{ text: "short" }])
  const divider = "\n---PAYLOAD---\n"
  for (const shift of [0, 1, 7, 137, 237, 400, 1024]) {
    const prompt = "a".repeat(UI_LIMIT - shift) + "🧪".repeat(14000) + "\n  tail\n"
    const parts = contextParts(prompt, "tok-xyz")
    assert.ok(parts.length > 1)
    const reconstructed = parts.map(({ text }) => text.slice(text.indexOf(divider) + divider.length)).join("")
    assert.equal(reconstructed, prompt)
    assert.ok(parts.every(({ text }) => text.length <= UI_LIMIT))
    assert.ok(parts.every(({ text }) => !/[\uD800-\uDBFF]$/.test(text)))
    assert.ok(parts.slice(0, -1).every(({ text, acknowledgement }) => Boolean(acknowledgement) && text.includes(acknowledgement)))
    assert.equal(parts.at(-1).acknowledgement, undefined)
  }
})

test("pageOperation + readMenuOption + renderMarkdown serialize cleanly into isolated VM with externalized selectors", () => {
  const selectors = mergeSelectors()
  assert.deepEqual(readMenuOption("高\n超级详尽", selectors), { group: "effort", value: "high" })
  assert.deepEqual(readMenuOption("深入的分析\n4 Neon", selectors), { group: "model", value: "gemini-4-neon" })
  assert.deepEqual(readMenuOption("自动\n智能切换", selectors), { group: "model", value: "auto" })

  // Verify zero outer closure references by evaluating stringified functions inside an empty VM context.
  const expr = `(${pageOperation})((${readMenuOption}),(${renderMarkdown}),${JSON.stringify({
    operation: "ready",
    args: {},
    token: "abc",
    selectors,
  })})`
  const resultBlank = runInNewContext(expr, {
    location: { href: "about:blank#gw-mcp-abc", origin: "null", pathname: "blank", search: "", hash: "#gw-mcp-abc" },
    document: {},
  })
  assert.deepEqual({ ...resultBlank }, { ready: false })

  const resultAuth = runInNewContext(expr, {
    location: { href: "https://accounts.google.com/v3/signin", origin: "https://accounts.google.com", pathname: "/v3/signin", search: "", hash: "" },
    document: {},
  })
  assert.deepEqual({ ...resultAuth }, { error: "not_authenticated" })

  const resultSorry = runInNewContext(expr, {
    location: { href: "https://www.google.com/sorry/index", origin: "https://www.google.com", pathname: "/sorry/index", search: "", hash: "" },
    document: {},
  })
  assert.deepEqual({ ...resultSorry }, { error: "web_limit" })
})

test("executeRequest retries transient chat errors up to 5x and NEVER retries task mode", async () => {
  let chatAttempts = 0
  const chatOut = await executeRequest(baseChatReq, null, {
    backoffMs: 0,
    perform: async () => {
      chatAttempts += 1
      if (chatAttempts <= 5) throw new WorkerError("web_generation")
      return { status: "SUCCESS", model: baseChatReq.model, effort: baseChatReq.effort, response: "recovered", usage: null }
    },
  })
  assert.equal(chatAttempts, 6)
  assert.equal(chatOut.response, "recovered")
  assert.equal(chatOut.usage, null)

  let taskAttempts = 0
  await assert.rejects(
    executeRequest(baseTaskReq, null, {
      backoffMs: 0,
      perform: async () => {
        taskAttempts += 1
        throw new WorkerError("web_generation")
      },
    }),
    /web_generation/,
  )
  assert.equal(taskAttempts, 1)
})

test("explicit expectJsonObject option validates JSON object and retries malformed output in chat mode", async () => {
  assert.equal(isValidJsonObjectText('{"ok": true}'), true)
  assert.equal(isValidJsonObjectText('```json\n{"a": 1}\n```'), true)
  assert.equal(isValidJsonObjectText("[1,2,3]"), false)
  assert.equal(isValidJsonObjectText("not json"), false)

  let attempts = 0
  const res = await executeRequest(baseChatReq, null, {
    expectJsonObject: true,
    backoffMs: 0,
    perform: async () => {
      attempts += 1
      return {
        status: "SUCCESS",
        model: baseChatReq.model,
        effort: baseChatReq.effort,
        response: attempts < 3 ? "Here is your answer: not valid json" : '```json\n{"ok":true}\n```',
        usage: null,
      }
    },
  })
  assert.equal(attempts, 3)
  assert.equal(res.response, '```json\n{"ok":true}\n```')
  assert.equal(res.usage, null)

  // Task mode with expectJsonObject fails immediately as response_incomplete without retry.
  let taskAttempts = 0
  await assert.rejects(
    executeRequest({ ...baseTaskReq, expect_json_object: true }, null, {
      backoffMs: 0,
      perform: async () => {
        taskAttempts += 1
        return { status: "SUCCESS", model: baseTaskReq.model, effort: "default", response: "plain text", usage: null }
      },
    }),
    /response_incomplete/,
  )
  assert.equal(taskAttempts, 1)

  // Legacy suffix sentinel still triggers JSON validation.
  let legacyAttempts = 0
  const legacyRes = await executeRequest(
    { ...baseChatReq, prompt: `Give JSON. ${JSON_OBJECT_SENTINEL}` },
    null,
    {
      backoffMs: 0,
      perform: async () => {
        legacyAttempts += 1
        return {
          status: "SUCCESS",
          model: baseChatReq.model,
          effort: baseChatReq.effort,
          response: legacyAttempts === 1 ? "broken" : '{"legacy":true}',
          usage: null,
        }
      },
    },
  )
  assert.equal(legacyAttempts, 2)
  assert.equal(legacyRes.response, '{"legacy":true}')

  // P2-1: Explicit expect_json_object: false suppresses legacy JSON_OBJECT_SENTINEL check.
  let optOutAttempts = 0
  const optOutRes = await executeRequest(
    { ...baseChatReq, prompt: `Discuss: ${JSON_OBJECT_SENTINEL}`, expect_json_object: false },
    null,
    {
      backoffMs: 0,
      perform: async () => {
        optOutAttempts += 1
        return {
          status: "SUCCESS",
          model: baseChatReq.model,
          effort: baseChatReq.effort,
          response: "Not JSON at all — allowed because expect_json_object: false",
          usage: null,
        }
      },
    },
  )
  assert.equal(optOutAttempts, 1)
  assert.equal(optOutRes.response, "Not JSON at all — allowed because expect_json_object: false")
})

test("abort during active send clears draft and verifies tab close", async () => {
  const ac = new AbortController()
  const { calls, tab } = makeFixture(ac.signal)
  const origCall = tab.call.bind(tab)
  tab.call = async (op, args) => {
    if (op === "send") {
      ac.abort(new WorkerError("cancelled"))
      ac.signal.throwIfAborted()
    }
    return origCall(op, args)
  }
  await assert.rejects(runRequest(baseChatReq, ac.signal, { open: async () => tab, pauseMs: 0 }), /cancelled/)
  assert.ok(calls.includes("clear-draft"))
  assert.equal(calls.at(-1), "close")
})

test("closeTarget polls /json/close and /json/list until verified disappearance", async () => {
  const seen = []
  let listCalls = 0
  const fetcher = async (pathname) => {
    seen.push(pathname)
    if (pathname.startsWith("/json/close/")) return new Response("Target is closing", { status: 200 })
    listCalls += 1
    const targets = listCalls < 2 ? [{ id: "T1" }, { id: "OTHER" }] : [{ id: "OTHER" }]
    return new Response(JSON.stringify(targets), { status: 200 })
  }
  await closeTarget("T1", fetcher, 2000)
  assert.ok(seen.includes("/json/close/T1"))
  assert.ok(seen.includes("/json/list"))
  assert.equal(listCalls, 2)

  // Persisting target fails with cleanup_failed when timeout expires.
  await assert.rejects(
    closeTarget(
      "STUCK",
      async (pathname) =>
        pathname === "/json/list" ? new Response(JSON.stringify([{ id: "STUCK" }])) : new Response("ok"),
      120,
    ),
    /cleanup_failed/,
  )
})

test("runWorker preserves one-shot stdin/stdout envelope with honest usage: null", async () => {
  const stdin = new PassThrough()
  const out = []
  const err = []
  const io = { stdin, stdout: { write: (s) => out.push(s) }, stderr: { write: (s) => err.push(s) } }
  const p = runWorker(io, async (req) => ({
    status: "SUCCESS",
    model: req.model,
    effort: req.effort,
    response: "ok-worker",
    usage: null,
  }))
  stdin.write(`${JSON.stringify(baseChatReq)}\n`)
  assert.equal(await p, 0)
  assert.deepEqual(err, [])
  assert.deepEqual(JSON.parse(out[0]), {
    status: "SUCCESS",
    model: "gemini-4-carbon",
    effort: "high",
    response: "ok-worker",
    usage: null,
  })
})
