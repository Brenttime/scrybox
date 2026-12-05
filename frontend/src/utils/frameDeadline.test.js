import test from 'node:test';
import assert from 'node:assert';
import { fetchFrame, FrameTimeoutError } from './frameDeadline.js';

// Same contract as FastScanner's readJson.
const readJson = async (r) => { try { return await r.json(); } catch (e) { if (e?.name === 'AbortError') throw e; return { ok: false, error: `HTTP ${r.status}` }; } };

// A body that sends nothing after the headers: never closes on its own.
const stalledBody = (onCancel) => new ReadableStream({ start() {}, cancel: onCancel });

test('answers normally inside the deadline', async () => {
  const { r, j } = await fetchFrame('/f', {}, { ms: 200, readBody: readJson,
    fetchImpl: async () => new Response(JSON.stringify({ ok: true, n: 1 }), { status: 200 }) });
  assert.strictEqual(r.status, 200);
  assert.deepStrictEqual(j, { ok: true, n: 1 });
});

test('stall before headers rejects with FrameTimeoutError and aborts the request', async () => {
  let seen;
  const t0 = Date.now();
  await assert.rejects(fetchFrame('/f', {}, { ms: 50, readBody: readJson,
    fetchImpl: (_, init) => { seen = init.signal; return new Promise(() => {}); } }), FrameTimeoutError);
  assert.ok(Date.now() - t0 < 1000);
  assert.strictEqual(seen.aborted, true);
});

test('stall after headers (body never ends) still hits the deadline', async () => {
  await assert.rejects(fetchFrame('/f', {}, { ms: 50, readBody: readJson,
    fetchImpl: async () => new Response(stalledBody(), { status: 200 }) }), (e) => e.name === 'FrameTimeoutError');
});

test('mid-body stall hits the deadline', async () => {
  const body = new ReadableStream({ start(c) { c.enqueue(new TextEncoder().encode('{"ok":tr')); } });
  await assert.rejects(fetchFrame('/f', {}, { ms: 50, readBody: readJson,
    fetchImpl: async () => new Response(body, { status: 200 }) }), FrameTimeoutError);
});

test('caller abort is an AbortError, not a timeout, and reaches fetch', async () => {
  const ctl = new AbortController();
  let seen;
  const p = fetchFrame('/f', {}, { ms: 5000, signal: ctl.signal, readBody: readJson,
    fetchImpl: (_, init) => { seen = init.signal; return new Promise((_, rej) => init.signal.addEventListener('abort', () => rej(new DOMException('aborted', 'AbortError')))); } });
  ctl.abort();
  await assert.rejects(p, (e) => e.name === 'AbortError');
  assert.strictEqual(seen.aborted, true);
});

test('caller abort after headers (body stalled) is an AbortError', async () => {
  const ctl = new AbortController();
  const p = fetchFrame('/f', {}, { ms: 5000, signal: ctl.signal, readBody: readJson,
    fetchImpl: async (_, init) => {
      const body = new ReadableStream({ start(c) { init.signal.addEventListener('abort', () => c.error(new DOMException('aborted', 'AbortError'))); } });
      setTimeout(() => ctl.abort(), 20);
      return new Response(body, { status: 200 });
    } });
  await assert.rejects(p, (e) => e.name === 'AbortError');
});

test('429 resolves without reading the body', async () => {
  const { r, j } = await fetchFrame('/f', {}, { ms: 50, readBody: () => { throw new Error('read'); },
    fetchImpl: async () => new Response(stalledBody(), { status: 429 }) });
  assert.strictEqual(r.status, 429);
  assert.strictEqual(j, null);
});
