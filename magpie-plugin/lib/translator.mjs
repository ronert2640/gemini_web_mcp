import crypto from "node:crypto"
import {
  DEFAULT_MODE,
  DEFAULT_MODELS,
  DEFAULT_TIMEOUT_SEC,
  MAX_PROMPT_BYTES,
  MAX_TIMEOUT_SEC,
  SSE_HEARTBEAT_MS,
  httpStatusForTag,
  makeGwmError,
  routeModel,
  workerErrorTag,
} from "./constants.mjs"
import {
  buildToolBridgeInstruction,
  extractToolCallsFromText,
  normalizeTools,
} from "./tool-bridge.mjs"

const CODEX_ENV_BLOCK_RE =
  /^\s*<(?:environment_context|permissions instructions)>[\s\S]*?<\/(?:environment_context|permissions instructions)>\s*$/
const AGY_USER_WRAPPER_RE =
  /^<USER_REQUEST>\n([\s\S]*)\n<\/USER_REQUEST>(?:\n<ADDITIONAL_METADATA>[\s\S]*?<\/ADDITIONAL_METADATA>|\n<USER_SETTINGS_CHANGE>[\s\S]*?<\/USER_SETTINGS_CHANGE>)*\s*$/

function flattenContent(content) {
  if (typeof content === "string") return content
  if (!Array.isArray(content)) return ""
  const parts = []
  for (const part of content) {
    if (!part) continue
    if (typeof part === "string") {
      parts.push(part)
    } else if (part.type === "text" || part.type === "input_text" || part.type === "output_text") {
      parts.push(String(part.text ?? ""))
    } else if (typeof part.text === "string" && !part.type) {
      parts.push(part.text)
    } else if (part.type === "tool_use") {
      const id = part.id || "call_1"
      const name = part.name || "tool"
      const args = JSON.stringify(part.input ?? {})
      parts.push(`<client_tool_call id="${id}" name="${name}">${args}</client_tool_call>`)
    } else if (part.type === "tool_result") {
      const id = part.tool_use_id || "call_1"
      const body = typeof part.content === "string" ? part.content : flattenContent(part.content)
      parts.push(`<client_tool_result id="${id}">${body}</client_tool_result>`)
    } else if (part.type === "image_url" || part.type === "image" || part.type === "input_image") {
      parts.push("[Image attachment omitted in text bridge]")
    }
  }
  return parts.join("")
}

function parseBodyExpectJson(value) {
  if (value === undefined) return undefined
  if (typeof value === "boolean") return value
  throw makeGwmError("GW_INVALID_REQUEST", "expect_json_object must be a boolean", 400)
}

export function parseExpectJsonHeader(rawHeader) {
  if (rawHeader === undefined || rawHeader === null || String(rawHeader).trim() === "") {
    return undefined
  }
  const s = String(rawHeader).trim().toLowerCase()
  if (s === "1" || s === "true") return true
  if (s === "0" || s === "false") return false
  throw makeGwmError("GW_INVALID_REQUEST", `Invalid X-GW-Expect-Json header: ${rawHeader}`, 400)
}

export function generateSafeNonce(texts) {
  for (;;) {
    const nonce = crypto.randomBytes(8).toString("hex")
    if (texts.every((t) => !String(t || "").includes(nonce))) {
      return nonce
    }
  }
}

function validateBuiltPrompt(out) {
  if (typeof out !== "string" || !out.trim()) {
    throw makeGwmError("GW_INVALID_REQUEST", "Prompt must be non-empty", 400)
  }
  if (Buffer.byteLength(out, "utf8") > MAX_PROMPT_BYTES) {
    throw makeGwmError("GW_LIMIT", `Prompt exceeded ${MAX_PROMPT_BYTES} bytes`, 413)
  }
  return out
}

/**
 * Frame conversation turns into a single prompt string:
 * - On `/raw/*`: strips harness system boilerplate, Codex synthetic environment blocks
 *   (on `/raw/v1/responses`), and AGY `<USER_REQUEST>` wrappers (on `/raw/v1beta/models/...`),
 *   passing a single user turn byte-for-byte verbatim (zero escaping, zero bloat).
 * - On standard routes: a single user turn with no system prompt and no tool bridge
 *   is also passed byte-for-byte verbatim.
 * - Multi-turn transcripts (or system + turns) use random-nonce delimiter blocks:
 *   `<<<GW_MSG_{nonce} role=...>>>\n{raw}\n<<<GW_END_{nonce}>>>`
 *   preserving prompt-injection isolation with zero JSON-escaping overhead.
 * - Validates non-empty user turn and `<= MAX_PROMPT_BYTES` before streaming or slot acquisition.
 */
export function buildPromptText(parsed, { toolBridge = false, rawMode = false } = {}) {
  const effectiveRaw = Boolean(rawMode || parsed.rawMode)
  const useTools = Boolean(!effectiveRaw && toolBridge && parsed.tools.length > 0 && parsed.toolChoice !== "none")
  const rawTurns = Array.isArray(parsed.turns) ? parsed.turns : []

  if (rawTurns.length === 0) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request must contain at least one message", 400)
  }

  let turns = rawTurns.slice()
  if (effectiveRaw && parsed.protocol === "responses" && turns.length >= 2 && turns.every((t) => t.role === "user")) {
    while (turns.length > 1 && CODEX_ENV_BLOCK_RE.test(turns[0].text)) {
      turns.shift()
    }
  }

  const hasNonEmptyUserTurn = turns.some((t) => t.role === "user" && String(t.text ?? "").trim().length > 0)
  if (!hasNonEmptyUserTurn) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request must contain a non-empty user message", 400)
  }

  // `/raw/` single-user passthrough: strip harness system boilerplate and forward verbatim.
  if (effectiveRaw && turns.length === 1 && turns[0].role === "user") {
    let content = turns[0].text
    if (parsed.protocol === "gemini") {
      const match = AGY_USER_WRAPPER_RE.exec(content)
      if (match && match[1].trim()) {
        content = match[1]
      }
    }
    return validateBuiltPrompt(content)
  }

  // Standard single-user turn with no system prompt and no tool bridge: verbatim passthrough.
  if (!parsed.system && !useTools && turns.length === 1 && turns[0].role === "user") {
    return validateBuiltPrompt(turns[0].text)
  }

  const records = []
  if (parsed.system && !effectiveRaw) {
    records.push({ role: "system", text: parsed.system })
  }
  if (useTools) {
    const toolDoc = buildToolBridgeInstruction(parsed.tools, parsed.toolChoice)
    if (toolDoc) records.push({ role: "system", text: toolDoc })
  }
  for (const t of turns) {
    records.push({ role: t.role, text: t.text })
  }

  const nonce = generateSafeNonce(records.map((r) => r.text))
  const blocks = records.map(
    (r) => `<<<GW_MSG_${nonce} role=${r.role}>>>\n${r.text}\n<<<GW_END_${nonce}>>>`,
  )
  return validateBuiltPrompt(
    `Continue the conversation represented by these delimited message blocks.\n${blocks.join("\n")}`,
  )
}

export function parseChatRequest(body = {}, { defaultMode = DEFAULT_MODE, rawMode = false } = {}) {
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request body must be a JSON object", 400)
  }
  const routed = routeModel(body.model, {
    mode: body.mode,
    effort: body.reasoning_effort,
    defaultMode,
  })
  const stream = Boolean(body.stream)
  const tools = normalizeTools(body.tools)
  const messages = Array.isArray(body.messages) ? body.messages : []
  const systemParts = []
  const turns = []

  for (const m of messages) {
    if (!m || typeof m !== "object") continue
    const role = String(m.role || "user").toLowerCase()
    if (role === "system" || role === "developer") {
      const txt = flattenContent(m.content)
      if (txt.trim()) systemParts.push(txt)
    } else if (role === "tool") {
      const id = m.tool_call_id || "call_1"
      const txt = flattenContent(m.content)
      turns.push({ role: "tool", text: `<client_tool_result id="${id}">${txt}</client_tool_result>` })
    } else if (role === "assistant") {
      const chunks = []
      const txt = flattenContent(m.content)
      if (txt) chunks.push(txt)
      if (Array.isArray(m.tool_calls)) {
        for (const tc of m.tool_calls) {
          const fn = tc?.function || {}
          chunks.push(
            `<client_tool_call id="${tc.id || "call_1"}" name="${fn.name || "tool"}">${fn.arguments || "{}"}</client_tool_call>`,
          )
        }
      }
      if (chunks.length) turns.push({ role: "assistant", text: chunks.join("\n") })
    } else {
      turns.push({ role: "user", text: flattenContent(m.content) })
    }
  }

  return {
    protocol: "chat",
    rawMode: Boolean(rawMode),
    ...routed,
    stream,
    system: systemParts.join("\n\n"),
    turns,
    tools,
    toolChoice: body.tool_choice ?? null,
    expectJsonObject: parseBodyExpectJson(body.expect_json_object),
  }
}

export function parseResponsesRequest(body = {}, { defaultMode = DEFAULT_MODE, rawMode = false } = {}) {
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request body must be a JSON object", 400)
  }
  const effort = body.reasoning && typeof body.reasoning === "object" ? body.reasoning.effort : undefined
  const routed = routeModel(body.model, {
    mode: body.mode,
    effort,
    defaultMode,
  })
  const stream = Boolean(body.stream)
  const tools = normalizeTools(body.tools)
  const systemParts = []
  if (typeof body.instructions === "string" && body.instructions.trim()) {
    systemParts.push(body.instructions)
  }
  const turns = []

  if (typeof body.input === "string") {
    turns.push({ role: "user", text: body.input })
  } else if (Array.isArray(body.input)) {
    for (const item of body.input) {
      if (!item || typeof item !== "object") continue
      if (item.type === "function_call_output") {
        turns.push({
          role: "tool",
          text: `<client_tool_result id="${item.call_id || "call_1"}">${String(item.output ?? "")}</client_tool_result>`,
        })
      } else if (item.type === "function_call") {
        turns.push({
          role: "assistant",
          text: `<client_tool_call id="${item.call_id || "call_1"}" name="${item.name || "tool"}">${String(item.arguments || "{}")}</client_tool_call>`,
        })
      } else {
        const role = String(item.role || "user").toLowerCase()
        const txt = flattenContent(item.content)
        if (role === "system" || role === "developer") {
          if (txt.trim()) systemParts.push(txt)
        } else {
          turns.push({ role, text: txt })
        }
      }
    }
  }

  return {
    protocol: "responses",
    rawMode: Boolean(rawMode),
    ...routed,
    stream,
    system: systemParts.join("\n\n"),
    turns,
    tools,
    toolChoice: body.tool_choice ?? null,
    expectJsonObject: parseBodyExpectJson(body.expect_json_object),
  }
}

export function parseAnthropicRequest(body = {}, { defaultMode = DEFAULT_MODE, rawMode = false } = {}) {
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request body must be a JSON object", 400)
  }
  const routed = routeModel(body.model, {
    mode: body.mode,
    effort: body.reasoning_effort,
    defaultMode,
  })
  const stream = Boolean(body.stream)
  const tools = normalizeTools(body.tools)
  const system = typeof body.system === "string" ? body.system : flattenContent(body.system)
  const turns = []
  const messages = Array.isArray(body.messages) ? body.messages : []

  for (const m of messages) {
    if (!m || typeof m !== "object") continue
    const role = String(m.role || "user").toLowerCase()
    turns.push({ role, text: flattenContent(m.content) })
  }

  return {
    protocol: "anthropic",
    rawMode: Boolean(rawMode),
    ...routed,
    stream,
    system: system.trim(),
    turns,
    tools,
    toolChoice: body.tool_choice ?? null,
    expectJsonObject: parseBodyExpectJson(body.expect_json_object),
  }
}

export function parseGeminiRequest(
  body = {},
  modelFromPath = null,
  { defaultMode = DEFAULT_MODE, rawMode = false, stream = true } = {},
) {
  if (!body || typeof body !== "object" || Array.isArray(body)) {
    throw makeGwmError("GW_INVALID_REQUEST", "Request body must be a JSON object", 400)
  }
  const thinking = body.generationConfig?.thinkingConfig || {}
  const effort = thinking.thinkingLevel !== undefined ? String(thinking.thinkingLevel).toLowerCase() : undefined
  const routed = routeModel(modelFromPath || body.model, {
    mode: body.mode,
    effort,
    defaultMode,
  })
  const systemParts = []
  if (body.systemInstruction && typeof body.systemInstruction === "object") {
    const sysText = flattenContent(body.systemInstruction.parts)
    if (sysText.trim()) systemParts.push(sysText)
  }
  const turns = []
  const contents = Array.isArray(body.contents) ? body.contents : []
  for (const item of contents) {
    if (!item || typeof item !== "object") continue
    const rawRole = String(item.role || "user").toLowerCase()
    const role = rawRole === "model" ? "assistant" : "user"
    turns.push({ role, text: flattenContent(item.parts) })
  }

  return {
    protocol: "gemini",
    rawMode: Boolean(rawMode),
    ...routed,
    stream: Boolean(stream),
    system: systemParts.join("\n\n"),
    turns,
    tools: [],
    toolChoice: null,
    expectJsonObject: parseBodyExpectJson(body.expect_json_object),
  }
}

export function parseTimeoutHeader(rawHeader, defaultTimeoutSec = DEFAULT_TIMEOUT_SEC, maxTimeoutSec = MAX_TIMEOUT_SEC) {
  if (rawHeader === undefined || rawHeader === null || String(rawHeader).trim() === "") {
    return defaultTimeoutSec
  }
  const n = Number(rawHeader)
  if (!Number.isFinite(n) || n <= 0) return defaultTimeoutSec
  return Math.max(1, Math.min(Math.floor(n), maxTimeoutSec))
}

export function buildModelsListResponse() {
  const created = Math.floor(Date.now() / 1000)
  return {
    object: "list",
    data: DEFAULT_MODELS.map((m) => ({
      id: m.id,
      object: "model",
      created,
      owned_by: "gwm-gemini-web",
    })),
  }
}

export function gwHeaders(routed, errorTag = null) {
  const headers = {}
  if (routed?.model) headers["X-GW-Model"] = routed.model
  if (routed?.mode) headers["X-GW-Mode"] = routed.mode
  if (routed?.effort) headers["X-GW-Effort"] = routed.effort
  if (errorTag) headers["X-GW-Error-Tag"] = workerErrorTag(errorTag)
  return headers
}

export function buildProtocolErrorResponse(protocol, err, routed = null) {
  const tag = workerErrorTag(err?.tag || err?.code || err?.message)
  const status = Number(err?.httpStatus) || httpStatusForTag(tag)
  const message = String(err?.message || tag)
  const headers = {
    "Content-Type": "application/json; charset=utf-8",
    "Cache-Control": "no-store",
    ...gwHeaders(routed, tag),
  }

  if (protocol === "anthropic") {
    return new Response(
      JSON.stringify({
        type: "error",
        error: { type: tag, message },
      }),
      { status, headers },
    )
  }

  return new Response(
    JSON.stringify({
      error: { message, type: tag, code: tag },
    }),
    { status, headers },
  )
}

/**
 * Build non-streaming protocol payload with HONEST `usage: null`.
 * Never fabricates token counts.
 */
export function buildNonStreamPayload(parsed, rawText, { toolBridge = false } = {}) {
  const useTools = Boolean(!parsed.rawMode && toolBridge && parsed.tools.length > 0 && parsed.toolChoice !== "none")
  const { text, toolCalls } = useTools ? extractToolCallsFromText(rawText) : { text: rawText, toolCalls: [] }
  const uid = crypto.randomBytes(12).toString("hex")
  const created = Math.floor(Date.now() / 1000)
  const modelOut = parsed.model

  if (parsed.protocol === "gemini") {
    return {
      candidates: [
        {
          index: 0,
          content: { role: "model", parts: [{ text }] },
          finishReason: "STOP",
        },
      ],
      modelVersion: modelOut,
    }
  }

  if (parsed.protocol === "anthropic") {
    const content = []
    if (text) content.push({ type: "text", text })
    for (const tc of toolCalls) {
      let input = {}
      try {
        input = JSON.parse(tc.arguments)
      } catch {}
      content.push({ type: "tool_use", id: tc.id, name: tc.name, input })
    }
    if (content.length === 0) content.push({ type: "text", text: "" })
    return {
      id: `msg_${uid}`,
      type: "message",
      role: "assistant",
      model: modelOut,
      content,
      stop_reason: toolCalls.length > 0 ? "tool_use" : "end_turn",
      stop_sequence: null,
      usage: null,
    }
  }

  if (parsed.protocol === "responses") {
    const output = []
    if (text || toolCalls.length === 0) {
      output.push({
        id: `msg_${uid}`,
        type: "message",
        role: "assistant",
        status: "completed",
        content: [{ type: "output_text", text, annotations: [] }],
      })
    }
    for (const tc of toolCalls) {
      output.push({
        id: `fc_${crypto.randomBytes(8).toString("hex")}`,
        type: "function_call",
        call_id: tc.id,
        name: tc.name,
        arguments: tc.arguments,
        status: "completed",
      })
    }
    return {
      id: `resp_${uid}`,
      object: "response",
      created_at: created,
      status: "completed",
      model: modelOut,
      output,
      output_text: text,
      usage: null,
      error: null,
    }
  }

  const message = {
    role: "assistant",
    content: toolCalls.length > 0 && !text ? null : text,
  }
  if (toolCalls.length > 0) {
    message.tool_calls = toolCalls.map((tc) => ({
      id: tc.id,
      type: "function",
      function: { name: tc.name, arguments: tc.arguments },
    }))
  }

  return {
    id: `chatcmpl-${uid}`,
    object: "chat.completion",
    created,
    model: modelOut,
    choices: [
      {
        index: 0,
        message,
        finish_reason: toolCalls.length > 0 ? "tool_calls" : "stop",
      },
    ],
    usage: null,
  }
}

function buildVerifiedSseFrames(parsed, payload) {
  if (parsed.protocol === "gemini") {
    return [`data: ${JSON.stringify(payload)}\n\n`]
  }

  if (parsed.protocol === "chat") {
    const frames = []
    const choice = payload.choices[0]
    const message = choice.message
    const chunk = (delta, finishReason = null, includeUsage = false) =>
      `data: ${JSON.stringify({
        id: payload.id,
        object: "chat.completion.chunk",
        created: payload.created,
        model: payload.model,
        choices: [{ index: 0, delta, finish_reason: finishReason }],
        ...(includeUsage ? { usage: null } : {}),
      })}\n\n`

    frames.push(chunk({ role: "assistant" }))
    if (typeof message.content === "string" && message.content.length > 0) {
      for (let i = 0; i < message.content.length; i += 512) {
        frames.push(chunk({ content: message.content.slice(i, i + 512) }))
      }
    }
    if (Array.isArray(message.tool_calls)) {
      for (const [idx, tc] of message.tool_calls.entries()) {
        frames.push(chunk({ tool_calls: [{ index: idx, ...tc }] }))
      }
    }
    frames.push(chunk({}, choice.finish_reason, true))
    frames.push("data: [DONE]\n\n")
    return frames
  }

  if (parsed.protocol === "responses") {
    const frames = []
    let seq = 0
    const emit = (type, fields) => {
      frames.push(`event: ${type}\ndata: ${JSON.stringify({ type, sequence_number: seq++, ...fields })}\n\n`)
    }
    const pending = { ...payload, output: [], status: "in_progress" }
    emit("response.created", { response: pending })
    emit("response.in_progress", { response: pending })
    for (const [outputIndex, item] of payload.output.entries()) {
      const isTool = item.type === "function_call"
      const opening = isTool
        ? { ...item, status: "in_progress", arguments: "" }
        : { ...item, status: "in_progress", content: [] }
      emit("response.output_item.added", { output_index: outputIndex, item: opening })
      if (isTool) {
        emit("response.function_call_arguments.delta", {
          output_index: outputIndex,
          item_id: item.id,
          delta: item.arguments,
        })
        emit("response.function_call_arguments.done", {
          output_index: outputIndex,
          item_id: item.id,
          arguments: item.arguments,
        })
      } else {
        const part = item.content[0] || { type: "output_text", text: "", annotations: [] }
        const ref = { output_index: outputIndex, item_id: item.id, content_index: 0 }
        emit("response.content_part.added", { ...ref, part: { ...part, text: "" } })
        for (let i = 0; i < part.text.length; i += 512) {
          emit("response.output_text.delta", { ...ref, delta: part.text.slice(i, i + 512) })
        }
        emit("response.output_text.done", { ...ref, text: part.text })
        emit("response.content_part.done", { ...ref, part })
      }
      emit("response.output_item.done", { output_index: outputIndex, item })
    }
    emit("response.completed", { response: payload })
    return frames
  }

  // Anthropic Messages SSE
  const frames = []
  const emit = (type, data) => {
    frames.push(`event: ${type}\ndata: ${JSON.stringify(data)}\n\n`)
  }
  emit("message_start", {
    type: "message_start",
    message: {
      id: payload.id,
      type: "message",
      role: "assistant",
      model: payload.model,
      content: [],
      stop_reason: null,
      stop_sequence: null,
      usage: null,
    },
  })
  for (const [idx, block] of payload.content.entries()) {
    if (block.type === "tool_use") {
      emit("content_block_start", {
        type: "content_block_start",
        index: idx,
        content_block: { type: "tool_use", id: block.id, name: block.name, input: {} },
      })
      emit("content_block_delta", {
        type: "content_block_delta",
        index: idx,
        delta: { type: "input_json_delta", partial_json: JSON.stringify(block.input ?? {}) },
      })
      emit("content_block_stop", { type: "content_block_stop", index: idx })
    } else {
      emit("content_block_start", {
        type: "content_block_start",
        index: idx,
        content_block: { type: "text", text: "" },
      })
      const txt = String(block.text || "")
      for (let i = 0; i < txt.length; i += 512) {
        emit("content_block_delta", {
          type: "content_block_delta",
          index: idx,
          delta: { type: "text_delta", text: txt.slice(i, i + 512) },
        })
      }
      emit("content_block_stop", { type: "content_block_stop", index: idx })
    }
  }
  emit("message_delta", {
    type: "message_delta",
    delta: { stop_reason: payload.stop_reason, stop_sequence: null },
    usage: null,
  })
  emit("message_stop", { type: "message_stop" })
  return frames
}

export async function executeProtocolRequest(
  parsed,
  driver,
  {
    toolBridge = false,
    timeoutSec = DEFAULT_TIMEOUT_SEC,
    expectJsonObject = undefined,
    heartbeatMs = SSE_HEARTBEAT_MS,
    signal = null,
    onComplete = null,
  } = {},
) {
  let promptText
  try {
    promptText = buildPromptText(parsed, { toolBridge, rawMode: parsed.rawMode })
  } catch (err) {
    return buildProtocolErrorResponse(parsed.protocol, err, parsed)
  }

  const resolvedExpectJson = expectJsonObject !== undefined ? expectJsonObject : parsed.expectJsonObject

  const runOpts = {
    model: parsed.model,
    mode: parsed.mode,
    effort: parsed.effort,
    timeoutSec,
    expectJsonObject: resolvedExpectJson,
    signal,
  }

  const headersBase = gwHeaders(parsed)

  if (!parsed.stream) {
    try {
      const result = await driver.runPrompt(promptText, runOpts)
      const rawText = String(result?.text ?? "")
      const payload = buildNonStreamPayload(parsed, rawText, { toolBridge })
      onComplete?.({
        model: parsed.model,
        mode: parsed.mode,
        effort: parsed.effort,
        slot: result?.slot ?? null,
        usage: null,
      })
      return new Response(JSON.stringify(payload), {
        status: 200,
        headers: {
          "Content-Type": "application/json; charset=utf-8",
          "Cache-Control": "no-store",
          ...headersBase,
        },
      })
    } catch (err) {
      return buildProtocolErrorResponse(parsed.protocol, err, parsed)
    }
  }

  // Verified-completion SSE:
  // Never emit partial unverified text. Suppress `: keepalive\n\n` on Gemini routes.
  const encoder = new TextEncoder()
  const suppressKeepalive = parsed.protocol === "gemini"

  const stream = new ReadableStream({
    async start(controller) {
      const send = (str) => {
        try {
          controller.enqueue(encoder.encode(str))
        } catch {}
      }

      let heartbeat = null
      if (!suppressKeepalive && heartbeatMs > 0) {
        heartbeat = setInterval(() => send(": keepalive\n\n"), heartbeatMs)
      }

      try {
        const result = await driver.runPrompt(promptText, runOpts)
        const rawText = String(result?.text ?? "")
        const payload = buildNonStreamPayload(parsed, rawText, { toolBridge })
        onComplete?.({
          model: parsed.model,
          mode: parsed.mode,
          effort: parsed.effort,
          slot: result?.slot ?? null,
          usage: null,
        })
        for (const frame of buildVerifiedSseFrames(parsed, payload)) {
          send(frame)
        }
      } catch (err) {
        const tag = workerErrorTag(err?.tag || err?.code || err?.message)
        const msg = String(err?.message || tag)
        if (parsed.protocol === "anthropic") {
          send(`event: error\ndata: ${JSON.stringify({ type: "error", error: { type: tag, message: msg } })}\n\n`)
        } else if (parsed.protocol === "responses") {
          send(`event: error\ndata: ${JSON.stringify({ type: "error", code: tag, message: msg, param: null })}\n\n`)
        } else if (parsed.protocol === "gemini") {
          send(`data: ${JSON.stringify({ error: { code: tag, message: msg } })}\n\n`)
        } else {
          send(`data: ${JSON.stringify({ error: { code: tag, type: tag, message: msg } })}\n\n`)
          send("data: [DONE]\n\n")
        }
      } finally {
        if (heartbeat) clearInterval(heartbeat)
        try {
          controller.close()
        } catch {}
      }
    },
  })

  return new Response(stream, {
    status: 200,
    headers: {
      "Content-Type": "text/event-stream; charset=utf-8",
      "Cache-Control": "no-cache, no-transform",
      Connection: "keep-alive",
      ...headersBase,
    },
  })
}
