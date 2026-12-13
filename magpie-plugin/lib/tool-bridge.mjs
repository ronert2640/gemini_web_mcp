import crypto from "node:crypto"

const OPEN_TAG = "client_tool_call"
const CLOSE_TAG = `</${OPEN_TAG}>`
const TAG_RE = /<client_tool_call(?:\s+([^>]*))?>([\s\S]*?)<\/client_tool_call>/gi

function parseAttrs(raw = "") {
  const attrs = {}
  const re = /([a-zA-Z_][a-zA-Z0-9_-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'>]+))/g
  let m
  while ((m = re.exec(raw))) {
    attrs[m[1].toLowerCase()] = m[2] ?? m[3] ?? m[4] ?? ""
  }
  return attrs
}

export function normalizeTools(tools = []) {
  if (!Array.isArray(tools)) return []
  const out = []
  for (const t of tools) {
    if (!t || typeof t !== "object") continue
    if (t.type === "function" && t.function) {
      out.push({
        name: String(t.function.name || "").trim(),
        description: String(t.function.description || ""),
        parameters: t.function.parameters || { type: "object", properties: {} },
      })
    } else if (t.name) {
      out.push({
        name: String(t.name).trim(),
        description: String(t.description || ""),
        parameters: t.input_schema || t.parameters || { type: "object", properties: {} },
      })
    }
  }
  return out.filter((t) => t.name)
}

export function buildToolBridgeInstruction(tools = [], toolChoice = null) {
  const list = normalizeTools(tools)
  if (list.length === 0) return ""
  const schemas = list.map((t) => ({
    name: t.name,
    description: t.description,
    parameters: t.parameters,
  }))
  const choiceHint =
    toolChoice === "required"
      ? "You MUST invoke at least one tool in this turn."
      : toolChoice && typeof toolChoice === "object" && (toolChoice.name || toolChoice.function?.name)
        ? `You MUST invoke the tool named "${toolChoice.name || toolChoice.function?.name}".`
        : "Call a tool only when needed to answer accurately."

  return [
    "<client_tools>",
    "You have access to the following external tools provided by the user's client:",
    JSON.stringify(schemas, null, 2),
    "",
    "To call a tool, output one or more XML blocks in this exact format:",
    '<client_tool_call id="call_1" name="TOOL_NAME">{"param": "value"}</client_tool_call>',
    "Rules:",
    "- The body inside <client_tool_call> MUST be a single valid JSON object matching the tool's parameters.",
    "- Do NOT wrap <client_tool_call> in markdown code fences.",
    "- After emitting tool call(s), stop and wait for tool results.",
    `- ${choiceHint}`,
    "</client_tools>",
  ].join("\n")
}

export function extractToolCallsFromText(text = "") {
  const input = String(text ?? "")
  const toolCalls = []
  let cleanText = ""
  let lastIdx = 0

  TAG_RE.lastIndex = 0
  let m
  while ((m = TAG_RE.exec(input))) {
    cleanText += input.slice(lastIdx, m.index)
    lastIdx = m.index + m[0].length
    const attrs = parseAttrs(m[1] || "")
    const body = (m[2] || "").trim()
    let name = attrs.name || ""
    let argsStr = body || "{}"

    try {
      const parsed = JSON.parse(body)
      if (!name && parsed && typeof parsed === "object" && typeof parsed.name === "string") {
        name = parsed.name
        argsStr = JSON.stringify(parsed.arguments ?? parsed.input ?? {})
      } else {
        argsStr = JSON.stringify(parsed)
      }
    } catch {
      // Preserve raw string if model emitted slightly relaxed JSON
    }

    if (name) {
      toolCalls.push({
        id: attrs.id || `call_${crypto.randomBytes(6).toString("hex")}`,
        name,
        arguments: argsStr,
      })
    }
  }
  cleanText += input.slice(lastIdx)
  return {
    text: cleanText.trim(),
    toolCalls,
  }
}
