import assert from 'node:assert/strict';
import { PassThrough } from 'node:stream';
import test from 'node:test';

import { readMenuOption, renderMarkdown } from '../src/gwm/page.mjs';
import {
  WorkerError,
  contextParts,
  loadSelectors,
  parseCdpUrl,
  runWorker,
  validateRequest,
  windowTargetParams,
} from '../src/gwm/worker.mjs';

test('parseCdpUrl allows loopback endpoints and rejects remote hosts', () => {
  assert.deepEqual(parseCdpUrl('http://127.0.0.1:29229'), {
    httpBase: 'http://127.0.0.1:29229',
    wsHost: '127.0.0.1:29229',
  });
  assert.deepEqual(parseCdpUrl('http://localhost:9222'), {
    httpBase: 'http://localhost:9222',
    wsHost: 'localhost:9222',
  });
  assert.deepEqual(parseCdpUrl('http://[::1]:29229'), {
    httpBase: 'http://[::1]:29229',
    wsHost: '[::1]:29229',
  });
  for (const bad of [
    'http://0.0.0.0:29229',
    'http://198.51.100.1:29229',
    'https://127.0.0.1:29229',
    'http://127.0.0.1:29229/json',
    'not-a-url',
  ]) {
    assert.throws(() => parseCdpUrl(bad), WorkerError);
  }
});

test('loadSelectors loads EN + zh-CN manifest and readMenuOption parses both locales', () => {
  const manifest = loadSelectors();
  assert.equal(manifest.schema_version, 1);
  assert.ok(manifest.locales.includes('en'));
  assert.ok(manifest.locales.includes('zh-CN'));
  assert.deepEqual(readMenuOption('4 Carbon\nFastest flagship', manifest), { group: 'model', value: 'gemini-4-carbon' });
  assert.deepEqual(readMenuOption('Auto', manifest), { group: 'model', value: 'auto' });
  assert.deepEqual(readMenuOption('自动', manifest), { group: 'model', value: 'auto' });
  assert.deepEqual(readMenuOption('高', manifest), { group: 'effort', value: 'high' });
  assert.deepEqual(readMenuOption('Medium', manifest), { group: 'effort', value: 'medium' });
  assert.equal(readMenuOption('Unknown Label', manifest), null);
});

test('validateRequest supports chat, task, and expect_json_object flag', () => {
  const chat = validateRequest({ prompt: 'hello', model: 'gemini-4-carbon', effort: 'high', timeout_sec: 60 });
  assert.equal(chat.model, 'gemini-4-carbon');
  const chatJson = validateRequest({
    prompt: 'hello', model: 'gemini-4-neon', effort: 'medium', timeout_sec: 60, expect_json_object: true,
  });
  assert.equal(chatJson.expect_json_object, true);
  const chatJsonOptOut = validateRequest({
    prompt: 'hello', model: 'gemini-4-neon', effort: 'medium', timeout_sec: 60, expect_json_object: false,
  });
  assert.equal(chatJsonOptOut.expect_json_object, false);
  const task = validateRequest({
    prompt: 'deep work', model: 'gemini-4-carbon', effort: 'default', mode: 'task', timeout_sec: 300,
  });
  assert.equal(task.mode, 'task');

  assert.throws(
    () => validateRequest({ prompt: 'hi', model: 'gemini-4-carbon', effort: 'default', timeout_sec: 60 }),
    WorkerError,
  );
  assert.throws(
    () => validateRequest({ prompt: 'hi', model: 'gemini-4-carbon', effort: 'high', timeout_sec: 60, extra: 1 }),
    WorkerError,
  );
});

test('contextParts preserves UTF-16 surrogates and joins back verbatim', () => {
  assert.deepEqual(contextParts('short prompt', 'tok'), [{ text: 'short prompt' }]);
  const emoji = '\u{1F680}'; // 2 UTF-16 code units
  const longPrompt = `${'a'.repeat(23800)}${emoji}\n\n${'b'.repeat(25000)}`;
  const parts = contextParts(longPrompt, 'tok123');
  assert.ok(parts.length >= 2);
  for (const part of parts) {
    assert.ok(part.text.length <= 24000);
    // No lone surrogate at chunk boundary
    assert.ok(!/[\uD800-\uDBFF]$/u.test(part.text));
  }
  const joined = parts.map((p) => p.text.split('\n---PAYLOAD---\n')[1]).join('');
  assert.equal(joined, longPrompt);
});

test('windowTargetParams validates slots 1..12', () => {
  const w1 = windowTargetParams('about:blank#gw-mcp-1', '1');
  const w12 = windowTargetParams('about:blank#gw-mcp-12', '12');
  assert.equal(w1.newWindow, true);
  assert.equal(w12.width, 1110);
  assert.throws(() => windowTargetParams('about:blank#gw-mcp-0', '0'), WorkerError);
  assert.throws(() => windowTargetParams('about:blank#gw-mcp-13', '13'), WorkerError);
});

test('runWorker retries transient chat errors and enforces expect_json_object', async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  let out = '';
  let err = '';
  stdout.on('data', (c) => { out += c.toString(); });
  stderr.on('data', (c) => { err += c.toString(); });

  let calls = 0;
  const perform = async (req) => {
    calls += 1;
    if (calls === 1) throw new WorkerError('web_network');
    if (calls === 2) return { status: 'SUCCESS', model: req.model, effort: req.effort, response: 'not json', usage: null };
    return { status: 'SUCCESS', model: req.model, effort: req.effort, response: '```json\n{"ok":true}\n```', usage: null };
  };

  const payload = JSON.stringify({
    prompt: 'return json',
    model: 'gemini-4-carbon',
    effort: 'high',
    timeout_sec: 30,
    expect_json_object: true,
  });
  const done = runWorker({ stdin, stdout, stderr }, perform, undefined, 0);
  stdin.write(`${payload}\n`);
  const code = await done;
  assert.equal(code, 0);
  assert.equal(calls, 3);
  assert.equal(err, '');
  const envelope = JSON.parse(out);
  assert.equal(envelope.usage, null);
  assert.equal(envelope.status, 'SUCCESS');
});

test('runWorker honors explicit expect_json_object: false even with JSON suffix sentinel (P2-3)', async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  let out = '';
  let err = '';
  stdout.on('data', (c) => { out += c.toString(); });
  stderr.on('data', (c) => { err += c.toString(); });

  let calls = 0;
  const perform = async (req) => {
    calls += 1;
    return { status: 'SUCCESS', model: req.model, effort: req.effort, response: 'plain prose reply', usage: null };
  };

  const payload = JSON.stringify({
    prompt: 'Explain the instruction: Return exactly one JSON object in a single json code block.',
    model: 'gemini-4-carbon',
    effort: 'high',
    timeout_sec: 30,
    expect_json_object: false,
  });
  const done = runWorker({ stdin, stdout, stderr }, perform, undefined, 0);
  stdin.write(`${payload}\n`);
  const code = await done;
  assert.equal(code, 0);
  assert.equal(calls, 1);
  assert.equal(err, '');
  const envelope = JSON.parse(out);
  assert.equal(envelope.response, 'plain prose reply');
});

test('runWorker never retries mode=task', async () => {
  const stdin = new PassThrough();
  const stdout = new PassThrough();
  const stderr = new PassThrough();
  let err = '';
  stderr.on('data', (c) => { err += c.toString(); });

  let calls = 0;
  const perform = async () => {
    calls += 1;
    throw new WorkerError('web_network');
  };

  const payload = JSON.stringify({
    prompt: 'task once',
    model: 'gemini-4-carbon',
    effort: 'default',
    mode: 'task',
    timeout_sec: 30,
  });
  const done = runWorker({ stdin, stdout, stderr }, perform, undefined, 0);
  stdin.write(`${payload}\n`);
  const code = await done;
  assert.equal(code, 1);
  assert.equal(calls, 1);
  assert.equal(err.trim(), 'web_network');
});

test('renderMarkdown preserves fenced code and skips excluded nodes', () => {
  const node = {
    nodeType: 1,
    tagName: 'DIV',
    matches: () => false,
    childNodes: [
      { nodeType: 3, nodeValue: 'Answer: ' },
      {
        nodeType: 1,
        tagName: 'STRONG',
        matches: () => false,
        childNodes: [{ nodeType: 3, nodeValue: '42' }],
      },
    ],
  };
  assert.equal(renderMarkdown(node, () => true), 'Answer: **42**');
});
