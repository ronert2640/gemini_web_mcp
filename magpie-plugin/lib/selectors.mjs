/**
 * Externalizable DOM selectors & multilingual (EN + zh-CN) text matchers
 * for Gemini Web UI automation.
 *
 * Every field is JSON-serializable so it can be passed directly into
 * Chromium `Runtime.evaluate` alongside `pageOperation`.
 */

export const DEFAULT_SELECTORS = Object.freeze({
  modeButton:
    'button.input-area-switch,bard-mode-switcher .in-header gem-button button[aria-label^="打开模式选择器"],bard-mode-switcher .in-header gem-button button[aria-label^="Open mode picker" i]',
  editor:
    'rich-textarea .ql-editor[contenteditable="true"], .ql-editor[role="textbox"][contenteditable="true"]',
  modelResponse: "model-response",
  userQuery: "user-query",
  queryText: ".query-text",
  queryTextLine: "p.query-text-line",
  menuRadio: '.cdk-overlay-pane [role="menuitemradio"]',
  menuItem: '.cdk-overlay-pane [role="menuitem"]',
  signedOutLinks: 'a[href^="https://accounts.google.com"],button',
  tempEnableButton: 'button[aria-label="开启临时对话"],button[aria-label="Turn on temporary chat" i]',
  tempDisableButton: 'button[aria-label="关闭临时对话"],button[aria-label="Turn off temporary chat" i]',
  tempHistoryHeader: "infinite-scroller.chat-history div.temporary-chat-header > span.info-text",
  taskSegmentedButtons: "gem-segmented-button button",
  sendButton:
    'button[aria-label="Send"],button[aria-label="Send message"],button[aria-label="发送"],button.send-button',
  stopButton:
    'button[aria-label="Stop"],button[aria-label="Stop response"],button[aria-label="停止"],button[aria-label="停止生成"],button[aria-label="停止回答"],button.stop-button,.stop-icon',
  completeActionButton:
    'button[aria-label="复制"],button[aria-label="Copy"],button[aria-label="答得好"],button[aria-label="Good response"],button[data-test-id="copy-button"]',
  completeActionExcludedAncestors: "message-content,code-block,pre,model-thoughts",
  markdownRoot: "message-content .markdown",
  markdownExcludedAncestors:
    '.markdown .markdown,model-thoughts,thinking-process,.thoughts-container,[data-test-id*="thought"],[data-test-id*="thinking"]',
  renderExcluded:
    'button,svg,mat-icon,[role="button"],script,style,[aria-hidden="true"],model-thoughts,thinking-process,[data-test-id*="thought"],[data-test-id*="thinking"],.thoughts-container,.code-block-decoration,.code-block-actions',
  permissionCards:
    '[role="alertdialog"],mcp-tool-call,tool-call-confirmation,tool-approval-card,[data-test-id*="tool-call"],[data-test-id*="tool-approval"],[data-test-id*="permission-request"],[data-test-id*="selected-tool"],.selected-tool-chip,[role="dialog"] button',
  errorBanners: '[role="alert"],.error-message,mat-snack-bar-container,mat-mdc-snack-bar-container',
  patterns: {
    modelLine: { source: "^4 (Carbon|Neon|Hydrogen)$", flags: "u" },
    autoLine: { source: "^(?:Auto|自动)$", flags: "iu" },
    effortMap: {
      低: "low",
      中: "medium",
      高: "high",
      Low: "low",
      Medium: "medium",
      High: "high",
    },
    signedOutLabel: { source: "^(?:Sign in|登录|登入)$", flags: "iu" },
    tempHistoryText: { source: "^(?:临时对话|Temporary chat)$", flags: "iu" },
    approvalLabel: {
      source: "^(?:Approve|Allow|Allow once|Always allow|Run tool|批准|允许|仅允许一次|始终允许|运行工具)$",
      flags: "iu",
    },
    taskLabel: { source: "^(?:任务|Tasks?)$", flags: "iu" },
    chatLabel: { source: "^(?:对话|Chats?)$", flags: "iu" },
    thinkingMenuLabel: { source: "^(?:思考等级|Thinking level)$", flags: "iu" },
    taskPermissionLabel: {
      source: "^(?:接管|允许|始终允许|仅允许一次|Take control|Allow|Always allow|Allow once)$",
      flags: "iu",
    },
    buttonHeaderZh: { source: "^(?:Gemini)?(Carbon|Neon|Hydrogen)([中高低])?$", flags: "u" },
    genericError: {
      source:
        "(?:something went wrong|try again later|rate limit|reached your (?:usage )?limit|quota exceeded|unable to load|network error|response was blocked|出了点问题|发生错误|稍后再试|重试可能有效|达到.{0,12}上限|发生了错误|遇到.{0,8}问题|网络错误)",
      flags: "iu",
    },
    limitError: { source: "rate limit|reached your (?:usage )?limit|quota exceeded|达到.{0,12}上限", flags: "iu" },
    blockedError: { source: "response was blocked", flags: "iu" },
    networkError: { source: "network error|unable to load|网络错误", flags: "iu" },
    knownFailure: {
      source:
        "^(?:I encountered an error doing what you asked\\.|I seem to be encountering an error\\.|I['’]m having a hard time fulfilling your request\\.|抱歉[，, ]?我(?:无法|不能)(?:帮助|完成|处理|回答)|I (?:can['’]t|cannot|am unable to) (?:assist with|help with|fulfill) (?:that|this request)\\b)",
      flags: "iu",
    },
    generationFailure: { source: "^(?:I encountered|I seem|I['’]m having)", flags: "iu" },
  },
})

export function mergeSelectors(overrides = null) {
  if (!overrides || typeof overrides !== "object") return DEFAULT_SELECTORS
  return {
    ...DEFAULT_SELECTORS,
    ...overrides,
    patterns: {
      ...DEFAULT_SELECTORS.patterns,
      ...(overrides.patterns && typeof overrides.patterns === "object" ? overrides.patterns : {}),
      effortMap: {
        ...DEFAULT_SELECTORS.patterns.effortMap,
        ...(overrides.patterns?.effortMap && typeof overrides.patterns.effortMap === "object"
          ? overrides.patterns.effortMap
          : {}),
      },
    },
  }
}
