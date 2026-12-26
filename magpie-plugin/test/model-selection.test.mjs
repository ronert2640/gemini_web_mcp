import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const page = readFileSync(new URL('../../rust/assets/page.js', import.meta.url), 'utf8');
const manifest = JSON.parse(readFileSync(new URL('../../rust/assets/selectors.json', import.meta.url), 'utf8'));

// The December 22 menu recording has descriptions and icon ligatures on separate lines.
// Run the production page IIFE against those labels, including its normal selection guard.
function fixture(buttonText, ariaLabel, labels = []) {
  const element = (innerText, attributes = {}) => ({
    innerText, textContent: innerText, isConnected: true, getClientRects: () => [{}],
    getAttribute: (name) => attributes[name] ?? null,
    click() { this.clicked = true; },
  });
  const buttonAttributes = { 'aria-label': ariaLabel };
  const button = element(buttonText, buttonAttributes);
  const editor = element('');
  editor.focus = () => {};
  const rows = labels.map(([label, checked, disabled]) => element(label, {
    'aria-checked': String(checked), 'aria-disabled': String(Boolean(disabled)),
  }));
  const selectors = new Map([
    [manifest.selectors.modeButton, [button]],
    [manifest.selectors.editor, [editor]],
    [manifest.selectors.overlayRadio, rows],
  ]);
  const document = {
    querySelectorAll: (selector) => selectors.get(selector) ?? [],
    querySelector: () => null,
    readyState: 'complete',
  };
  const context = {
    document, window: { innerWidth: 1280, innerHeight: 900, devicePixelRatio: 1 },
    location: { origin: 'https://gemini.google.com', pathname: '/app', search: '', hash: '' },
    getComputedStyle: () => ({}),
  };
  const call = (operation, args = {}) => {
    const payload = { operation, args, selectors: manifest, token: 'fixture' };
    return JSON.parse(JSON.stringify(runInNewContext(`${page}(${JSON.stringify(payload)})`, context)));
  };
  assert.equal(call('ready').ready, true);
  const scope = document[Symbol.for('gw-mcp-fixture')];
  return {
    call, rows, scope,
    setDraft(text) {
      Object.assign(editor, domNode('div', {}, [text]), { classList: { contains: () => false } });
      const send = element('Send');
      selectors.set(manifest.selectors.sendButton, [send]);
      return send;
    },
    setModeButtonCount(count) {
      selectors.set(manifest.selectors.modeButton, Array.from({ length: count }, () => button));
    },
    setResponse(response, { temporary = true, prompt = 'fixture prompt' } = {}) {
      const queryText = domNode('div', {}, [prompt]);
      const query = { querySelectorAll: (selector) => selector === manifest.selectors.queryText ? [queryText] : [] };
      selectors.set(manifest.selectors.userQuery, [query]);
      selectors.set(manifest.selectors.modelResponse, [response]);
      selectors.set(manifest.selectors.tempHeader, temporary ? [element('临时对话')] : []);
      if (temporary) scope.temporary = true;
      scope.sent.push(prompt);
      return queryText;
    },
    setOrdinaryChat() {
      selectors.set(manifest.selectors.tempEnable, [element('开启临时对话')]);
    },
    hideOrdinaryToggle() {
      selectors.set(manifest.selectors.tempEnable, []);
    },
    setPath(path) {
      context.location.pathname = path;
    },
    setGenerating(generating) {
      selectors.set(manifest.selectors.stopButton, generating ? [element('停止生成')] : []);
    },
    setOverlay(text) {
      selectors.set('.cdk-overlay-pane', [element(text)]);
    },
    setBanner(text) {
      selectors.set(manifest.selectors.banners, [element(text)]);
    },
    setButton(text, aria) {
      button.innerText = text;
      buttonAttributes['aria-label'] = aria;
    },
  };
}

// Minimal DOM fixture for the recorded React response structure. It implements the
// tag/attribute selectors exercised here; all text and expected markup are synthetic.
function domNode(tag, attributes = {}, contents = []) {
  const node = {
    nodeType: 1, tagName: tag.toUpperCase(), isConnected: true,
    getClientRects: () => [{}], getAttribute: (name) => attributes[name] ?? null,
    matches(selector) {
      return selector.split(',').some((part) => {
        part = part.trim();
        const parsed = /^([\w-]+)?((?:\[[\w-]+(?:="[^"]*"(?: i)?)?\])*)$/.exec(part);
        if (!parsed || (!parsed[1] && !parsed[2])) return false;
        if (parsed[1] && parsed[1].toUpperCase() !== this.tagName) return false;
        return [...parsed[2].matchAll(/\[([\w-]+)(?:="([^"]*)"( i)?)?\]/g)].every(([, key, value, insensitive]) => {
          const actual = this.getAttribute(key);
          return actual !== null && (value === undefined || (insensitive ? actual.toLowerCase() === value.toLowerCase() : actual === value));
        });
      });
    },
    closest(selector) {
      for (let current = this; current; current = current.parentElement) if (current.matches(selector)) return current;
      return null;
    },
    querySelectorAll(selector) {
      return this.children.flatMap((child) => [...(child.matches(selector) ? [child] : []), ...child.querySelectorAll(selector)]);
    },
    querySelector(selector) { return this.querySelectorAll(selector)[0] ?? null; },
    get firstElementChild() { return this.children[0] ?? null; },
    get previousElementSibling() {
      const siblings = this.parentElement?.children ?? [];
      return siblings[siblings.indexOf(this) - 1] ?? null;
    },
    get textContent() { return this.childNodes.map((child) => child.nodeType === 3 ? child.nodeValue : child.textContent).join(''); },
    get innerText() { return this.textContent; },
  };
  node.childNodes = contents.map((child) => typeof child === 'string' ? { nodeType: 3, nodeValue: child } : child);
  node.children = node.childNodes.filter((child) => child.nodeType === 1);
  node.children.forEach((child) => { child.parentElement = node; });
  return node;
}

function reactResponse(body = domNode('div', {}, ['expected reply']), extra = []) {
  const toolbar = domNode('div', { 'data-testid': 'chat-response-action-bar', role: 'toolbar' }, [
    domNode('button', { 'aria-label': '复制回答', 'data-testid': 'response-copy-button' }, ['content_copy']),
  ]);
  return domNode('section', { 'data-test-id': 'model-response', 'aria-label': 'Gemini' }, [
    body, ...extra, toolbar, domNode('p', {}, ['Gemini 是一款 AI 工具，其回答未必正确无误。']),
  ]);
}

const models = [
  ['Carbon', 'carbon', '代码和复杂工作'],
  ['Neon', 'neon', '更深入的分析'],
  ['氦', 'hydrogen', '日常帮助'],
];

test('December 22 model radio labels preserve the three public model IDs', () => {
  const labels = [['自动\n根据需求调整回答', true], ...models.map(([label, , description]) => [`${description}\n${label}`, false])];
  const { call, rows } = fixture('Gemini 自动\nkeyboard_arrow_down', '已选模型：自动', labels);
  assert.deepEqual(call('menu').models, [['auto', true], ...models.map(([, id]) => [`gemini-4-${id}`, false])]);
  for (const [index, [, id]] of models.entries()) {
    assert.equal(call('model', { value: `gemini-4-${id}` }).clicked, true);
    assert.equal(rows[index + 1].clicked, true);
  }
});

test('legacy numbered model radios and recorded thinking submenu labels still work', () => {
  const legacy = fixture('Gemini Hydrogen', 'Selected model: Hydrogen', [
    ['4 Carbon', false], ['4 Neon', false], ['check_small\n4 Hydrogen', true],
  ]);
  assert.deepEqual(legacy.call('menu').models, [
    ['gemini-4-carbon', false], ['gemini-4-neon', false], ['gemini-4-hydrogen', true],
  ]);
  const submenu = fixture('Gemini 氦', '已选模型：氦', [
    ['check_small\n低\n快速、高效', true], ['中\n深度适中', false], ['高\n超级详尽', false],
  ]);
  assert.deepEqual(submenu.call('menu'), { models: [], efforts: [['low', true], ['medium', false], ['high', false]] });
  assert.equal(submenu.call('effort', { value: 'medium' }).clicked, true);
  assert.equal(submenu.rows[1].clicked, true);
});

test('all recorded model and effort button combinations verify, including the legacy labels', () => {
  const variants = [...models, ['Helium', 'hydrogen'], ['4 Hydrogen', 'hydrogen'], ['4 Carbon', 'carbon'], ['4 Neon', 'neon']];
  for (const [label, id] of variants) {
    for (const [suffix, effort] of [['', 'low'], [' 低', 'low'], [' 中', 'medium'], [' 高', 'high'], [' High', 'high']]) {
      const { call } = fixture(`Gemini ${label}${suffix}\nkeyboard_arrow_down`, `已选模型：${label}${suffix}`);
      const args = { model: `gemini-4-${id}`, effort };
      assert.equal(call('verify-selection', args).ok, true, `${label}${suffix}`);
      assert.equal(call('verify-selection', { ...args, effort: effort === 'high' ? 'low' : 'high' }).ok, false);
      assert.equal(call('verify-selection', { ...args, model: id === 'neon' ? 'gemini-4-carbon' : 'gemini-4-neon' }).ok, false);
    }
  }
});

test('unknown, ambiguous and disabled radio labels cannot be selected', () => {
  const { call, rows } = fixture('Gemini 自动', '已选模型：自动', [
    ['Carbon preview', false], ['Carbon\nNeon', false], ['Neon', false, true], ['Helium', false], ['氦', false],
  ]);
  for (const id of ['carbon', 'neon', 'hydrogen']) {
    assert.equal(call('model', { value: `gemini-4-${id}` }).clicked, false);
  }
  assert.ok(rows.every((row) => !row.clicked));
  assert.equal(call('verify-selection', { model: 'gemini-4-hydrogen', effort: 'low' }).ok, false);
});

test('mixed model and effort radio labels are ambiguous', () => {
  const { call, rows } = fixture('Gemini 自动', '已选模型：自动', [
    ['Carbon\nAuto', false], ['Carbon\nNeon\nHigh', false], ['低\n高', false],
  ]);
  assert.deepEqual(call('menu'), { models: [], efforts: [] });
  assert.equal(call('model', { value: 'gemini-4-carbon' }).clicked, false);
  assert.equal(call('effort', { value: 'high' }).clicked, false);
  assert.ok(rows.every((row) => !row.clicked));
});

test('selected model and effort in the current accessible label must agree with the displayed selection', () => {
  for (const aria of ['已选模型：Neon 高', '已选模型：氦 低']) {
    const { call } = fixture('Gemini 氦 高\nkeyboard_arrow_down', aria);
    assert.equal(call('verify-selection', { model: 'gemini-4-hydrogen', effort: 'high' }).ok, false);
  }
  const { call } = fixture('Gemini Carbon 高', '已选模型：Neon 高');
  assert.equal(call('verify-selection', { model: 'gemini-4-carbon', effort: 'high' }).ok, false);
  const fallback = fixture('helium High', 'Selected model: Neon Low');
  assert.equal(fallback.call('verify-selection', { model: 'gemini-4-hydrogen', effort: 'high' }).ok, false);
  const matching = fixture('helium High', 'Selected model: Helium High');
  assert.equal(matching.call('verify-selection', { model: 'gemini-4-hydrogen', effort: 'high' }).ok, true);
});

test('observed switch to Auto after submission does not identify the response as the requested model', () => {
  for (const [label, id] of models) {
    const { call, scope, setButton } = fixture(`Gemini ${label}`, `已选模型：${label}`);
    const args = { model: `gemini-4-${id}`, effort: 'low', turn: 0 };
    assert.equal(call('verify-selection', args).ok, true);
    // Represent the active temporary conversation immediately after a verified submission.
    scope.temporary = true;
    scope.sent.push('fixture prompt');
    setButton('Gemini 自动\nkeyboard_arrow_down', '已选模型：自动');
    assert.equal(call('verify-selection', args).ok, false);
    assert.deepEqual(call('state', args), { error: 'selection_mismatch', detail: 'selected_model_auto' });
  }
});

test('explicit usage-limit or block banners retain their classification when the model resets to Auto', () => {
  for (const [text, expected] of [
    ['You have reached your usage limit', { error: 'web_limit', detail: 'banner_rate_limit' }],
    ['已达到使用上限', { error: 'web_limit', detail: 'banner_rate_limit' }],
    ['Response was blocked', { error: 'web_blocked', detail: 'banner_blocked' }],
  ]) {
    const { call, scope, setBanner, setButton } = fixture('Gemini 氦', '已选模型：氦');
    scope.temporary = true;
    scope.sent.push('fixture prompt');
    setButton('Gemini 自动', '已选模型：自动');
    setBanner(text);
    assert.deepEqual(call('state', { model: 'gemini-4-hydrogen', effort: 'low', turn: 0 }), expected);
  }
});

test('explicit banners do not mask turn-integrity errors when the selected model still matches', () => {
  const { call, scope, setBanner } = fixture('Gemini 氦', '已选模型：氦');
  scope.temporary = true;
  setBanner('You have reached your usage limit');
  assert.deepEqual(call('state', { model: 'gemini-4-hydrogen', effort: 'low', turn: 0 }), { error: 'unsafe_page' });
});

test('explicit Auto verifies only its automatic effort and returns the recorded response body without the footer', () => {
  const { call, setResponse } = fixture('Gemini 自动\nkeyboard_arrow_down', '已选模型：自动');
  const args = { model: 'gemini-auto', effort: 'auto', turn: 0 };
  assert.equal(call('verify-selection', args).ok, true);
  assert.equal(call('verify-selection', { ...args, effort: 'high' }).ok, false);
  assert.equal(call('verify-selection', { ...args, model: 'gemini-4-carbon' }).ok, false);
  const ambiguous = fixture('Gemini 自动\nCarbon 高', '已选模型：自动');
  assert.equal(ambiguous.call('verify-selection', args).ok, false);
  setResponse(reactResponse());
  const result = call('state', args);
  assert.equal(result.complete, true);
  assert.equal(result.queryMatches, true);
  assert.equal(result.body, 'expected reply');
});

test('React response extraction keeps code and list markup without toolbar, code labels or disclaimer', () => {
  const { call, setResponse } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  const code = domNode('div', { 'data-testid': 'code-block' }, [
    domNode('div', {}, ['JSON', domNode('button', { 'aria-label': '复制代码' }, ['content_copy'])]),
    domNode('div', { role: 'region', 'aria-label': 'JSON' }, ['{\n  "value": 42\n}']),
  ]);
  setResponse(reactResponse(domNode('div', {}, [
    domNode('h2', {}, ['GWM_TEST']), code, domNode('ul', {}, [domNode('li', {}, ['finished'])]),
  ])));
  const result = call('state', { model: 'gemini-4-carbon', effort: 'high', turn: 0 });
  assert.equal(result.complete, true);
  assert.equal(result.body.replace(/\n{3,}/g, '\n\n'), '## GWM_TEST\n\n```json\n{\n  "value": 42\n}\n```\n\n- finished');
});

test('a completed response cannot succeed when the explicit model resets or its selector disappears/becomes ambiguous', () => {
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0 };
  for (const count of [0, 2]) {
    const { call, setResponse, setModeButtonCount } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
    setResponse(reactResponse());
    setModeButtonCount(count);
    assert.equal(call('state', args).error, 'selection_mismatch');
  }
  const { call, setResponse, setButton } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setResponse(reactResponse());
  setButton('Gemini 自动', '已选模型：自动');
  assert.deepEqual(call('state', args), { error: 'selection_mismatch', detail: 'selected_model_auto' });
});

test('an unrecognized React response layout never treats the footer alone as answer content', () => {
  const { call, setResponse } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setResponse(reactResponse(domNode('div', {}, []), [domNode('div', {}, ['ambiguous content'])]));
  const result = call('state', { model: 'gemini-4-carbon', effort: 'high', turn: 0 });
  assert.equal(result.body, '');
});

test('incomplete React code block cannot expose a partial final answer', () => {
  const { call, setResponse } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  const code = domNode('div', { 'data-testid': 'code-block' }, [domNode('span', {}, ['JSON'])]);
  setResponse(reactResponse(domNode('div', {}, [domNode('p', {}, ['partial']), code])));
  const result = call('state', { model: 'gemini-4-carbon', effort: 'high', turn: 0 });
  assert.equal(result.body, '');
});

test('explicit regular mode binds a newly created conversation before accepting its fixed-model answer', () => {
  const { call, setResponse, setOrdinaryChat, setPath } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setOrdinaryChat();
  assert.deepEqual(call('regular'), { active: true });
  setResponse(reactResponse(), { temporary: false });
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0 };
  assert.equal(call('state', args).complete, false);
  setPath('/app/test_thread_1234');
  const result = call('state', args);
  assert.equal(result.complete, true);
  assert.equal(result.thread, '/app/test_thread_1234');
  assert.equal(result.body, 'expected reply');
  setPath('/app/other_thread_5678');
  assert.deepEqual(call('state', args), { error: 'unsafe_page' });
});

test('a regular chat never accepts a fixed-model response after the selector changes to Auto', () => {
  const { call, setResponse, setOrdinaryChat, setPath, setButton } = fixture('Gemini Neon 中', '已选模型：Neon 中');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  setResponse(reactResponse(), { temporary: false });
  setPath('/app/test_thread_1234');
  setButton('Gemini 自动', '已选模型：自动');
  assert.deepEqual(call('state', { model: 'gemini-4-neon', effort: 'medium', turn: 0 }), { error: 'selection_mismatch', detail: 'selected_model_auto' });
});

test('a temporarily hidden selector in a regular chat cannot expose an answer until the fixed selection is visible again', () => {
  const { call, setOrdinaryChat, setResponse, setPath, setModeButtonCount } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  setResponse(reactResponse(), { temporary: false });
  setPath('/app/test_thread_1234');
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0, streaming: true };
  setModeButtonCount(0);
  const hidden = call('state', args);
  assert.equal(hidden.selectionPending, true);
  assert.equal(hidden.complete, false);
  assert.equal(hidden.body, '');
  assert.equal(hidden.thoughts, '');
  setModeButtonCount(1);
  const restored = call('state', args);
  assert.equal(restored.complete, true);
  assert.equal(restored.body, 'expected reply');
  setModeButtonCount(2);
  assert.equal(call('state', args).error, 'selection_mismatch');
});

test('a regular conversation waits during an incomplete picker repaint but rejects explicit selection drift', () => {
  const { call, setOrdinaryChat, setResponse, setPath, setButton } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  setResponse(reactResponse(), { temporary: false });
  setPath('/app/test_thread_1234');
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0, streaming: true };
  for (const [text, aria] of [['Carbon', '已选模型：Carbon 高'], ['keyboard_arrow_down', '已选模型：Carbon 高'], ['Carbon 高', '已选模型：']]) {
    setButton(text, aria);
    const pending = call('state', args);
    assert.equal(pending.selectionPending, true);
    assert.equal(pending.complete, false);
    assert.equal(pending.body, '');
  }
  for (const [text, aria] of [['Carbon 中', '已选模型：Carbon 高'], ['Neon 高', '已选模型：Carbon 高'], ['Carbon 高', '已选模型：自动']]) {
    setButton(text, aria);
    assert.equal(call('state', args).error, 'selection_mismatch');
  }
  setButton('Carbon 高', '已选模型：Carbon 高');
  assert.equal(call('state', args).complete, true);
});

test('the original fixed picker may briefly reappear only during initial ordinary thread hydration', () => {
  const { call, scope, setOrdinaryChat, setResponse, setPath, setButton, setGenerating } = fixture('Neon 高', '已选模型：Neon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  setButton('Carbon 高', '已选模型：Carbon 高');
  setResponse(reactResponse(), { temporary: false });
  setPath('/app/test_thread_1234');
  setGenerating(true);
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0, streaming: true };
  assert.equal(call('state', args).selectionPending, false);
  assert.deepEqual(call('state', { ...args, needQuerySnapshot: true }).queryTexts, ['fixture prompt']);
  assert.deepEqual(call('state', args).queryTexts, []);
  setButton('Neon 高', '已选模型：Neon 高');
  const previous = call('state', args);
  assert.equal(previous.selectionPending, true);
  assert.equal(previous.body, '');
  setButton('Carbon 高', '已选模型：Carbon 高');
  assert.equal(call('state', args).selectionPending, false);
  setButton('Neon 高', '已选模型：Neon 高');
  assert.equal(call('state', args).error, 'selection_mismatch');
  scope.regularPickerRecovered = false;
  scope.regularPickerDrift = false;
  scope.regularThreadObservedAt = Date.now() - 13000;
  assert.equal(call('state', args).error, 'selection_mismatch');
});

test('an original picker that persists through generation requires read-only same-thread confirmation', () => {
  const { call, scope, setOrdinaryChat, setResponse, setPath, setButton, setGenerating } = fixture('Neon 高', '已选模型：Neon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  setButton('Carbon 高', '已选模型：Carbon 高');
  setResponse(reactResponse(), { temporary: false });
  const path = '/app/test_thread_1234';
  setPath(path);
  setGenerating(true);
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0, streaming: true };
  assert.equal(call('state', args).selectionPending, false);
  setButton('Neon 高', '已选模型：Neon 高');
  assert.equal(call('state', args).selectionPending, true);
  scope.regularThreadObservedAt = Date.now() - 30000;
  setGenerating(false);
  const candidate = call('state', args);
  assert.equal(candidate.readbackNeeded, true);
  assert.equal(candidate.complete, false);
  assert.equal(candidate.body, '');
  assert.equal(candidate.candidateBody, 'expected reply');
  setButton('Carbon 高', '已选模型：Carbon 高');
  assert.equal(call('ready', { sessionPath: path }).ready, true);
  assert.deepEqual(call('regular-readback', { sessionPath: path, prompts: ['wrong prompt'], queryTexts: candidate.candidateQueries }), { error: 'prompt_mismatch' });
  assert.deepEqual(call('regular-readback', { sessionPath: path, prompts: ['fixture prompt'], queryTexts: ['fixture prompt  '] }), { error: 'prompt_mismatch' });
  assert.equal(call('regular-readback', { sessionPath: path, prompts: ['fixture prompt'], queryTexts: candidate.candidateQueries }).confirmed, true);
  const confirmed = call('state', { ...args, sessionPath: path });
  assert.equal(confirmed.complete, true);
  assert.equal(confirmed.body, candidate.candidateBody);
});

test('disabled model radios are not evidence of an available or verified selection', () => {
  const { call } = fixture('Gemini Carbon 高', '已选模型：Carbon 高', [['Carbon', true, true], ['Neon', false, false]]);
  assert.deepEqual(call('menu').models, [['gemini-4-neon', false]]);
  assert.deepEqual(call('probe-ui').models, ['gemini-4-neon']);
  assert.equal(call('model', { value: 'gemini-4-carbon' }).clicked, false);
});

test('regular chat refuses to fill when the confirmed ordinary composer disappears', () => {
  const { call, setOrdinaryChat, hideOrdinaryToggle } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  hideOrdinaryToggle();
  assert.deepEqual(call('fill', { model: 'gemini-4-carbon', effort: 'high', turn: 0, text: 'fixture prompt' }), { error: 'unsafe_page' });
});

test('a regular chat cannot change its first observed thread while its submitted query is still rendering', () => {
  const { call, scope, setOrdinaryChat, setPath } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  setOrdinaryChat();
  assert.equal(call('regular').active, true);
  scope.sent.push('fixture prompt');
  const args = { model: 'gemini-4-carbon', effort: 'high', turn: 0 };
  setPath('/app/first_thread_1234');
  assert.equal(call('state', args).complete, false);
  setPath('/app/other_thread_5678');
  assert.deepEqual(call('state', args), { error: 'unsafe_page' });
});

test('session readiness requires the requested thread and loaded history', () => {
  const { call, setPath } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  const args = { sessionPath: '/app/existing_thread1234' };
  assert.deepEqual(call('ready', args), { error: 'unsafe_page' });
  setPath(args.sessionPath);
  assert.equal(call('ready', args).ready, false);
});

test('read-only recovery may wait for a saved thread only at the configured account homepage', () => {
  const { call, setPath } = fixture('Gemini Carbon 高', '已选模型：Carbon 高');
  const args = { appPath: '/u/1/app', sessionPath: '/u/1/app/existing_thread1234', recoveryReadback: true };
  setPath('/u/1/app');
  assert.deepEqual(call('ready', args), { error: 'web_idle', detail: 'thread_not_persisted' });
  setPath('/u/2/app');
  assert.deepEqual(call('ready', args), { error: 'unsafe_page' });
  setPath('/u/1/app/other_thread5678');
  assert.deepEqual(call('ready', args), { error: 'unsafe_page' });
  setPath('/u/1/app');
  assert.deepEqual(call('ready', { ...args, recoveryReadback: false }), { error: 'unsafe_page' });
});

test('Angular picker wraps effort on a new line while its accessible label uses a space', () => {
  for (const [name, id] of [['氦', 'hydrogen'], ['Neon', 'neon'], ['Carbon', 'carbon']]) {
    for (const [suffix, effort] of [['低', 'low'], ['中', 'medium'], ['高', 'high']]) {
      const { call, setButton } = fixture(`${name}\n${suffix}`, `打开模式选择器，当前模式为“${name} ${suffix}”`);
      const args = { model: 'gemini-4-' + id, effort };
      assert.equal(call('verify-selection', args).ok, true);
      setButton(`${name}\n${suffix}`, `打开模式选择器，当前模式为“${name} ${suffix === '低' ? '高' : '低'}”`);
      assert.equal(call('verify-selection', args).ok, false);
    }
  }
});

test('a model upgrade dialog stops selection before a prompt is sent', () => {
  const { call, setOverlay } = fixture('Neon', '打开模式选择器，当前模式为“Neon”');
  setOverlay('解锁Carbon\nJP¥14,500/月\n升级\n以后再说');
  assert.equal(call('menu').error, 'model_upgrade_required');
  assert.equal(call('open-menu').error, 'model_upgrade_required');
  setOverlay('代码和复杂工作\nCarbon');
  assert.deepEqual(call('menu').models, []);
});

test('a wrapped accessible label cannot hide conflicting model or effort', () => {
  for (const prefix of ['已选模型：', 'Selected model: ']) {
    for (const label of ['Neon\n低', 'Carbon\n低', 'Carbon\n高']) {
      const { call } = fixture('Carbon\n高', prefix + label);
      assert.equal(call('verify-selection', { model: 'gemini-4-carbon', effort: 'high' }).ok, label === 'Carbon\n高');
    }
  }
});

test('late Helium High after a long Neon High turn stays private until verified', () => {
  const prompt = 'long prompt '.repeat(5000) + 'end';
  for (const aria of ['Selected model: Helium High', '打开模式选择器，当前模式为“氦 高”']) {
    const f = fixture('Neon High', 'Selected model: Neon High');
    f.setOrdinaryChat();
    assert.equal(f.call('regular').active, true);
    f.setResponse(reactResponse(), { temporary: false, prompt });
    f.setPath('/app/test_thread_1234');
    const args = { model: 'gemini-4-neon', effort: 'high', turn: 0, streaming: true };
    f.setGenerating(true);
    assert.equal(f.call('state', args).queryMatches, true);
    f.scope.regularThreadObservedAt = Date.now() - 90000;
    f.setGenerating(false);
    f.setButton(aria.startsWith('Selected') ? 'Helium High' : '氦\n高', aria);
    const pending = f.call('state', args);
    assert.equal(pending.readbackNeeded, true);
    assert.equal(pending.complete, false);
    assert.equal(pending.body, '');
    assert.equal(pending.thoughts, '');
    assert.deepEqual(pending.candidateQueries, [prompt]);
    f.setButton('Neon High', 'Selected model: Neon High');
    const restored = f.call('state', args);
    assert.equal(restored.regularPickerDrift, true);
    assert.equal(restored.complete, true);
    f.setButton('Auto', 'Selected model: Auto');
    assert.equal(f.call('state', args).error, 'selection_mismatch');
  }
});

test('regular completion preserves exact observed query identity across a picker repaint', () => {
  const f = fixture('Neon High', 'Selected model: Neon High');
  f.setOrdinaryChat();
  assert.equal(f.call('regular').active, true);
  const query = f.setResponse(reactResponse(), { temporary: false });
  f.setPath('/app/test_thread_1234');
  const args = { model: 'gemini-4-neon', effort: 'high', turn: 0, needQuerySnapshot: true };
  f.setModeButtonCount(0);
  assert.equal(f.call('state', args).selectionPending, true);
  f.setModeButtonCount(1);
  query.childNodes[0].nodeValue += ' ';
  assert.equal(f.call('state', args).error, 'prompt_mismatch');
});

test('submitted ordinary turns cannot mutate radios or stream unverified text', () => {
  const f = fixture('Neon High', 'Selected model: Neon High', [['Helium', false], ['Low', false]]);
  f.setOrdinaryChat();
  assert.equal(f.call('regular').active, true);
  f.setResponse(reactResponse(), { temporary: false });
  f.setPath('/app/test_thread_1234');
  f.setGenerating(true);
  const args = { model: 'gemini-4-neon', effort: 'high', turn: 0, streaming: true };
  assert.equal(f.call('state', args).body, '');
  for (const [op, value] of [['model', 'gemini-4-hydrogen'], ['effort', 'low']]) {
    assert.equal(f.call(op, { value }).clicked, false);
  }
  assert.ok(f.rows.every(row => !row.clicked));
});

test('a rejected pre-click selection leaves exactly one safe ordinary submission', () => {
  const f = fixture('Neon High', 'Selected model: Neon High');
  f.setOrdinaryChat();
  assert.equal(f.call('regular').active, true);
  const send = f.setDraft('fixture prompt');
  const args = { model: 'gemini-4-neon', effort: 'high', turn: 0, text: 'fixture prompt' };
  f.setButton('Helium High', 'Selected model: Helium High');
  assert.equal(f.call('send', args).error, 'selection_mismatch');
  assert.equal(send.clicked, undefined);
  assert.equal(f.scope.sent.length, 0);
  f.setButton('Neon High', 'Selected model: Neon High');
  assert.equal(f.call('send', args).submitted, true);
  assert.equal(send.clicked, true);
  assert.equal(f.call('send', args).error, 'unsafe_page');
  assert.equal(f.scope.sent.length, 1);
});

test('a saved turn with the same query still rejects a wrong picker or Auto', () => {
  const path = '/app/test_thread_1234';
  const args = { model: 'gemini-4-neon', effort: 'high', turn: 0, sessionPath: path };
  for (const label of ['Helium High', 'Neon Low', 'Auto']) {
    const f = fixture('Neon High', 'Selected model: Neon High');
    f.setOrdinaryChat();
    assert.equal(f.call('regular').active, true);
    f.setResponse(reactResponse(), { temporary: false });
    f.setPath(path);
    f.setButton('Helium High', 'Selected model: Helium High');
    const candidate = f.call('state', args);
    assert.equal(candidate.readbackNeeded, true);
    assert.equal(candidate.body, '');
    f.setButton(label, 'Selected model: ' + label);
    assert.equal(f.call('ready', args).ready, true);
    assert.equal(f.call('regular-readback', {
      sessionPath: path, prompts: ['fixture prompt'], queryTexts: candidate.candidateQueries,
    }).confirmed, true);
    assert.equal(f.call('state', args).error, 'selection_mismatch');
  }
});

test('audit: short JSON and quoted errors are answers, standalone network failures are errors', () => {
  const args = { model: 'gemini-auto', effort: 'auto', turn: 0 };
  for (const body of ['{"message":"network error"}', '{"message":"发生错误"}', 'Report: try again later', 'Network error']) {
    const f = fixture('Gemini Auto', 'Selected model: Auto');
    f.setResponse(reactResponse(domNode('div', {}, [body])));
    const result = f.call('state', args);
    if (body === 'Network error') assert.equal(result.error, 'web_network');
    else assert.equal(result.body, body, JSON.stringify(result));
  }
});

test('audit: task headers allow display prefixes but reject conflicting selectors', () => {
  const args = { model: 'gemini-4-carbon', effort: 'default' };
  for (const text of ['Carbon', 'Gemini Carbon', '4 Carbon', 'Gemini 4 Carbon', 'Carbon High', 'Neon']) {
    for (const aria of ['Selected model: Carbon', 'Selected model: Neon']) {
      const f = fixture(text, aria);
      f.scope.task = true;
      assert.equal(f.call('verify-selection', args).ok, text.endsWith('Carbon') && aria.endsWith('Carbon'), text + aria);
    }
  }
});

test('classic query echo may drop a terminal newline, never content or interior whitespace', () => {
  for (const prompt of ['ok\n', ' 前\n\n后\n', 'code\n  end\n']) {
    for (const echo of [prompt, prompt.slice(0, -1), prompt.slice(0, -2), prompt + 'x', 'x' + prompt, prompt.replace('\n', ' ')]) {
      const f = fixture('自动', '已选模型：自动');
      const query = f.setResponse(reactResponse(domNode('div', {}, ['verified'])), { prompt });
      query.querySelectorAll = selector => selector === 'p.query-text-line'
        ? echo.split('\n').map(textContent => ({ textContent })) : [];
      const state = f.call('state', { model: 'gemini-auto', effort: 'auto', turn: 0 });
      const matches = echo === prompt || echo === prompt.slice(0, -1);
      assert.equal(state.queryMatches, matches, JSON.stringify({ prompt, echo }));
      assert.equal(state.complete, matches);
    }
  }
});


test('standalone please-retry banners remain failures in both languages', () => {
  for (const [text, code] of [['Network error. Please try again later.', 'web_network'], ['发生了错误，请稍后再试。', 'web_error']]) {
    const f = fixture('自动', '已选模型：自动');
    f.setResponse(reactResponse(domNode('div', {}, [text])));
    assert.equal(f.call('state', { model: 'gemini-auto', effort: 'auto', turn: 0 }).error, code);
  }
});
