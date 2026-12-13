// Browser-evaluated Gemini Web DOM helpers.
// IMPORTANT: Every exported function below may be serialized via Function.prototype.toString()
// and evaluated inside Chromium via Runtime.evaluate. They MUST have zero Node dependencies
// and MUST NOT reference any module-level variables or closures.

export function readMenuOption(label, selectors) {
  const patterns = selectors && selectors.patterns ? selectors.patterns : null
  const modelRe = patterns && patterns.modelLine
    ? new RegExp(patterns.modelLine.source, patterns.modelLine.flags)
    : /^4 (Carbon|Neon|Hydrogen)$/u
  const autoRe = patterns && patterns.autoLine
    ? new RegExp(patterns.autoLine.source, patterns.autoLine.flags)
    : /^(?:Auto|自动)$/iu
  const effortMap = (patterns && patterns.effortMap) || {
    低: "low",
    中: "medium",
    高: "high",
    Low: "low",
    Medium: "medium",
    High: "high",
  }

  const lines = String(label || "")
    .split(/\r?\n/u)
    .map((part) => part.trim().replace(/\s+/gu, " "))
    .filter(Boolean)
  const model = lines.map((part) => modelRe.exec(part)).filter(Boolean)
  if (model.length === 1) return { group: "model", value: `gemini-4-${model[0][1].toLowerCase()}` }
  if (autoRe.test(lines[0] ?? "")) return { group: "model", value: "auto" }
  const value = effortMap[lines[0]]
  return typeof value === "string" ? { group: "effort", value } : null
}

export function renderMarkdown(root, visible, selectors) {
  const excluded =
    (selectors && selectors.renderExcluded) ||
    'button,svg,mat-icon,[role="button"],script,style,[aria-hidden="true"],' +
      'model-thoughts,thinking-process,[data-test-id*="thought"],[data-test-id*="thinking"],' +
      ".thoughts-container,.code-block-decoration,.code-block-actions"

  function included(element) {
    return visible(element) && !element.matches(excluded)
  }

  function raw(node) {
    if (node.nodeType === 3) return node.nodeValue
    if (node.nodeType !== 1 || !included(node)) return ""
    if (node.tagName === "BR") return "\n"
    return Array.from(node.childNodes, raw).join("")
  }

  function fence(text, minimum) {
    const width = (text.match(/`+/gu) ?? []).reduce((max, sequence) => Math.max(max, sequence.length + 1), minimum)
    return "`".repeat(width)
  }

  function codeBlock(node) {
    const text = raw(node)
    const code = node.querySelector("code")
    const block = node.closest("code-block")
    const declared = [
      code?.dataset.language,
      node.dataset.language,
      block?.dataset.language,
      code?.className,
      node.className,
    ].find(
      (value) =>
        typeof value === "string" && /(?:^|\s)(?:language-)?(?:json|[a-z][\w+-]*)(?:\s|$)/iu.test(value),
    )
    let language =
      /(?:^|\s)language-([\w+-]+)(?:\s|$)/iu.exec(declared ?? "")?.[1] ??
      (declared && /^[\w+-]+$/u.test(declared) ? declared : "")
    if (!language && /^\s*\{/u.test(text)) {
      try {
        JSON.parse(text)
        language = "json"
      } catch {
        // Preserve invalid code for caller inspection.
      }
    }
    const ticks = fence(text, 3)
    return `\n\n${ticks}${language}\n${text}${text.endsWith("\n") ? "" : "\n"}${ticks}\n\n`
  }

  function table(node) {
    const rows = Array.from(node.rows)
      .filter(included)
      .map((row) =>
        Array.from(row.cells)
          .filter(included)
          .map((cell) => children(cell).trim().replace(/\|/gu, "\\|").replace(/\n+/gu, "<br>")),
      )
    if (!rows.length) return ""
    const width = Math.max(...rows.map((row) => row.length))
    if (!width) return ""
    const format = (row) => `| ${Array.from({ length: width }, (_, index) => row[index] ?? "").join(" | ")} |`
    return `\n\n${[format(rows[0]), format(new Array(width).fill("---")), ...rows.slice(1).map(format)].join("\n")}\n\n`
  }

  function children(node) {
    return Array.from(node.childNodes, output).join("")
  }

  function output(node) {
    if (node.nodeType === 3) return node.nodeValue
    if (node.nodeType !== 1 || !included(node)) return ""
    const tag = node.tagName
    if (tag === "PRE") return codeBlock(node)
    if (tag === "TABLE") return table(node)
    if (tag === "BR") return "\n"
    if (tag === "HR") return "\n\n---\n\n"
    if (tag === "UL" || tag === "OL") {
      const list = Array.from(node.children).filter((item) => item.tagName === "LI" && included(item))
      return `\n\n${list
        .map((item, index) => {
          const prefix = tag === "UL" ? "- " : `${node.start + index}. `
          return prefix + children(item).trim().replace(/\n/gu, "\n" + " ".repeat(prefix.length))
        })
        .join("\n")}\n\n`
    }
    const content = children(node)
    if (/^H[1-6]$/u.test(tag)) return `\n\n${"#".repeat(Number(tag[1]))} ${content.trim()}\n\n`
    if (tag === "P" || tag === "DIV" || tag === "SECTION") return content.trim() ? `\n\n${content}\n\n` : ""
    if (tag === "BLOCKQUOTE") {
      return `\n\n${content
        .trim()
        .split("\n")
        .map((line) => `> ${line}`)
        .join("\n")}\n\n`
    }
    if (tag === "CODE") {
      const ticks = fence(content, 1)
      const padding = /^`|`$|^ .* $/u.test(content) ? " " : ""
      return `${ticks}${padding}${content}${padding}${ticks}`
    }
    if (tag === "STRONG" || tag === "B") return `**${content}**`
    if (tag === "EM" || tag === "I") return `*${content}*`
    if (tag === "DEL" || tag === "S") return `~~${content}~~`
    return content
  }

  return output(root).trim()
}

export function pageOperation(readOption, markdown, { operation, args, token, selectors }) {
  const S = selectors || {}
  const P = S.patterns || {}
  const re = (spec, fallback) => (spec && spec.source ? new RegExp(spec.source, spec.flags || "") : fallback)

  const requestDocument = Symbol.for(`gw-mcp-${token}`)
  const error = (label) => ({ error: label })
  if (operation === "ready" && location.href === `about:blank#gw-mcp-${token}`) return { ready: false }
  if (location.origin === "https://accounts.google.com") return error("not_authenticated")
  const path = location.pathname
  const scoped = document[requestDocument]
  const taskThread =
    operation === "state" && scoped?.task && scoped.sent.length === 1 && /^\/app\/[a-zA-Z0-9_-]{8,128}$/u.test(path)
  if (scoped?.thread && scoped.thread !== path) return error("unsafe_page")
  if (location.origin === "https://www.google.com" && path.startsWith("/sorry/")) return error("web_limit")
  if (location.origin !== "https://gemini.google.com" || (path !== "/app" && !taskThread) || location.search || location.hash) {
    return error("unsafe_page")
  }
  if (operation !== "ready" && !scoped) return error("unsafe_page")

  function visible(element) {
    if (!element?.isConnected || !element.getClientRects().length) return false
    for (let current = element; current; current = current.parentElement) {
      const css = getComputedStyle(current)
      if (
        current.hidden ||
        current.getAttribute("aria-hidden") === "true" ||
        css.display === "none" ||
        css.visibility === "hidden" ||
        css.visibility === "collapse" ||
        css.opacity === "0"
      ) {
        return false
      }
    }
    return true
  }
  const all = (selector, scope = document) => Array.from(scope.querySelectorAll(selector)).filter(visible)
  function unique(selector) {
    const matches = all(selector)
    return matches.length === 1 ? matches[0] : null
  }

  const button = unique(
    S.modeButton ||
      'button.input-area-switch,bard-mode-switcher .in-header gem-button button[aria-label^="打开模式选择器"],bard-mode-switcher .in-header gem-button button[aria-label^="Open mode picker" i]',
  )
  const editor = unique(
    S.editor ||
      'rich-textarea .ql-editor[contenteditable="true"], .ql-editor[role="textbox"][contenteditable="true"]',
  )
  const responses = Array.from(document.querySelectorAll(S.modelResponse || "model-response"))
  const queryNodes = document.querySelectorAll(S.userQuery || "user-query")
  const queries = queryNodes.length

  function recordedQueryMatches(turn) {
    const roots = queryNodes[turn]?.querySelectorAll(S.queryText || ".query-text")
    if (roots?.length > 1) return false
    const lines = roots?.[0]?.querySelectorAll(S.queryTextLine || "p.query-text-line")
    return lines?.length ? Array.from(lines, (line) => line.textContent).join("\n") === scoped.sent[turn] : null
  }

  function prefixMatches(turn) {
    for (let index = 0; index < turn; index += 1) {
      if (recordedQueryMatches(index) !== true) return false
    }
    return true
  }

  function editorText() {
    if (!editor) return null
    const paragraphs = Array.from(editor.children)
    if (paragraphs.length !== editor.childNodes.length || paragraphs.some((child) => child.tagName !== "P")) {
      return null
    }
    return paragraphs.map((child) => child.textContent).join("\n")
  }

  function replaceEditor(text, inputType) {
    const fragment = document.createDocumentFragment()
    for (const line of text.split("\n")) {
      const paragraph = document.createElement("p")
      if (line) paragraph.textContent = line
      else paragraph.append(document.createElement("br"))
      fragment.append(paragraph)
    }
    editor.replaceChildren(fragment)
    editor.classList.toggle("ql-blank", !text)
    editor.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType }))
    editor.dispatchEvent(new Event("change", { bubbles: true }))
  }

  if (operation === "clear-draft") {
    const draft = scoped.draft
    if (
      !draft ||
      draft.editor !== editor ||
      draft.path !== path ||
      draft.turn !== queries ||
      draft.turn !== responses.length ||
      editorText() !== draft.text
    ) {
      return { cleared: false }
    }
    delete scoped.draft
    replaceEditor("", "deleteContentBackward")
    return { cleared: true }
  }

  const radios = all(S.menuRadio || '.cdk-overlay-pane [role="menuitemradio"]')
  const options = radios.map((element) => ({ element, option: readOption(element.innerText, selectors) }))
  const label = (element) => (element.getAttribute("aria-label") || element.innerText || "").trim()
  const enabled = (element) => element && !element.disabled && element.getAttribute("aria-disabled") !== "true"
  const signedOutRe = re(P.signedOutLabel, /^(?:Sign in|登录|登入)$/iu)
  const signedOut = () =>
    all(S.signedOutLinks || 'a[href^="https://accounts.google.com"],button').some((element) =>
      signedOutRe.test(label(element)),
    )

  const tempHistoryRe = re(P.tempHistoryText, /^(?:临时对话|Temporary chat)$/iu)
  function temporaryMode() {
    const enable = all(
      S.tempEnableButton || 'button[aria-label="开启临时对话"],button[aria-label="Turn on temporary chat" i]',
    )
    const disable = all(
      S.tempDisableButton || 'button[aria-label="关闭临时对话"],button[aria-label="Turn off temporary chat" i]',
    )
    const headers = all(
      S.tempHistoryHeader || "infinite-scroller.chat-history div.temporary-chat-header > span.info-text",
    )
    const conflict =
      enable.length > 1 ||
      disable.length > 1 ||
      headers.length > 1 ||
      disable.some((element) => element.getAttribute("aria-pressed") === "false") ||
      Boolean(enable.length && (disable.length || headers.length))
    return {
      conflict,
      enable: enable[0],
      composer: !conflict && disable.length === 1,
      history: !conflict && headers.length === 1 && tempHistoryRe.test(headers[0].innerText.trim()),
    }
  }

  const approvalLabels = re(
    P.approvalLabel,
    /^(?:Approve|Allow|Allow once|Always allow|Run tool|批准|允许|仅允许一次|始终允许|运行工具)$/iu,
  )
  const permissionCards = all(
    S.permissionCards ||
      '[role="alertdialog"],mcp-tool-call,tool-call-confirmation,tool-approval-card,' +
        '[data-test-id*="tool-call"],[data-test-id*="tool-approval"],[data-test-id*="permission-request"],' +
        '[data-test-id*="selected-tool"],.selected-tool-chip,[role="dialog"] button',
  )
  if (
    permissionCards.some((element) => element.tagName !== "BUTTON" || approvalLabels.test(label(element))) ||
    all(`${S.modelResponse || "model-response"} button`).some((element) => approvalLabels.test(label(element)))
  ) {
    return error("unsafe_ui")
  }

  const banners = all(
    S.errorBanners || '[role="alert"],.error-message,mat-snack-bar-container,mat-mdc-snack-bar-container',
  )
  const genericError = re(
    P.genericError,
    /(?:something went wrong|try again later|rate limit|reached your (?:usage )?limit|quota exceeded|unable to load|network error|response was blocked|出了点问题|发生错误|稍后再试|重试可能有效|达到.{0,12}上限|发生了错误|遇到.{0,8}问题|网络错误)/iu,
  )
  const limitRe = re(P.limitError, /rate limit|reached your (?:usage )?limit|quota exceeded|达到.{0,12}上限/iu)
  const blockedRe = re(P.blockedError, /response was blocked/iu)
  const networkRe = re(P.networkError, /network error|unable to load|网络错误/iu)

  function webFailure(message, fallback) {
    if (limitRe.test(message)) return error("web_limit")
    if (blockedRe.test(message)) return error("web_blocked")
    if (networkRe.test(message)) return error("web_network")
    return error(fallback)
  }
  const failures = banners
    .filter((element) => genericError.test(element.innerText))
    .map((element) => webFailure(element.innerText, "web_banner"))
  const permanent = failures.find((item) => item.error === "web_limit" || item.error === "web_blocked")
  const banner = permanent ?? failures[0]
  if (banner && operation !== "state") return banner

  if (operation === "ready") {
    if (responses.length || queries) return error("fresh_chat_required")
    if (signedOut()) return { ready: false, login: document.readyState === "complete" }
    if (!button || !editor) return { ready: false }
    if (editor.textContent) return error("fresh_chat_required")
    document[requestDocument] = { sent: [] }
    return { ready: true, responses: responses.length, queries }
  }

  const taskRe = re(P.taskLabel, /^(?:任务|Tasks?)$/iu)
  const chatRe = re(P.chatLabel, /^(?:对话|Chats?)$/iu)
  function taskPicker() {
    const modes = all(S.taskSegmentedButtons || "gem-segmented-button button")
    const task = modes.filter((e) => taskRe.test(label(e)))
    const chat = modes.filter((e) => chatRe.test(label(e)))
    if (task.length !== 1 || chat.length !== 1 || !enabled(task[0])) return {}
    const pressed = (e) => e.getAttribute("aria-pressed")
    return {
      active: pressed(task[0]) === "true" && pressed(chat[0]) === "false",
      switchToTask: pressed(task[0]) === "false" && pressed(chat[0]) === "true" ? task[0] : null,
    }
  }
  if (operation === "task") {
    if (signedOut()) return error("not_authenticated")
    if (queries || responses.length || !editor || editor.textContent) return error("fresh_chat_required")
    const mode = taskPicker()
    if (mode.active) scoped.task = true
    else if (mode.switchToTask && !scoped.taskRequested) {
      scoped.taskRequested = true
      mode.switchToTask.click()
    }
    return { active: !!mode.active }
  }

  if (operation === "temporary") {
    if (signedOut()) return error("not_authenticated")
    if (queries || responses.length || !editor || editor.textContent) return error("fresh_chat_required")
    const mode = temporaryMode()
    if (mode.composer) {
      scoped.temporary = true
      return { active: true }
    }
    if (!mode.conflict && !scoped.temporaryRequested && enabled(mode.enable)) {
      scoped.temporaryRequested = true
      mode.enable.click()
    }
    return { active: false }
  }

  const menuItemSelector = S.menuItem || '.cdk-overlay-pane [role="menuitem"]'
  if (operation === "open-menu") {
    if (!enabled(button) || radios.length || all(menuItemSelector).length) return { clicked: false }
    button.click()
    return { clicked: true }
  }
  if (operation === "menu") {
    const group = (name) =>
      options
        .filter(({ option }) => option?.group === name)
        .map(({ element, option }) => [option.value, element.getAttribute("aria-checked") === "true"])
    return { models: group("model"), efforts: group("effort") }
  }
  if (operation === "model" || operation === "effort" || operation === "effort-menu") {
    const thinkingRe = re(P.thinkingMenuLabel, /^(?:思考等级|Thinking level)$/iu)
    const choices =
      operation === "effort-menu"
        ? all(menuItemSelector).filter((item) => thinkingRe.test(item.innerText.trim()))
        : options
            .filter(({ option }) => option?.group === operation && option.value === args.value)
            .map(({ element }) => element)
    if (choices.length > 1) return error("selection_unavailable")
    if (!enabled(choices[0])) return { clicked: false }
    choices[0].click()
    return { clicked: true }
  }

  const headerZhRe = re(P.buttonHeaderZh, /^(?:Gemini)?(Carbon|Neon|Hydrogen)([中高低])?$/u)
  function selectionOnButton() {
    const text = (button?.innerText ?? "").trim()
    if (scoped.task) return args.effort === "default" && "gemini-4-" + text.toLowerCase() === args.model
    const header = headerZhRe.exec(text)
    if (header) {
      const accessible = button.getAttribute("aria-label") ?? ""
      if (
        accessible.startsWith("打开模式选择器") &&
        accessible.replace(/ /gu, "") !== `打开模式选择器，当前模式为“${text}”`
      ) {
        return false
      }
      return (
        `gemini-4-${header[1].toLowerCase()}` === args.model &&
        readOption(header[2] ?? "低", selectors)?.value === args.effort
      )
    }
    const [model, effort, unexpected] = text
      .split(/\r?\n/u)
      .map((part) => part.trim())
      .filter(Boolean)
    const shown = readOption(effort ?? "", selectors)?.value ?? (effort ? null : "low")
    return !unexpected && `gemini-4-${model?.toLowerCase()}` === args.model && shown === args.effort
  }

  if (operation === "fill" || operation === "send") {
    if (signedOut()) return error("not_authenticated")
    if (queries !== args.turn || responses.length !== args.turn || scoped.sent.length !== args.turn) {
      return error("unsafe_page")
    }
    if (!prefixMatches(args.turn)) return error("prompt_mismatch")
    const mode = temporaryMode()
    if (scoped.task) {
      if (args.turn !== 0 || !taskPicker().active || mode.composer || mode.history) return error("task_unavailable")
    } else if (!scoped.temporary || !(args.turn === 0 ? mode.composer : mode.history)) {
      return error("temporary_unavailable")
    }
    if (radios.length || all(menuItemSelector).length) return error("unsafe_ui")
    if (!selectionOnButton()) return error("selection_mismatch")
    if (!editor) return error("prompt_mismatch")
    if (operation === "fill") {
      if (editor.textContent) return error(scoped.task ? "fresh_chat_required" : "prompt_mismatch")
      scoped.draft = { editor, path, turn: queries, text: args.text }
      editor.focus()
      replaceEditor(args.text, "insertText")
      return {}
    }
    if (editorText() !== args.text) return error("prompt_mismatch")
    const send = all(
      S.sendButton ||
        'button[aria-label="Send"],button[aria-label="Send message"],button[aria-label="发送"],button.send-button',
    )
    if (send.length > 1) return error("unsafe_ui")
    if (!enabled(send[0])) return { submitted: false }
    scoped.sent.push(args.text)
    send[0].click()
    return { submitted: true }
  }

  if (operation === "state") {
    if (signedOut()) return error("not_authenticated")
    const mode = temporaryMode()
    if (!scoped.task && (!scoped.temporary || mode.enable || mode.conflict)) return error("temporary_unavailable")
    if (button && !selectionOnButton()) return error("selection_mismatch")
    if (scoped.sent.length !== args.turn + 1) return error("unsafe_page")
    if (!prefixMatches(args.turn)) return error("prompt_mismatch")
    const queryMatches = queries === args.turn + 1 ? recordedQueryMatches(args.turn) : null
    const taskPermRe = re(
      P.taskPermissionLabel,
      /^(?:接管|允许|始终允许|仅允许一次|Take control|Allow|Always allow|Allow once)$/iu,
    )
    if (scoped.task && all("button").some((e) => taskPermRe.test(label(e)))) return error("task_permission")
    if (taskThread && queryMatches) scoped.thread = path
    const verified = scoped.task ? Boolean(scoped.thread) : mode.history
    const generating =
      all(
        S.stopButton ||
          'button[aria-label="Stop"],button[aria-label="Stop response"],' +
            'button[aria-label="停止"],button[aria-label="停止生成"],button[aria-label="停止回答"],button.stop-button,.stop-icon',
      ).length > 0
    if (banner && queryMatches === false) return error("prompt_mismatch")
    const latest = responses.at(-1)
    const completeExcluded = S.completeActionExcludedAncestors || "message-content,code-block,pre,model-thoughts"
    const complete =
      verified &&
      !generating &&
      queryMatches &&
      responses.length === args.turn + 1 &&
      Boolean(
        latest &&
          all(
            S.completeActionButton ||
              'button[aria-label="复制"],button[aria-label="Copy"],' +
                'button[aria-label="答得好"],button[aria-label="Good response"],button[data-test-id="copy-button"]',
            latest,
          ).some((element) => !element.closest(completeExcluded)),
      )
    if (banner && (permanent || (!complete && !(generating && queryMatches && mode.history)))) return banner
    const mdExcluded =
      S.markdownExcludedAncestors ||
      '.markdown .markdown,model-thoughts,thinking-process,.thoughts-container,[data-test-id*="thought"],[data-test-id*="thinking"]'
    const roots = complete
      ? all(S.markdownRoot || "message-content .markdown", latest).filter((element) => !element.closest(mdExcluded))
      : []
    const body = roots
      .map((root) => markdown(root, visible, selectors))
      .filter(Boolean)
      .join("\n\n")
    const knownFailure = re(
      P.knownFailure,
      /^(?:I encountered an error doing what you asked\.|I seem to be encountering an error\.|I['’]m having a hard time fulfilling your request\.|抱歉[，, ]?我(?:无法|不能)(?:帮助|完成|处理|回答)|I (?:can['’]t|cannot|am unable to) (?:assist with|help with|fulfill) (?:that|this request)\b)/iu,
    )
    const generationFailure = re(P.generationFailure, /^(?:I encountered|I seem|I['’]m having)/iu)
    if (knownFailure.test(body)) {
      return error(generationFailure.test(body) ? "web_generation" : "web_refusal")
    }
    if (body.length < 260 && genericError.test(body) && !body.includes("```")) {
      return webFailure(body, "web_error")
    }
    return {
      path: scoped.task ? "/app" : path,
      task: !!scoped.task,
      queries,
      responses: responses.length,
      complete,
      generating,
      body,
      queryMatches,
      temporary: mode.history,
    }
  }
  return error("internal_error")
}
