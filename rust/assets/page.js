// Browser-evaluated Gemini Web DOM routines embedded into the Rust `gwm` binary.
// Zero Node.js dependencies; executed directly inside Chromium via Runtime.evaluate.
(function (payload) {
  const iconLigatureRe = /^(?:check(?:_small)?|keyboard_arrow_(?:down|up|right|left)|expand_more|chevron_right|arrow_drop_down|close)$/iu;
  function stripIconLines(text) {
    return String(text || '')
      .split(/\r?\n/u)
      .map((part) => part.trim().replace(/\s+/gu, ' '))
      .filter((part) => part && !iconLigatureRe.test(part));
  }

  function modelId(label) {
    const name = label?.toLowerCase();
    // Preserve the public Hydrogen ID for the new Helium / 氦 web UI label.
    return `gemini-4-${name === 'helium' || name === '氦' ? 'hydrogen' : name}`;
  }

  function readMenuOption(label, config) {
    const lines = stripIconLines(label);
    const modelRe = config?.regex?.modelOption ? new RegExp(config.regex.modelOption, 'u') : /^(?:4 )?(Carbon|Neon|Hydrogen|Helium|氦)$/u;
    const autoRe = config?.regex?.autoOption ? new RegExp(config.regex.autoOption, 'iu') : /^(?:Auto|自动)$/iu;
    const effortMap = config?.effortLabels ?? { '低': 'low', '中': 'medium', '高': 'high', Low: 'low', Medium: 'medium', High: 'high' };
    const choices = [];
    for (const part of lines) {
      const model = modelRe.exec(part);
      if (model) choices.push({ group: 'model', value: modelId(model[1]) });
      else if (autoRe.test(part)) choices.push({ group: 'model', value: 'auto' });
      else if (typeof effortMap[part] === 'string') choices.push({ group: 'effort', value: effortMap[part] });
    }
    return choices.length === 1 ? choices[0] : null;
  }

  function renderMarkdown(root, visible, excludedSelector) {
    const excluded = excludedSelector || (
      'button,svg,mat-icon,[role="button"],script,style,[aria-hidden="true"],'
      + 'model-thoughts,thinking-process,[data-test-id*="thought"],[data-test-id*="thinking"],'
      + '.thoughts-container,.code-block-decoration,.code-block-actions'
    );
    let incomplete = false;

    function included(element) {
      return visible(element) && !element.matches(excluded);
    }

    function raw(node) {
      if (node.nodeType === 3) return node.nodeValue;
      if (node.nodeType !== 1 || !included(node)) return '';
      if (node.tagName === 'BR') return '\n';
      return Array.from(node.childNodes, raw).join('');
    }

    function fence(text, minimum) {
      const width = (text.match(/`+/gu) ?? []).reduce((max, sequence) => Math.max(max, sequence.length + 1), minimum);
      return '`'.repeat(width);
    }

    function fencedCode(text, language) {
      if (!language && /^\s*\{/u.test(text)) {
        try { JSON.parse(text); language = 'json'; } catch {}
      }
      const ticks = fence(text, 3);
      return `\n\n${ticks}${language}\n${text}${text.endsWith('\n') ? '' : '\n'}${ticks}\n\n`;
    }

    function codeBlock(node) {
      const code = node.querySelector('code');
      const block = node.closest('code-block');
      const declared = [code?.dataset.language, node.dataset.language, block?.dataset.language,
        code?.className, node.className].find((value) => typeof value === 'string'
        && /(?:^|\s)(?:language-)?(?:json|[a-z][\w+-]*)(?:\s|$)/iu.test(value));
      const language = /(?:^|\s)language-([\w+-]+)(?:\s|$)/iu.exec(declared ?? '')?.[1]
        ?? (declared && /^[\w+-]+$/u.test(declared) ? declared : '');
      return fencedCode(raw(node), language);
    }

    function table(node) {
      const rows = Array.from(node.rows).filter(included).map((row) => Array.from(row.cells)
        .filter(included).map((cell) => children(cell).trim().replace(/\|/gu, '\\|').replace(/\n+/gu, '<br>')));
      if (!rows.length) return '';
      const width = Math.max(...rows.map((row) => row.length));
      if (!width) return '';
      const format = (row) => `| ${Array.from({ length: width }, (_, index) => row[index] ?? '').join(' | ')} |`;
      return `\n\n${[format(rows[0]), format(new Array(width).fill('---')), ...rows.slice(1).map(format)].join('\n')}\n\n`;
    }

    function children(node) {
      return Array.from(node.childNodes, output).join('');
    }

    function output(node) {
      if (node.nodeType === 3) return node.nodeValue;
      if (node.nodeType !== 1 || !included(node)) return '';
      const tag = node.tagName;
      if (node.matches(S.reactCodeBlock ?? '[data-testid="code-block"]')) {
        const regions = Array.from(node.querySelectorAll(S.reactCodeContent ?? '[role="region"]')).filter(included);
        if (regions.length !== 1) {
          incomplete = true;
          return '';
        }
        const language = (regions[0].getAttribute('aria-label') || '').trim().toLowerCase();
        return fencedCode(regions[0].innerText, /^[\w+-]+$/u.test(language) ? language : '');
      }
      if (tag === 'PRE') return codeBlock(node);
      if (tag === 'TABLE') return table(node);
      if (tag === 'BR') return '\n';
      if (tag === 'HR') return '\n\n---\n\n';
      if (tag === 'UL' || tag === 'OL') {
        const list = Array.from(node.children).filter((item) => item.tagName === 'LI' && included(item));
        return `\n\n${list.map((item, index) => {
          const prefix = tag === 'UL' ? '- ' : `${node.start + index}. `;
          return prefix + children(item).trim().replace(/\n/gu, '\n' + ' '.repeat(prefix.length));
        }).join('\n')}\n\n`;
      }
      const content = children(node);
      if (/^H[1-6]$/u.test(tag)) return `\n\n${'#'.repeat(Number(tag[1]))} ${content.trim()}\n\n`;
      if (tag === 'P' || tag === 'DIV' || tag === 'SECTION') return content.trim() ? `\n\n${content}\n\n` : '';
      if (tag === 'BLOCKQUOTE') return `\n\n${content.trim().split('\n').map((line) => `> ${line}`).join('\n')}\n\n`;
      if (tag === 'CODE') {
        const ticks = fence(content, 1);
        const padding = /^`|`$|^ .* $/u.test(content) ? ' ' : '';
        return `${ticks}${padding}${content}${padding}${ticks}`;
      }
      if (tag === 'STRONG' || tag === 'B') return `**${content}**`;
      if (tag === 'EM' || tag === 'I') return `*${content}*`;
      if (tag === 'DEL' || tag === 'S') return `~~${content}~~`;
      return content;
    }

    const result = output(root).trim();
    return incomplete ? null : result;
  }

  const { operation, args = {}, token, selectors: manifest } = payload;
  const S = manifest?.selectors ?? {
    modeButton: 'button.input-area-switch,bard-mode-switcher .in-header gem-button button[aria-label^="打开模式选择器"],bard-mode-switcher .in-header gem-button button[aria-label^="Open mode picker"]',
    editor: 'rich-textarea .ql-editor[contenteditable="true"], .ql-editor[role="textbox"][contenteditable="true"]',
    modelResponse: 'model-response',
    userQuery: 'user-query',
    queryText: '.query-text',
    queryTextLine: 'p.query-text-line',
    overlayRadio: '.cdk-overlay-pane [role="menuitemradio"]',
    overlayMenuItem: '.cdk-overlay-pane [role="menuitem"]',
    signedOutTargets: 'a[href^="https://accounts.google.com"],button',
    tempEnable: 'button[aria-label="开启临时对话"],button[aria-label="Turn on temporary chat" i]',
    tempDisable: 'button[aria-label="关闭临时对话"],button[aria-label="Turn off temporary chat" i]',
    tempHeader: 'infinite-scroller.chat-history div.temporary-chat-header > span.info-text',
    taskSegmentedButtons: 'gem-segmented-button button',
    permissionCards: '[role="alertdialog"],mcp-tool-call,tool-call-confirmation,tool-approval-card,[data-test-id*="tool-call"],[data-test-id*="tool-approval"],[data-test-id*="permission-request"],[data-test-id*="selected-tool"],.selected-tool-chip,[role="dialog"] button',
    modelResponseButtons: 'model-response button',
    banners: '[role="alert"],.error-message,mat-snack-bar-container,mat-mdc-snack-bar-container',
    sendButton: 'button[aria-label="Send"],button[aria-label="Send message"],button[aria-label="发送"],button.send-button',
    stopButton: 'button[aria-label="Stop"],button[aria-label="Stop response"],button[aria-label="停止"],button[aria-label="停止生成"],button[aria-label="停止回答"],button.stop-button,.stop-icon',
    completeActions: 'button[aria-label="复制"],button[aria-label="Copy"],button[aria-label="答得好"],button[aria-label="Good response"],button[data-test-id="copy-button"]',
    completeActionExclusions: 'message-content,code-block,[data-testid="code-block"],pre,model-thoughts',
    responseMarkdown: 'message-content .markdown',
    nestedMarkdownExclusions: '.markdown .markdown,model-thoughts,thinking-process,.thoughts-container,[data-test-id*="thought"],[data-test-id*="thinking"]',
    excludedMarkdown: null,
    thoughtsContainer: 'model-thoughts .markdown,model-thoughts,thinking-process .markdown,.thoughts-container .markdown,[data-test-id*="thought"] .markdown,[data-test-id*="thinking"] .markdown',
    thoughtsExcluded: 'button,svg,mat-icon,[role="button"],script,style,[aria-hidden="true"],.code-block-decoration,.code-block-actions',
  };
  const R = manifest?.regex ?? {};
  const rx = (key, fallback, flags = 'iu') => new RegExp(R[key] ?? fallback, flags);

  const requestDocument = Symbol.for(`gw-mcp-${token}`);
  const error = (label, detail) => (detail ? { error: label, detail } : { error: label });
  if (operation === 'ready' && location.href === `about:blank#gw-mcp-${token}`) return { ready: false };
  if (location.origin === 'https://accounts.google.com') return error('not_authenticated');
  const path = location.pathname;
  const scoped = document[requestDocument];
  const expectedAppPath = (typeof args.appPath === 'string' && /^\/(?:u\/[0-9]\/)?app$/u.test(args.appPath))
    ? args.appPath
    : '/app';
  const threadPathPattern = new RegExp(`^${expectedAppPath.replace(/\//gu, '\\/')}\\/[a-zA-Z0-9_-]{8,128}$`, 'u');
  const isThreadPath = threadPathPattern.test(path);
  const newThread = operation === 'state' && (scoped?.task || scoped?.regular) && scoped.sent.length === 1 && isThreadPath;
  const boundRegularThread = Boolean(scoped?.regular && scoped.thread === path && isThreadPath);
  const sessionThread = Boolean(args.sessionPath && path === args.sessionPath && isThreadPath);
  if (location.origin === 'https://www.google.com' && path.startsWith('/sorry/')) return error('web_limit');
  if (args.sessionPath && !sessionThread) {
    if (operation === 'ready' && args.recoveryReadback === true && location.origin === 'https://gemini.google.com'
        && path === expectedAppPath && !location.search && !location.hash && threadPathPattern.test(args.sessionPath)) {
      return error('web_idle', 'thread_not_persisted');
    }
    return error('unsafe_page');
  }
  if (scoped?.thread && scoped.thread !== path) return error('unsafe_page');
  if (location.origin !== 'https://gemini.google.com' || (path !== expectedAppPath && !newThread && !sessionThread && !boundRegularThread) || location.search || location.hash) {
    return error('unsafe_page');
  }
  if (operation !== 'ready' && operation !== 'probe-ui' && !scoped) return error('unsafe_page');

  function visible(element) {
    if (!element?.isConnected || !element.getClientRects().length) return false;
    for (let current = element; current; current = current.parentElement) {
      const css = getComputedStyle(current);
      if (current.hidden || current.getAttribute('aria-hidden') === 'true'
          || css.display === 'none' || css.visibility === 'hidden' || css.visibility === 'collapse' || css.opacity === '0') {
        return false;
      }
    }
    return true;
  }
  function viewportInfo() {
    return {
      w: Math.round(window.innerWidth || 0),
      h: Math.round(window.innerHeight || 0),
      dpr: Number(window.devicePixelRatio || 1),
      mobile: Boolean(document.querySelector('.is-mobile')),
    };
  }
  const all = (selector, scope = document) => Array.from(scope.querySelectorAll(selector)).filter(visible);
  function unique(selector) {
    const matches = all(selector);
    return matches.length === 1 ? matches[0] : null;
  }
  const modeButtons = all(S.modeButton);
  const button = modeButtons.length === 1 ? modeButtons[0] : null;
  const editor = unique(S.editor);
  const responses = Array.from(document.querySelectorAll(S.modelResponse));
  const queryNodes = document.querySelectorAll(S.userQuery);
  const queries = queryNodes.length;

  function recordedQueryText(turn) {
    const baseOffset = scoped?.baseQueries ?? 0;
    const roots = queryNodes[baseOffset + turn]?.querySelectorAll(S.queryText);
    if (roots?.length > 1) return { ambiguous: true };
    const root = roots?.[0];
    if (!root) return null;
    const classicLines = root.querySelectorAll('p.query-text-line');
    if (classicLines.length) {
      return { text: Array.from(classicLines, (line) => line.textContent).join('\n'), layout: 'classic' };
    }
    const lines = root.querySelectorAll(S.queryTextLine);
    if (lines.length) {
      return { text: Array.from(lines, (line) => (line.textContent === '\u00a0' ? '' : line.textContent)).join('\n'), layout: 'lines' };
    }
    return { text: (root.innerText || root.textContent || '').replace(/\r\n/gu, '\n'), layout: 'fallback' };
  }

  function recordedQueryMatches(turn) {
    const observed = recordedQueryText(turn);
    if (!observed) return null;
    if (observed.ambiguous) return false;
    const expected = scoped.sent[turn];
    const pinned = scoped.regularQueries?.[turn];
    if (pinned !== undefined && observed.text !== pinned) return false;
    // Quill submits the full draft, but Gemini omits a final empty paragraph in the echo.
    if (observed.layout === 'classic') return observed.text === expected || observed.text + '\n' === expected;
    if (observed.layout === 'lines') return observed.text === expected || observed.text.trimEnd() === expected.trimEnd();
    return observed.text.trim() ? observed.text.trim() === expected.trim() : null;
  }

  function prefixMatches(turn) {
    for (let index = 0; index < turn; index += 1) {
      if (recordedQueryMatches(index) !== true) return false;
    }
    return true;
  }

  function isQuillEditor() {
    return Boolean(editor && editor.classList.contains('ql-editor'));
  }

  function editorText() {
    if (!editor) return null;
    const paragraphs = Array.from(editor.children);
    if (paragraphs.length === editor.childNodes.length && paragraphs.every((child) => child.tagName === 'P')) {
      return paragraphs.map((child) => child.textContent).join('\n');
    }
    if (isQuillEditor()) return null;
    if (paragraphs.length === editor.childNodes.length && paragraphs.every((child) => child.tagName === 'P' || child.tagName === 'DIV')) {
      return paragraphs.map((child) => child.textContent).join('\n');
    }
    return (editor.innerText ?? '').replace(/\r\n/gu, '\n').replace(/\n$/u, '');
  }

  function replaceEditor(text, inputType) {
    const fragment = document.createDocumentFragment();
    for (const line of text.split('\n')) {
      const paragraph = document.createElement('p');
      if (line) paragraph.textContent = line;
      else paragraph.append(document.createElement('br'));
      fragment.append(paragraph);
    }
    editor.replaceChildren(fragment);
    editor.classList.toggle('ql-blank', !text);
    editor.dispatchEvent(new InputEvent('input', { bubbles: true, composed: true, inputType }));
    editor.dispatchEvent(new Event('change', { bubbles: true }));
  }

  if (operation === 'clear-draft') {
    const draft = scoped.draft;
    if (!draft || draft.editor !== editor || draft.path !== path || draft.turn !== queries
        || draft.turn !== responses.length || editorText() !== draft.text) return { cleared: false };
    delete scoped.draft;
    if (isQuillEditor()) {
      replaceEditor('', 'deleteContentBackward');
    } else {
      editor.focus();
      try {
        document.execCommand('selectAll', false, null);
        document.execCommand('delete', false, null);
      } catch {}
      if (editor.textContent) replaceEditor('', 'deleteContentBackward');
    }
    return { cleared: true };
  }

  const radios = all(S.overlayRadio);
  const options = radios.map((element) => ({ element, option: readMenuOption(element.innerText, manifest) }));
  const label = (element) => (element.getAttribute('aria-label') || element.innerText || '').trim();
  const enabled = (element) => element && !element.disabled && element.getAttribute('aria-disabled') !== 'true';
  const signedOutRe = rx('signedOut', '^(?:Sign in|登录|登入)$');
  const signedOutHrefSel = 'a[href^="https://accounts.google.com/ServiceLogin"],a[href^="https://accounts.google.com/v3/signin"]';
  const accountAvatarSel = 'a[href^="https://accounts.google.com/SignOutOptions"],a[aria-label*="Google Account" i],a[aria-label*="Google 账号"],button[aria-label*="Google Account" i],button[aria-label*="Google 账号"]';
  const signedOut = () => all(signedOutHrefSel).length > 0
    || all(S.signedOutTargets).some((element) => signedOutRe.test(label(element)));

  const tempHeaderRe = rx('tempHeader', '^(?:临时对话|Temporary chat)$');
  function temporaryMode() {
    const enable = all(S.tempEnable);
    const disable = all(S.tempDisable);
    const headers = all(S.tempHeader);
    const conflict = enable.length > 1 || disable.length > 1 || headers.length > 1
      || disable.some((element) => element.getAttribute('aria-pressed') === 'false')
      || Boolean(enable.length && (disable.length || headers.length));
    return {
      conflict,
      enable: enable[0],
      disable: disable[0],
      composer: !conflict && disable.length === 1,
      history: !conflict && headers.length === 1 && tempHeaderRe.test(headers[0].innerText.trim()),
    };
  }

  const taskBtnRe = rx('taskButton', '^(?:任务|Tasks?)$');
  const chatBtnRe = rx('chatButton', '^(?:对话|Chats?)$');
  function taskPicker() {
    const modes = all(S.taskSegmentedButtons);
    const task = modes.filter(e => taskBtnRe.test(label(e)));
    const chat = modes.filter(e => chatBtnRe.test(label(e)));
    if (task.length !== 1 || chat.length !== 1 || !enabled(task[0])) return {};
    const pressed = e => e.getAttribute('aria-pressed');
    return {
      active: pressed(task[0]) === 'true' && pressed(chat[0]) === 'false',
      switchToTask: pressed(task[0]) === 'false' && pressed(chat[0]) === 'true' ? task[0] : null,
    };
  }

  if (operation === 'probe-ui') {
    const mode = temporaryMode();
    const tp = taskPicker();
    const isSignedOut = signedOut();
    const hasAccountAvatar = all(accountAvatarSel).length > 0;
    return {
      authenticated: !isSignedOut,
      signedOut: isSignedOut,
      hasAccountAvatar,
      readyComplete: document.readyState === 'complete',
      hasModeButton: Boolean(button),
      hasEditor: Boolean(editor),
      hasTemporaryToggle: Boolean(mode.enable || mode.composer),
      hasTaskPicker: Boolean(tp.active || tp.switchToTask),
      modeButtonText: (button?.innerText ?? '').trim(),
      models: options.filter(({ element, option }) => enabled(element) && option?.group === 'model').map(({ option }) => option.value),
      path,
      viewport: viewportInfo(),
    };
  }

  const approvalLabels = rx('approvalLabels', '^(?:Approve|Allow|Allow once|Always allow|Run tool|批准|允许|仅允许一次|始终允许|运行工具)$');
  const permissionCards = all(S.permissionCards);
  if (permissionCards.some((element) => element.tagName !== 'BUTTON' || approvalLabels.test(label(element)))
      || all(S.modelResponseButtons).some((element) => approvalLabels.test(label(element)))) return error('unsafe_ui');

  const banners = all(S.banners);
  const genericError = rx('genericError', '(?:something went wrong|try again later|rate limit|reached your (?:usage )?limit|quota exceeded|unable to load|network error|response was blocked|出了点问题|发生错误|稍后再试|重试可能有效|达到.{0,12}上限|发生了错误|遇到.{0,8}问题|网络错误)');
  const bodyError = rx('bodyError', '(?:something went wrong|(?:please\\s+)?try again later|unable to load|network error|出了点问题|发生错误|发生了错误|请?稍后再试|重试可能有效|网络错误)');
  const rateLimitRe = rx('rateLimitError', 'rate limit|reached your (?:usage )?limit|quota exceeded|达到.{0,12}上限');
  const blockedRe = rx('blockedError', 'response was blocked');
  const networkRe = rx('networkError', 'network error|unable to load|网络错误');
  function webFailure(message, fallback) {
    if (rateLimitRe.test(message)) return error('web_limit', 'banner_rate_limit');
    if (blockedRe.test(message)) return error('web_blocked', 'banner_blocked');
    if (networkRe.test(message)) return error('web_network', 'banner_network');
    return error(fallback, 'banner_generic');
  }
  const failures = banners.filter(element => genericError.test(element.innerText))
    .map(element => webFailure(element.innerText, 'web_banner'));
  const permanent = failures.find(item => item.error === 'web_limit' || item.error === 'web_blocked');
  const banner = permanent ?? failures[0];
  if (banner && operation !== 'state') return banner;

  if (operation === 'ready') {
    if (!sessionThread && (responses.length || queries)) return error('fresh_chat_required');
    if (signedOut()) return { ready: false, login: document.readyState === 'complete' };
    if (sessionThread && (document.readyState !== 'complete' || !queries || queries !== responses.length || all(S.stopButton).length)) return { ready: false };
    if (!button || !editor) return { ready: false, viewport: viewportInfo() };
    if (editor.textContent) return error('fresh_chat_required');
    document[requestDocument] = {
      sent: [],
      session: sessionThread,
      thread: sessionThread ? path : null,
      baseQueries: sessionThread ? queries : 0,
      baseResponses: sessionThread ? responses.length : 0,
    };
    return { ready: true, responses: responses.length, queries, path, viewport: viewportInfo() };
  }

  if (operation === 'task') {
    if (signedOut()) return error('not_authenticated');
    if (queries || responses.length || !editor || editor.textContent) return error('fresh_chat_required');
    const mode = taskPicker();
    if (mode.active) scoped.task = true;
    else if (mode.switchToTask && !scoped.taskRequested) {
      scoped.taskRequested = true;
      mode.switchToTask.click();
    }
    return { active: !!mode.active };
  }

  if (operation === 'temporary') {
    if (signedOut()) return error('not_authenticated');
    if (queries || responses.length || !editor || editor.textContent) return error('fresh_chat_required');
    const mode = temporaryMode();
    if (mode.composer) {
      scoped.temporary = true;
      return { active: true };
    }
    if (!mode.conflict && !scoped.temporaryRequested && enabled(mode.enable)) {
      scoped.temporaryRequested = true;
      mode.enable.click();
    }
    return { active: false };
  }

  if (operation === 'regular') {
    if (signedOut()) return error('not_authenticated');
    if (path !== expectedAppPath || queries || responses.length || !editor || editor.textContent
        || scoped.session || scoped.task || taskPicker().active) return error('fresh_chat_required');
    const mode = temporaryMode();
    if (!mode.conflict && enabled(mode.enable) && !mode.composer && !mode.history) {
      scoped.regular = true;
      scoped.regularInitialPicker = {
        text: stripIconLines(button?.innerText ?? '').join('\n').trim(),
        accessible: button?.getAttribute('aria-label') ?? '',
      };
      return { active: true };
    }
    if (!mode.conflict && mode.composer && !mode.history && !scoped.regularRequested && enabled(mode.disable)) {
      scoped.regularRequested = true;
      mode.disable.click();
    }
    return { active: false };
  }

  if (operation === 'regular-readback') {
    // A fresh, already loaded session is read only until every submitted prompt is matched.
    const prompts = args.prompts;
    if (!scoped.session || !sessionThread || !Array.isArray(prompts) || !prompts.length
        || !Array.isArray(args.queryTexts) || args.queryTexts.length !== prompts.length
        || args.queryTexts.some(text => typeof text !== 'string') || taskPicker().active
        || prompts.some(prompt => typeof prompt !== 'string') || queries !== prompts.length
        || responses.length !== prompts.length || all(S.stopButton).length || !editor || editor.textContent) return error('unsafe_page');
    scoped.sent = prompts.slice();
    scoped.baseQueries = 0;
    scoped.baseResponses = 0;
    if (!prefixMatches(prompts.length) || prompts.some((_, i) => recordedQueryText(i)?.text !== args.queryTexts[i])) return error('prompt_mismatch');
    scoped.regular = true;
    scoped.regularQueries = args.queryTexts.slice();
    scoped.regularPickerRecovered = true;
    return { confirmed: true };
  }

  // A locked model still appears as an enabled radio. Its upgrade dialog replaces the menu.
  if ((operation === 'open-menu' || operation === 'menu') && all('.cdk-overlay-pane').some(e => /^(?:解锁|Unlock)\s*(?:Carbon|Neon|Helium|Hydrogen|氦)\s*$/imu.test(e.innerText)
        && /^(?:升级|Upgrade)$/imu.test(e.innerText))) return error('model_upgrade_required');
  if (operation === 'open-menu') {
    if (!enabled(button) || radios.length || all(S.overlayMenuItem).length) return { clicked: false };
    button.click();
    return { clicked: true };
  }
  if (operation === 'menu') {
    const group = (name) => options.filter(({ element, option }) => enabled(element) && option?.group === name)
      .map(({ element, option }) => [option.value, element.getAttribute('aria-checked') === 'true']);
    return { models: group('model'), efforts: group('effort') };
  }
  const thinkingMenuRe = rx('thinkingMenu', '^(?:思考等级|Thinking level)(?:\\b|\\s|$)');
  if (operation === 'model' || operation === 'effort' || operation === 'effort-menu') {
    if (scoped.regular && scoped.sent.length && operation !== 'effort-menu') return { clicked: false };
    const choices = operation === 'effort-menu'
      ? all(S.overlayMenuItem).filter((item) => stripIconLines(item.innerText).some((line) => thinkingMenuRe.test(line)))
      : options.filter(({ option }) => option?.group === operation && option.value === args.value).map(({ element }) => element);
    if (choices.length > 1) return { clicked: false };
    if (!enabled(choices[0])) return { clicked: false };
    choices[0].click();
    return { clicked: true };
  }

  const modeHeaderRe = rx('modeButtonHeader', '^(?:Gemini)?\\s*(?:4\\s+)?(Carbon|Neon|Hydrogen|Helium|氦)\\s*([中高低]|Low|Medium|High)?$', 'u');
  const autoHeaderRe = rx('autoOption', '^(?:Auto|自动)$');
  function automaticSelection(text) {
    return autoHeaderRe.test(text.trim().replace(/^Gemini\s+/iu, ''));
  }
  function readSelectionHeader(text) {
    if (automaticSelection(text)) return { model: 'gemini-auto', effort: 'auto' };
    const header = modeHeaderRe.exec(text);
    if (header) {
      return { model: modelId(header[1]), effort: header[2] ? readMenuOption(header[2], manifest)?.value : null };
    }
    const tokens = text.split(/\s+/u).filter(Boolean);
    if (tokens.length > 1 && (tokens[0] === '4' || /^Gemini$/iu.test(tokens[0]))) tokens.shift();
    const [model, effort, unexpected] = tokens;
    const id = modelId(model);
    if (unexpected || !['gemini-4-carbon', 'gemini-4-neon', 'gemini-4-hydrogen'].includes(id)) return null;
    const shown = effort ? readMenuOption(effort, manifest)?.value : null;
    return effort && !shown ? null : { model: id, effort: shown };
  }
  function matchesSelectionHeader(text) {
    const selected = readSelectionHeader(text);
    if (!selected || selected.model !== args.model) return false;
    if (scoped.task) return !selected.effort && args.effort === 'default';
    return (selected.effort ?? 'low') === args.effort;
  }
  const buttonLabel = stripIconLines(button?.innerText ?? '').join('\n').trim();
  const accessibleLabel = button?.getAttribute('aria-label') ?? '';
  const selectedText = aria => /^(?:已选模型：|Selected model:\s*)(.*)$/iu.exec(aria.replace(/\s+/gu, ' '))?.[1].trim();
  const selectedLabel = selectedText(accessibleLabel);
  function fixedPickerPair(text, accessible) {
    const a = readSelectionHeader(text);
    const b = readSelectionHeader(selectedText(accessible) ?? /^打开模式选择器，当前模式为“(.+)”$/u.exec(accessible)?.[1] ?? '');
    if (!a || !b || a.model === 'gemini-auto' || a.model !== b.model || (a.effort ?? 'low') !== (b.effort ?? 'low')) return null;
    return `${a.model}/${a.effort ?? 'low'}`;
  }
  function selectionOnButton() {
    if (accessibleLabel.startsWith('打开模式选择器')
        && accessibleLabel.replace(/\s/gu, '') !== `打开模式选择器，当前模式为“${buttonLabel.replace(/\s/gu, '')}”`) return false;
    return matchesSelectionHeader(buttonLabel) && (selectedLabel === undefined || matchesSelectionHeader(selectedLabel));
  }
  function explicitSelectionConflict() {
    return [buttonLabel, selectedLabel ?? ''].some(label => {
      const selected = readSelectionHeader(label);
      return selected && (selected.model !== args.model || (selected.effort && selected.effort !== args.effort));
    });
  }
  function selectionMismatch() {
    return error('selection_mismatch', automaticSelection(buttonLabel) || automaticSelection(selectedLabel ?? '') ? 'selected_model_auto'
      : scoped.regular ? (modeButtons.length > 1 ? 'selector_ambiguous' : 'selector_mismatch') : undefined);
  }

  if (operation === 'verify-selection') {
    const overlayOpen = radios.length > 0 || all(S.overlayMenuItem).length > 0;
    return {
      ok: Boolean(button && !overlayOpen && selectionOnButton()),
      overlayOpen,
      buttonText: (button?.innerText ?? '').trim(),
      viewport: viewportInfo(),
    };
  }

  if (operation === 'close-overlay') {
    const backdrop = all('.cdk-overlay-backdrop')[0];
    if (backdrop) {
      backdrop.click();
      return { clicked: true };
    }
    const safeArea = all('main, rich-textarea, .input-area')[0];
    if (safeArea) {
      safeArea.click();
      return { clicked: true };
    }
    return { clicked: false };
  }

  if (operation === 'attach-file') {
    if (signedOut()) return error('not_authenticated');
    const inp = document.querySelector('uploader input[type="file"][accept*=".txt"]')
      || document.querySelector('images-files-uploader input[type="file"][accept*=".txt"]')
      || document.querySelector('input[type="file"][accept*=".txt"]')
      || Array.from(document.querySelectorAll('input[type="file"]')).find((el) => {
        const acc = (el.getAttribute('accept') || '').trim();
        return !acc || acc.includes('.txt') || acc.includes('text/plain') || acc.includes('*/*');
      });
    if (!inp) return { ok: false, reason: 'no_file_input' };
    try {
      const dt = new DataTransfer();
      const file = new File([String(args.content ?? '')], String(args.filename || 'context.txt'), {
        type: 'text/plain;charset=utf-8',
      });
      dt.items.add(file);
      inp.files = dt.files;
      inp.dispatchEvent(new Event('change', { bubbles: true }));
      return { ok: true };
    } catch (e) {
      return { ok: false, reason: String(e?.message || e) };
    }
  }

  if (operation === 'attach-status') {
    const stem = String(args.stem || '');
    const wrap = document.querySelector('.attachment-preview-wrapper');
    const text = (wrap?.innerText ?? '').trim();
    const rawText = (wrap?.textContent ?? '').trim();
    const removeBtns = stem
      ? Array.from(document.querySelectorAll('button[aria-label]'))
          .filter((b) => b.isConnected && (b.getAttribute('aria-label') || '').includes(stem))
      : [];
    const closeMatched = removeBtns.length > 0;
    const descMatched = stem
      ? Array.from(document.querySelectorAll('[id^="cdk-describedby-message"]'))
          .some((el) => (el.textContent || '').includes(stem))
      : false;
    const chip = removeBtns[0]?.parentElement?.parentElement || removeBtns[0]?.parentElement;
    const uploading = wrap
      ? (all('mat-spinner,mat-progress-spinner,mat-progress-bar,[role="progressbar"]', wrap).length > 0
        || Boolean(wrap.querySelector('.gem-attachment-content.loading')))
      : (chip
        ? chip.querySelectorAll('mat-spinner,mat-progress-spinner,mat-progress-bar,[role="progressbar"]').length > 0
        : false);
    const attached = Boolean(stem && (
      (wrap && (text.includes(stem) || rawText.includes(stem) || descMatched))
      || closeMatched
    ));
    return { attached, uploading, text: text || (removeBtns[0]?.getAttribute('aria-label') ?? '') };
  }

  if (operation === 'clear-attachments') {
    const wrap = document.querySelector('.attachment-preview-wrapper');
    let removed = 0;
    if (wrap) {
      const btns = all(
        'button[aria-label*="Remove" i],button[aria-label*="移除"],button[aria-label*="Delete" i],button[aria-label*="删除"],button[aria-label*="Cancel" i],button[aria-label*="取消"],button[aria-label*="close" i],.gem-attachment-close-button button',
        wrap,
      );
      for (const b of btns) {
        b.click();
        removed += 1;
      }
    } else {
      const btns = Array.from(document.querySelectorAll('button[aria-label*="移除“"],button[aria-label*="Remove "]'));
      for (const b of btns) {
        b.click();
        removed += 1;
      }
    }
    return { removed };
  }

  if (operation === 'fill' || operation === 'send') {
    if (signedOut()) return error('not_authenticated');
    const expQ = (scoped.baseQueries ?? 0) + args.turn;
    const expR = (scoped.baseResponses ?? 0) + args.turn;
    if (queries !== expQ || responses.length !== expR || scoped.sent.length !== args.turn) return error('unsafe_page');
    if (!prefixMatches(args.turn)) return error('prompt_mismatch');
    const mode = temporaryMode();
    if (scoped.task) {
      if (args.turn !== 0 || !taskPicker().active || mode.composer || mode.history) return error('task_unavailable');
    } else if (scoped.regular) {
      if (mode.conflict || mode.composer || mode.history || taskPicker().active
          || (args.turn === 0 ? path !== expectedAppPath || !enabled(mode.enable) : !boundRegularThread)) return error('unsafe_page');
    } else if (!scoped.session && (!scoped.temporary || !(args.turn === 0 ? mode.composer : mode.history))) {
      return error('temporary_unavailable');
    }
    if (radios.length || all(S.overlayMenuItem).length) return error('unsafe_ui');
    if (!selectionOnButton()) return selectionMismatch();
    if (!editor) return error('prompt_mismatch');
    if (operation === 'fill') {
      if (editor.textContent) return error(scoped.task ? 'fresh_chat_required' : 'prompt_mismatch');
      scoped.draft = { editor, path, turn: queries, text: args.text };
      editor.focus();
      if (isQuillEditor()) {
        replaceEditor(args.text, 'insertText');
        return {};
      }
      try {
        const dt = new DataTransfer();
        dt.setData('text/plain', args.text);
        editor.dispatchEvent(new ClipboardEvent('paste', { bubbles: true, cancelable: true, clipboardData: dt }));
        return { pasted: true };
      } catch {}
      return { needsCdpInsert: true };
    }
    const currentText = editorText();
    const textMatches = isQuillEditor()
      ? currentText === args.text
      : (currentText === args.text || (typeof currentText === 'string' && currentText.trimEnd() === String(args.text).trimEnd()));
    if (!textMatches) return error('prompt_mismatch');
    const send = all(S.sendButton);
    if (send.length > 1) return error('unsafe_ui');
    if (!enabled(send[0])) return { submitted: false };
    if (scoped.regular) {
      scoped.regularPickerDrift = null;
      scoped.regularPickerRecovered = false;
    }
    scoped.sent.push(args.text);
    send[0].click();
    return { submitted: true };
  }

  if (operation === 'state') {
    if (signedOut()) return error('not_authenticated');
    const mode = temporaryMode();
    if (scoped.regular && (mode.conflict || mode.composer || mode.history || taskPicker().active)) return error('unsafe_page');
    if (!scoped.task && !scoped.session && !scoped.regular && (!scoped.temporary || mode.enable || mode.conflict)) return error('temporary_unavailable');
    const selectionConfirmed = Boolean(button && selectionOnButton());
    if (permanent && !selectionConfirmed) return permanent;
    if (scoped.sent.length !== args.turn + 1) return error('unsafe_page');
    if (!prefixMatches(args.turn)) return error('prompt_mismatch');
    const expQ = (scoped.baseQueries ?? 0) + args.turn + 1;
    const expR = (scoped.baseResponses ?? 0) + args.turn + 1;
    const queryMatches = queries === expQ ? recordedQueryMatches(args.turn) : null;
    const generating = all(S.stopButton).length > 0;
    if (newThread && (scoped.regular || queryMatches)) {
      if (scoped.regular && !scoped.thread) scoped.regularThreadObservedAt = Date.now();
      scoped.thread = path;
    }
    // The new conversation may briefly unmount or partially repaint the model selector during a route change.
    // Observe the same submitted turn, but expose no answer until the selector is visible again.
    if (scoped.regular && scoped.thread && queryMatches === true) {
      const pinned = scoped.regularQueries ??= [];
      pinned[args.turn] ??= recordedQueryText(args.turn).text;
    }
    if (scoped.regular && queryMatches === false) return error('prompt_mismatch');
    const initialPair = scoped.regularInitialPicker && fixedPickerPair(scoped.regularInitialPicker.text, scoped.regularInitialPicker.accessible);
    const shown = scoped.regular && !selectionConfirmed && fixedPickerPair(buttonLabel, accessibleLabel);
    const initialRepaint = args.turn === 0 && shown === initialPair && Date.now() - scoped.regularThreadObservedAt <= 12000;
    const lateRepaint = !generating && shown && (shown === initialPair || shown.endsWith('/' + args.effort));
    // A late fixed-model repaint can first appear when the stop button disappears.
    // Quarantine one consistent pair until the requested radios and saved turn are verified.
    const hydratingPicker = !!(scoped.regular && scoped.thread && queryMatches === true
      && !scoped.regularPickerRecovered && args.model !== 'gemini-auto' && shown && shown !== args.model + '/' + args.effort
      && (scoped.regularPickerDrift ? scoped.regularPickerDrift === shown
        : initialRepaint || lateRepaint));
    if (hydratingPicker) scoped.regularPickerDrift = shown;
    if (selectionConfirmed && scoped.regularPickerDrift) scoped.regularPickerRecovered = true;
    const selectionPending = Boolean(scoped.regular && !selectionConfirmed && modeButtons.length <= 1 && (!explicitSelectionConflict() || hydratingPicker));
    const hoverRect = selectionPending ? editor?.getBoundingClientRect?.() : null;
    const selectorHover = hoverRect && hoverRect.width > 0 && hoverRect.height > 0
      && hoverRect.x + hoverRect.width / 2 >= 0 && hoverRect.x + hoverRect.width / 2 < window.innerWidth
      && hoverRect.y + hoverRect.height / 2 >= 0 && hoverRect.y + hoverRect.height / 2 < window.innerHeight
      ? { x: hoverRect.x + hoverRect.width / 2, y: hoverRect.y + hoverRect.height / 2 } : null;
    // A visible server limit or block may accompany a reset of the model picker.
    if (!selectionPending && !selectionConfirmed) return permanent ?? selectionMismatch();
    const taskPermRe = rx('taskPermissionLabels', '^(?:接管|允许|始终允许|仅允许一次|Take control|Allow|Always allow|Allow once)$');
    if (scoped.task && all('button').some(e => taskPermRe.test(label(e)))) return error('task_permission');
    const verified = scoped.task || scoped.regular ? Boolean(scoped.thread) : (scoped.session ? true : mode.history);
    if (banner && queryMatches === false) return error('prompt_mismatch');
    const latest = responses.length === expR ? responses.at(-1) : null;
    const responseComplete = verified && !generating && queryMatches === true && responses.length === expR
      && Boolean(latest && all(S.completeActions, latest)
        .some((element) => !element.closest(S.completeActionExclusions)));
    const complete = !selectionPending && responseComplete;
    const readbackNeeded = hydratingPicker && responseComplete;
    if (banner && (permanent || (!complete && !(generating && queryMatches && (mode.history || scoped.session || (scoped.regular && verified)))))) return banner;

    // Render body both on complete AND incrementally while streaming when latest response exists.
    const shouldRenderBody = readbackNeeded || (!selectionPending && (complete || (!scoped.regular && Boolean(args.streaming) && verified && queryMatches === true && Boolean(latest))));
    const mdNodes = latest ? all(S.responseMarkdown, latest)
      .filter((element) => !element.closest(S.nestedMarkdownExclusions)) : [];
    let effectiveRoots = mdNodes;
    if (!mdNodes.length && latest) {
      if (latest.matches(S.reactResponse ?? 'section[data-test-id="model-response"]')) {
        // In the React UI the answer is a single direct sibling before the action toolbar.
        // The disclaimer follows the toolbar and must never be included in the answer.
        const bars = all(S.responseActionBar ?? '[data-testid="chat-response-action-bar"][role="toolbar"]', latest)
          .filter((element) => element.parentElement === latest);
        const candidate = bars.length === 1 ? bars[0].previousElementSibling : null;
        if (candidate === latest.firstElementChild && candidate?.tagName === 'DIV' && visible(candidate)) {
          effectiveRoots = [candidate];
        }
      } else {
        effectiveRoots = [latest];
      }
    }
    const roots = shouldRenderBody ? effectiveRoots : [];
    const renderedRoots = roots.map((root) => renderMarkdown(root, visible, S.excludedMarkdown));
    const renderedBody = renderedRoots.includes(null) ? '' : renderedRoots.filter(Boolean).join('\n\n');
    const body = selectionPending ? '' : renderedBody;

    let thoughts = '';
    if ((scoped.regular ? complete || readbackNeeded : !selectionPending) && args.includeThoughts && latest && S.thoughtsContainer) {
      const tRoots = all(S.thoughtsContainer, latest).filter((el, idx, arr) => !arr.some((other, oi) => oi !== idx && other.contains(el)));
      thoughts = tRoots.map((root) => renderMarkdown(root, visible, S.thoughtsExcluded)).filter(Boolean).join('\n\n');
    }

    if (complete) {
      const knownFailure = rx('knownFailure', '^(?:I encountered an error doing what you asked\\.|I seem to be encountering an error\\.|I[\'’]m having a hard time fulfilling your request\\.|抱歉[，, ]?我(?:无法|不能)(?:帮助|完成|处理|回答)|I (?:can[\'’]t|cannot|am unable to) (?:assist with|help with|fulfill) (?:that|this request)\\b)');
      const knownGeneration = rx('knownGeneration', '^(?:I encountered|I seem|I[\'’]m having)');
      if (knownFailure.test(body)) {
        if (knownGeneration.test(body)) {
          const detail = /^I encountered/iu.test(body)
            ? 'gen_encountered_error'
            : (/^I seem/iu.test(body) ? 'gen_seem_error' : 'gen_hard_time');
          return error('web_generation', detail);
        }
        return error('web_refusal', 'model_refusal');
      }
      // Error text quoted in an answer (including JSON) is ordinary content.
      if (body.length < 260 && bodyError.test(body)
          && !body.replace(rx('bodyError', bodyError.source, 'giu'), '').replace(/[\s.!。！,，]+/gu, '')) {
        if (networkRe.test(body)) return error('web_network', 'body_network');
        return error('web_error', 'body_generic');
      }
    }
    const mdLen = mdNodes.length
      ? mdNodes.reduce((n, el) => n + (el.textContent || '').trim().length, 0)
      : (shouldRenderBody ? body.length : effectiveRoots.reduce((n, root) => n + (renderMarkdown(root, visible, S.excludedMarkdown) ?? '').length, 0));
    const thoughtLen = (latest && S.thoughtsContainer)
      ? all(S.thoughtsContainer, latest)
          .filter((el, idx, arr) => !arr.some((other, oi) => oi !== idx && other.contains(el)))
          .reduce((n, el) => n + (el.textContent || '').trim().length, 0)
      : 0;
    const thoughtRawChars = (latest && S.thoughtsContainer)
      ? Array.from(latest.querySelectorAll(S.thoughtsContainer))
          .filter((el, idx, arr) => !arr.some((other, oi) => oi !== idx && other.contains(el)))
          .reduce((n, el) => n + (el.textContent || '').trim().length, 0)
      : 0;
    const liveChars = mdLen + thoughtLen;
    return {
      path: scoped.task ? '/app' : (path === expectedAppPath ? '/app' : path),
      thread: scoped.thread || (isThreadPath ? path : null),
      task: !!scoped.task,
      queries: queries - (scoped.baseQueries ?? 0),
      responses: responses.length - (scoped.baseResponses ?? 0),
      complete,
      selectionPending,
      hydratingPicker,
      regularPickerDrift: Boolean(scoped.regularPickerDrift),
      selectorHover,
      generating,
      body,
      thoughts: selectionPending ? '' : thoughts,
      readbackNeeded,
      candidateBody: readbackNeeded ? renderedBody : '',
      candidateThoughts: readbackNeeded ? thoughts : '',
      candidateQueries: readbackNeeded ? scoped.sent.map((_, i) => recordedQueryText(i)?.text ?? null) : [],
      queryTexts: args.needQuerySnapshot && scoped.regular && queryMatches === true ? scoped.sent.map((_, i) => recordedQueryText(i)?.text ?? null) : [],
      liveChars,
      thoughtRawChars,
      queryMatches,
      temporary: mode.history,
      viewport: viewportInfo(),
    };
  }
  return error('internal_error');
})
