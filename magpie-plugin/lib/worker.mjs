import { randomUUID } from "node:crypto"
import { pathToFileURL } from "node:url"
import { setTimeout as sleep } from "node:timers/promises"
import {
  BASE_MODEL_IDS,
  DEFAULT_CDP_PORT,
  EFFORT_LEVELS,
  GEMINI_APP_URL,
  MAX_PROMPT_BYTES,
  MAX_TIMEOUT_SEC,
  workerErrorTag,
} from "./constants.mjs"
import { pageOperation, readMenuOption, renderMarkdown } from "./page.mjs"
import { mergeSelectors } from "./selectors.mjs"

export { MAX_PROMPT_BYTES }
export const MAX_RESPONSE_BYTES = 2 ** 19
export const MAX_FRAME_BYTES = 6 * MAX_PROMPT_BYTES + 1024
export const UI_LIMIT = 24000
export const STARTUP_TIMEOUT_MS = 60000
export const TEMPORARY_SETTLE_MS = 12000
export const CLOSE_TIMEOUT_MS = 12000
export const MAX_RETRIES = 5
export const IDLE_MS = 45000
export const JSON_OBJECT_SENTINEL = "Return exactly one JSON object in a single json code block."

const TARGET_ID = /^[A-Za-z0-9_-]{1,128}$/u
const ALLOWED_REQUEST_KEYS = new Set(["prompt", "model", "effort", "timeout_sec", "mode", "expect_json_object"])
export const RETRYABLE_LABELS = new Set([
  "web_generation",
  "web_network",
  "web_banner",
  "web_error",
  "web_idle",
  "browser_unavailable",
])
export const WORKER_LABELS = new Set([
  ...RETRYABLE_LABELS,
  "invalid_request",
  "unsafe_page",
  "not_authenticated",
  "fresh_chat_required",
  "selection_unavailable",
  "selection_mismatch",
  "unsafe_ui",
  "prompt_mismatch",
  "web_limit",
  "web_blocked",
  "web_refusal",
  "response_incomplete",
  "fragment_unacknowledged",
  "timeout",
  "cancelled",
  "cleanup_failed",
  "internal_error",
  "temporary_unavailable",
  "task_unavailable",
  "task_incomplete",
  "task_permission",
])

export class WorkerError extends Error {
  constructor(label) {
    super(label)
    this.name = "WorkerError"
    this.label = label
    this.tag = workerErrorTag(label)
    this.code = this.tag
  }
}

function fail(label) {
  throw new WorkerError(label)
}

export function resolveCdpEndpoints({ cdpUrl = null, cdpPort = null } = {}) {
  const raw =
    String(cdpUrl || "").trim() ||
    String(process.env.GWM_CDP_URL || "").trim() ||
    `http://127.0.0.1:${Number(cdpPort || process.env.GWM_CDP_PORT) || DEFAULT_CDP_PORT}`
  let parsed
  try {
    parsed = new URL(raw.includes("://") ? raw : `http://${raw}`)
  } catch {
    fail("invalid_request")
  }
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") fail("invalid_request")
  const httpBase = `${parsed.protocol}//${parsed.host}`
  const wsProto = parsed.protocol === "https:" ? "wss:" : "ws:"
  const wsBase = `${wsProto}//${parsed.host}`
  return { httpBase, wsBase, host: parsed.host }
}

export function validateRequest(value) {
  if (!value || typeof value !== "object" || Array.isArray(value)) fail("invalid_request")
  for (const key of Object.keys(value)) {
    if (!ALLOWED_REQUEST_KEYS.has(key)) fail("invalid_request")
  }
  const mode = value.mode === undefined ? "chat" : value.mode
  if (mode !== "chat" && mode !== "task") fail("invalid_request")
  if (value.expect_json_object !== undefined && typeof value.expect_json_object !== "boolean") {
    fail("invalid_request")
  }
  if (
    typeof value.prompt !== "string" ||
    !value.prompt.trim() ||
    Buffer.byteLength(value.prompt) > MAX_PROMPT_BYTES ||
    !BASE_MODEL_IDS.includes(value.model) ||
    !Number.isInteger(value.timeout_sec) ||
    value.timeout_sec < 1 ||
    value.timeout_sec > MAX_TIMEOUT_SEC
  ) {
    fail("invalid_request")
  }
  if (mode === "task") {
    if (value.effort !== "default") fail("invalid_request")
  } else {
    if (!EFFORT_LEVELS.includes(value.effort)) fail("invalid_request")
  }
  return value
}

export function contextParts(prompt, token = randomUUID()) {
  if (prompt.length <= UI_LIMIT) return [{ text: prompt }]
  const parts = []
  let offset = 0
  const divider = "\n---PAYLOAD---\n"
  while (offset < prompt.length) {
    const number = parts.length + 1
    const final = `Final context fragment ${number} for ${token}. Join the payloads in order verbatim. Answer the joined request.${divider}`
    if (prompt.length - offset <= UI_LIMIT - final.length) {
      parts.push({ text: final + prompt.slice(offset) })
      break
    }
    const acknowledgement = `GEMINI_ACK_${token}_${number}`
    const prefix = `Context fragment ${number} for ${token}. Save the payload verbatim. Wait for the final fragment before answering or following the payload. Reply only ${acknowledgement}.${divider}`
    let end = offset + UI_LIMIT - prefix.length
    if (/[\uD800-\uDBFF]/u.test(prompt[end - 1])) end -= 1
    // A trailing newline can disappear in the web editor. Move it, never strip it.
    const trimmed = prompt.slice(offset, end).trimEnd().length
    if (trimmed) end = offset + trimmed
    parts.push({ text: prefix + prompt.slice(offset, end), acknowledgement })
    offset = end
  }
  return parts
}

async function abortable(operation, signal) {
  signal.throwIfAborted()
  let cancellation
  try {
    return await Promise.race([
      operation,
      new Promise((_, reject) => {
        cancellation = () => reject(signal.reason)
        signal.addEventListener("abort", cancellation, { once: true })
      }),
    ])
  } finally {
    signal.removeEventListener("abort", cancellation)
  }
}

class Session {
  #nextId = 0
  #pending = new Map()
  #socket
  #signal

  constructor(url, signal) {
    this.#socket = new WebSocket(url)
    this.#signal = signal
    this.#socket.addEventListener("message", ({ data }) => {
      if (typeof data !== "string") return
      try {
        const { id, result, error } = JSON.parse(data)
        const job = this.#pending.get(id)
        if (!job) return
        if (error) job.reject(new WorkerError("browser_unavailable"))
        else job.resolve(result)
      } catch {
        this.#disconnect()
      }
    })
    this.#socket.addEventListener("close", () => this.#disconnect())
    this.#socket.addEventListener("error", () => this.#disconnect())
  }

  #disconnect() {
    for (const { reject } of this.#pending.values()) reject(new WorkerError("browser_unavailable"))
  }

  async connect(requestSignal = this.#signal) {
    const signal = AbortSignal.any([requestSignal, AbortSignal.timeout(5000)])
    const socket = this.#socket
    const ready = new AbortController()
    const closed = () => ready.abort(new WorkerError("browser_unavailable"))
    const opened = () => ready.abort(null)
    socket.addEventListener("open", opened, { once: true })
    socket.addEventListener("close", closed, { once: true })
    socket.addEventListener("error", closed, { once: true })
    try {
      await abortable(
        new Promise((resolve, reject) => {
          ready.signal.addEventListener(
            "abort",
            () => {
              if (ready.signal.reason) reject(ready.signal.reason)
              else resolve()
            },
            { once: true },
          )
        }),
        signal,
      )
    } finally {
      socket.removeEventListener("open", opened)
      socket.removeEventListener("close", closed)
      socket.removeEventListener("error", closed)
    }
  }

  async send(method, params = {}, requestSignal = this.#signal, timeoutMs = 5000) {
    requestSignal.throwIfAborted()
    const id = ++this.#nextId
    const signal = AbortSignal.any([requestSignal, AbortSignal.timeout(timeoutMs)])
    try {
      return await abortable(
        new Promise((resolve, reject) => {
          this.#pending.set(id, { resolve, reject })
          this.#socket.send(JSON.stringify({ id, method, params }))
        }),
        signal,
      )
    } catch {
      requestSignal.throwIfAborted()
      fail("browser_unavailable")
    } finally {
      this.#pending.delete(id)
    }
  }

  close() {
    try {
      this.#socket.close()
    } catch {}
  }
}

function makeChromeFetch(httpBase, fetchImpl = globalThis.fetch) {
  return async function chromeFetch(pathname, method = "GET", signal = AbortSignal.timeout(3000)) {
    return fetchImpl(httpBase + pathname, { method, signal, redirect: "error" })
  }
}

async function listTargets(request, signal) {
  const response = await request("/json/list", "GET", signal)
  if (!response.ok) fail("cleanup_failed")
  const targets = await response.json()
  if (!Array.isArray(targets) || targets.some((target) => typeof target?.id !== "string" || !TARGET_ID.test(target.id))) {
    fail("cleanup_failed")
  }
  return targets
}

export async function closeTarget(id, request, timeoutMs = CLOSE_TIMEOUT_MS) {
  const fetcher = request || makeChromeFetch(resolveCdpEndpoints().httpBase)
  const deadline = performance.now() + timeoutMs
  const budget = AbortSignal.timeout(timeoutMs)

  async function attempt(ms, operation) {
    budget.throwIfAborted()
    const remaining = Math.max(1, deadline - performance.now())
    const controller = new AbortController()
    const timer = setTimeout(() => controller.abort(), Math.min(ms, remaining))
    try {
      return await abortable(operation(controller.signal), controller.signal)
    } catch {
      return null
    } finally {
      clearTimeout(timer)
    }
  }

  try {
    let nextClose = 0
    let pauseMs = 80
    while (performance.now() < deadline) {
      if (performance.now() >= nextClose) {
        await attempt(1200, (signal) => fetcher(`/json/close/${id}`, "GET", signal))
        nextClose = performance.now() + Math.max(400, pauseMs * 2)
      }
      const targets = await attempt(3000, (signal) => listTargets(fetcher, signal))
      if (budget.aborted || performance.now() >= deadline) break
      if (targets?.every((target) => target.id !== id)) return
      await sleep(pauseMs, undefined, { signal: budget })
      pauseMs = Math.min(pauseMs * 2, 500)
    }
  } catch {
    // Only a verified disappearance from /json/list is success.
  }
  fail("cleanup_failed")
}

export function windowTargetParams(marker, slot = process.env.GW_SLOT ?? process.env.GWM_SLOT ?? "1") {
  const slotStr = String(slot)
  if (!/^(?:[1-9]|1[0-2])$/u.test(slotStr)) fail("invalid_request")
  const offset = [0, 4, 1, 2, 3, 5, 6, 7, 8, 9, 10, 11][Number(slotStr) - 1]
  return {
    url: marker,
    newWindow: true,
    background: false,
    width: 1110,
    height: 780,
    left: offset * 40,
    top: offset * 15,
  }
}

export function pageTimeout(operation, effort) {
  if (operation === "ready") return STARTUP_TIMEOUT_MS
  return effort === "default" && ["fill", "send", "state"].includes(operation) ? 30000 : 5000
}

export async function openTab(signal, startupSignal, options = {}) {
  startupSignal.throwIfAborted()
  const { httpBase, wsBase } = resolveCdpEndpoints(options)
  const geminiUrl = options.geminiUrl || GEMINI_APP_URL
  const slot = options.slot ?? process.env.GW_SLOT ?? process.env.GWM_SLOT ?? "1"
  const selectors = mergeSelectors(options.selectors)
  const closeTimeoutMs = options.closeTimeoutMs ?? CLOSE_TIMEOUT_MS
  const chromeFetch = makeChromeFetch(httpBase, options.fetchImpl)

  const token = randomUUID()
  const marker = `about:blank#gw-mcp-${token}`
  const windowParams = windowTargetParams(marker, slot)
  let id
  let allocationStarted = false
  let session

  function isOwnTarget(target) {
    return target?.type === "page" && target.url === marker && TARGET_ID.test(target.id ?? "")
  }

  async function close() {
    session?.close()
    try {
      if (!id) {
        const targets = await listTargets(chromeFetch)
        const matches = targets.filter(isOwnTarget)
        if (matches.length !== 1) {
          if (matches.length === 0) return
          fail("cleanup_failed")
        }
        id = matches[0].id
      }
      await closeTarget(id, chromeFetch, closeTimeoutMs)
    } catch {
      fail("cleanup_failed")
    }
  }

  try {
    const response = await chromeFetch(
      "/json/version",
      "GET",
      AbortSignal.any([startupSignal, AbortSignal.timeout(3000)]),
    )
    if (!response.ok) fail("browser_unavailable")
    const version = await response.json()
    const socket = version?.webSocketDebuggerUrl
    const browserPrefix = `${wsBase}/devtools/browser/`
    if (
      typeof socket !== "string" ||
      !socket.startsWith(browserPrefix) ||
      !TARGET_ID.test(socket.slice(browserPrefix.length))
    ) {
      fail("browser_unavailable")
    }
    const browser = new Session(socket, startupSignal)
    try {
      await browser.connect()
      startupSignal.throwIfAborted()
      allocationStarted = true
      const created = await browser.send("Target.createTarget", windowParams, AbortSignal.timeout(4000))
      const targetId = created?.targetId
      if (typeof targetId !== "string" || !TARGET_ID.test(targetId)) fail("browser_unavailable")
      await until(
        async () => (await browser.send("Target.getTargetInfo", { targetId })).targetInfo,
        (target) => target?.targetId === targetId && target.type === "page" && target.url === marker,
        { signal: startupSignal, pauseMs: 100 },
        "browser_unavailable",
        2500,
      )
      id = targetId
    } finally {
      browser.close()
    }
    startupSignal.throwIfAborted()
    session = new Session(`${wsBase}/devtools/page/${id}`, signal)
    await session.connect(startupSignal)
    const navigation = await session.send("Page.navigate", { url: geminiUrl }, startupSignal, STARTUP_TIMEOUT_MS)
    if (navigation?.errorText) fail("browser_unavailable")
  } catch (error) {
    if (allocationStarted) await close()
    if (startupSignal.aborted) throw startupSignal.reason
    if (error instanceof WorkerError) throw error
    fail("browser_unavailable")
  }

  async function call(operation, args = {}, operationSignal = signal) {
    const payload = JSON.stringify({ operation, args, token, selectors })
    const expression = `(${pageOperation})((${readMenuOption}),(${renderMarkdown}),${payload})`
    const timeoutMs = pageTimeout(operation, args.effort)
    const result = await session.send(
      "Runtime.evaluate",
      { expression, returnByValue: true },
      operationSignal,
      timeoutMs,
    )
    const value = result?.result?.value
    if (result?.exceptionDetails || !value || typeof value !== "object") fail("browser_unavailable")
    if (value.error) fail(WORKER_LABELS.has(value.error) ? value.error : "internal_error")
    return value
  }

  return {
    call,
    async clearDraft() {
      const result = await call("clear-draft", {}, AbortSignal.timeout(1500))
      if (result.cleared) await sleep(400)
    },
    async escape() {
      for (const type of ["keyDown", "keyUp"]) {
        await session.send("Input.dispatchKeyEvent", {
          type,
          key: "Escape",
          code: "Escape",
          windowsVirtualKeyCode: 27,
        })
      }
    },
    close,
  }
}

async function until(read, ready, { signal, pauseMs }, label, limitMs = Infinity) {
  const end = performance.now() + limitMs
  for (;;) {
    signal.throwIfAborted()
    const value = await read()
    if (ready(value)) return value
    if (performance.now() >= end) fail(label)
    await sleep(pauseMs, undefined, { signal })
  }
}

function checked(rows, requested) {
  if (!rows.some(([value]) => value === requested) || new Set(rows.map(([value]) => value)).size !== rows.length) {
    return undefined
  }
  const selected = rows.filter(([, marked]) => marked)
  return selected.length === 1 ? selected[0][0] : undefined
}

async function select(tab, request, options, mayChange) {
  const waitMenu = (predicate) => until(() => tab.call("menu"), predicate, options, "selection_unavailable", 4000)
  const click = (operation, args) =>
    until(() => tab.call(operation, args), (value) => value.clicked === true, options, "selection_unavailable", 4000)

  async function waitChecked(group, requested) {
    const menu = await waitMenu((view) => checked(view[group], requested) !== undefined)
    return checked(menu[group], requested)
  }
  async function readModel() {
    await click("open-menu")
    return waitChecked("models", request.model)
  }
  async function readEffort() {
    await click("effort-menu")
    return waitChecked("efforts", request.effort)
  }
  async function closeMenus() {
    await tab.escape()
    await waitMenu((menu) => !menu.models.length && !menu.efforts.length)
  }

  let model = await readModel()
  if (model !== request.model && mayChange) {
    await click("model", { value: request.model })
    await waitMenu((menu) => !menu.models.length)
    model = await readModel()
  }
  if (model !== request.model) fail("selection_mismatch")
  if (request.mode === "task") {
    await closeMenus()
    return { model, effort: "default" }
  }
  let effort = await readEffort()
  if (effort !== request.effort && mayChange) {
    await click("effort", { value: request.effort })
    await closeMenus()
    model = await readModel()
    effort = await readEffort()
  }
  if (model !== request.model || effort !== request.effort) fail("selection_mismatch")
  if ((await waitChecked("models", request.model)) !== model) fail("selection_mismatch")
  await closeMenus()
  return { model, effort }
}

async function selectBeforeFirstSend(tab, request, options) {
  try {
    return await select(tab, request, options, true)
  } catch (error) {
    if (!(error instanceof WorkerError && error.message === "selection_unavailable")) throw error
    await tab.escape()
    await until(
      () => tab.call("menu"),
      (menu) => !menu.models.length && !menu.efforts.length,
      options,
      "selection_unavailable",
      4000,
    )
    return select(tab, request, options, true)
  }
}

export function isValidJsonObjectText(rawText) {
  const body = String(rawText || "").trim()
  const fence = /^```json[ \t]*\r?\n([\s\S]*)\r?\n[ \t]*```$/i.exec(body)
  try {
    const parsed = JSON.parse(fence ? fence[1] : body)
    return Boolean(parsed && typeof parsed === "object" && !Array.isArray(parsed))
  } catch {
    return false
  }
}

export async function runRequest(
  request,
  signal,
  {
    open = openTab,
    pauseMs = 350,
    clock = () => performance.now(),
    cdpUrl = null,
    cdpPort = null,
    geminiUrl = GEMINI_APP_URL,
    slot = null,
    selectors = null,
    startupTimeoutMs = STARTUP_TIMEOUT_MS,
    closeTimeoutMs = CLOSE_TIMEOUT_MS,
    fetchImpl = globalThis.fetch,
  } = {},
) {
  const task = request.mode === "task"
  if (task && request.effort !== "default") fail("selection_unavailable")
  const startup = new AbortController()
  const startupTimer = setTimeout(() => startup.abort(new WorkerError("web_idle")), startupTimeoutMs)
  const startupSignal = AbortSignal.any([signal, startup.signal])
  const options = { signal, pauseMs }
  let tab
  let pendingDraft = false
  let primaryError
  try {
    tab = await open(signal, startupSignal, {
      cdpUrl,
      cdpPort,
      geminiUrl,
      slot,
      selectors,
      closeTimeoutMs,
      fetchImpl,
    })
    let loginChecks = 0
    const initial = await until(
      () => tab.call("ready", {}, startupSignal),
      (page) => {
        loginChecks = page.login ? loginChecks + 1 : 0
        if (loginChecks >= 4) fail("not_authenticated")
        return page.ready
      },
      { signal: startupSignal, pauseMs },
      "fresh_chat_required",
    ).catch((error) => {
      if (error?.code === "ABORT_ERR" && startupSignal.aborted) throw startupSignal.reason
      throw error
    })
    startupSignal.throwIfAborted()
    clearTimeout(startupTimer)
    if (initial.responses !== 0 || initial.queries !== 0) fail("fresh_chat_required")
    await until(
      () => tab.call(task ? "task" : "temporary"),
      (state) => state.active === true,
      options,
      task ? "task_unavailable" : "temporary_unavailable",
      TEMPORARY_SETTLE_MS,
    )
    const parts = task ? [{ text: request.prompt }] : contextParts(request.prompt)
    for (const [turn, part] of parts.entries()) {
      const selection =
        turn === 0 ? await selectBeforeFirstSend(tab, request, options) : await select(tab, request, options, false)
      const expected = { ...selection, turn, text: part.text }
      pendingDraft = true
      await tab.call("fill", expected)
      await until(
        () => tab.call("send", expected),
        (value) => value.submitted,
        options,
        task ? "task_incomplete" : "prompt_mismatch",
        task ? 20000 : 4000,
      )
      let lastBody
      let idleSince = clock()
      let temporaryConfirmed = turn > 0
      const headerDeadline = performance.now() + TEMPORARY_SETTLE_MS
      const final = await until(
        () => tab.call("state", { turn, ...selection }),
        (state) => {
          if ((task ? !state.task : state.path !== "/app") || state.queries > turn + 1 || state.responses > turn + 1) {
            fail("unsafe_page")
          }
          if (state.queryMatches === false) fail("prompt_mismatch")
          const queryVerified = state.queries === turn + 1 && state.queryMatches === true
          if (queryVerified) pendingDraft = false
          if (!task && state.temporary !== true) {
            if (temporaryConfirmed || performance.now() >= headerDeadline) fail("temporary_unavailable")
            return false
          }
          temporaryConfirmed = true
          if (queryVerified && state.generating) idleSince = clock()
          else if (!task && !state.complete && clock() - idleSince >= IDLE_MS) fail("web_idle")
          if (!queryVerified || state.responses !== turn + 1 || state.generating || !state.complete) {
            lastBody = undefined
            return false
          }
          if (!state.body?.trim() || Buffer.byteLength(state.body) > MAX_RESPONSE_BYTES) fail("response_incomplete")
          if (state.body === lastBody) return true
          lastBody = state.body
          return false
        },
        options,
        "response_incomplete",
      )
      if (!part.acknowledgement) {
        return {
          status: "SUCCESS",
          model: selection.model,
          effort: selection.effort,
          response: final.body,
          usage: null,
        }
      }
      if (final.body.trim() !== part.acknowledgement) fail("fragment_unacknowledged")
    }
    fail("internal_error")
  } catch (error) {
    primaryError = error
    throw error
  } finally {
    clearTimeout(startupTimer)
    if (pendingDraft) await tab?.clearDraft().catch(() => {})
    try {
      await tab?.close()
    } catch (error) {
      if (!(primaryError instanceof WorkerError && primaryError.message === "unsafe_ui")) throw error
    }
  }
}

/**
 * Execute a validated request with 5x transient chat retry and optional JSON object check.
 * Never retries `mode === "task"` to avoid spawning duplicate persistent Gemini Tasks.
 */
export async function executeRequest(
  rawRequest,
  signal = null,
  {
    perform = runRequest,
    expectJsonObject = undefined,
    maxRetries = MAX_RETRIES,
    backoffMs = 2000,
    ...runOptions
  } = {},
) {
  const request = validateRequest(rawRequest)
  const requestAbort = new AbortController()
  const abort = (label) => requestAbort.abort(new WorkerError(label))
  const relay = () => {
    const reason = signal?.reason
    if (reason instanceof WorkerError) abort(reason.label)
    else if (reason?.name === "TimeoutError" || reason?.tag === "GW_TIMEOUT") abort("timeout")
    else abort("cancelled")
  }
  if (signal?.aborted) relay()
  signal?.addEventListener("abort", relay, { once: true })
  const timer = setTimeout(() => abort("timeout"), request.timeout_sec * 1000)

  const explicitExpect =
    request.expect_json_object !== undefined ? request.expect_json_object : expectJsonObject
  const checkJson =
    explicitExpect === true ||
    (explicitExpect !== false && request.prompt.endsWith(JSON_OBJECT_SENTINEL))

  try {
    for (let retry = 0; ; retry++) {
      requestAbort.signal.throwIfAborted()
      try {
        const result = await perform(request, requestAbort.signal, runOptions)
        if (checkJson && !isValidJsonObjectText(result.response)) {
          if (request.mode === "task" || retry >= maxRetries) fail("response_incomplete")
          fail("web_generation")
        }
        return {
          status: "SUCCESS",
          model: result.model,
          effort: result.effort,
          response: result.response,
          usage: null,
        }
      } catch (error) {
        requestAbort.signal.throwIfAborted()
        if (
          request.mode === "task" ||
          !(error instanceof WorkerError) ||
          !RETRYABLE_LABELS.has(error.message) ||
          retry >= maxRetries
        ) {
          throw error
        }
        const delay = Math.min(backoffMs * 2 ** retry, 16000)
        if (delay > 0) await sleep(delay, undefined, { signal: requestAbort.signal })
      }
    }
  } catch (error) {
    if (error instanceof WorkerError) throw error
    if (requestAbort.signal.reason instanceof WorkerError) throw requestAbort.signal.reason
    throw new WorkerError("internal_error")
  } finally {
    clearTimeout(timer)
    signal?.removeEventListener("abort", relay)
  }
}

export async function runWorker({ stdin, stdout, stderr }, perform = runRequest, signal, backoffMs = 2000) {
  const requestAbort = new AbortController()
  const abort = (label) => requestAbort.abort(new WorkerError(label))
  const relay = () => abort("cancelled")
  let requestStarted = false
  let length = 0
  const chunks = []
  let onData
  let onEnd
  let onError
  try {
    if (signal?.aborted) relay()
    signal?.addEventListener("abort", relay, { once: true })
    const request = await abortable(
      new Promise((resolve, reject) => {
        onData = (chunk) => {
          const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk)
          if (requestStarted) {
            abort("invalid_request")
            return
          }
          const newline = data.indexOf(10)
          const prefix = newline < 0 ? data : data.subarray(0, newline)
          length += prefix.length
          if (length > MAX_FRAME_BYTES || (newline >= 0 && newline + 1 !== data.length)) {
            reject(new WorkerError("invalid_request"))
            return
          }
          chunks.push(prefix)
          if (newline < 0) return
          requestStarted = true
          try {
            const line = new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks, length))
            resolve(validateRequest(JSON.parse(line)))
          } catch {
            reject(new WorkerError("invalid_request"))
          }
        }
        onEnd = () => abort(requestStarted ? "cancelled" : "invalid_request")
        onError = () => abort("cancelled")
        stdin.on("data", onData)
        stdin.once("end", onEnd)
        stdin.once("error", onError)
        if (stdin.readableEnded || stdin.destroyed) onEnd()
      }),
      requestAbort.signal,
    )
    chunks.length = 0
    const result = await executeRequest(request, requestAbort.signal, { perform, backoffMs })
    requestAbort.signal.throwIfAborted()
    stdout.write(`${JSON.stringify(result)}\n`)
    return 0
  } catch (error) {
    const reason = error instanceof WorkerError ? error : requestAbort.signal.reason ?? error
    const label = reason instanceof WorkerError && WORKER_LABELS.has(reason.message) ? reason.message : "internal_error"
    stderr.write(`${label}\n`)
    return 1
  } finally {
    signal?.removeEventListener("abort", relay)
    stdin.off("data", onData)
    stdin.off("end", onEnd)
    stdin.off("error", onError)
    stdin.pause()
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const shutdown = new AbortController()
  for (const sig of ["SIGINT", "SIGTERM", "SIGHUP"]) process.on(sig, () => shutdown.abort())
  process.stdout.on("error", () => shutdown.abort())
  try {
    process.exitCode = await runWorker(process, runRequest, shutdown.signal)
  } finally {
    process.stdin.destroy()
  }
}
