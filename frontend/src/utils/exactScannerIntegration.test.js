// Mount the actual camera UI, click its shutter/mode/picker/Send controls.
// Only the hardware/worker and HTTP boundaries are simulated, not the tray.
import test from 'node:test';
import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { readFileSync } from 'node:fs';
import React, { act } from 'react';
import { createReader } from '../../../shared/clientScan/pipeline.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';
import { createRoot } from 'react-dom/client';
import { parseHTML } from 'linkedom';
import { createServer } from 'vite';
import { needsServer } from './fastScan.js';

// Production-index subset checked into the title/printing regression suite.
const index = loadIndex(JSON.parse(readFileSync(new URL('./fixtures/zeta-title-index.json', import.meta.url), 'utf8')));
const twins = ['78', '320'].map(number => {
  const [id] = index.byTitle['hornet queen'].map(i => index.printings[i]).find(p => p[1] === 'slz' && p[2] === number);
  return { id: `mtg-${id}`, name: 'Hornet Queen', set_id: 'slz', number, image_url: `/${number}`, price: 4 };
});
const [regular, full] = twins;
// Render model logits from controlled OCR transcripts. Real title matching,
// footer cascade, retry/carry decisions and identity lookup stay in the path.
function scriptedCamera(title = 'hornet queen', readerIndex = index) {
  const width = 200, height = 280, data = new Uint8ClampedArray(width * height * 4);
  for (let i = 0; i < data.length; i++) data[i] = i % 4 === 3 || (((i >> 3) + (Math.floor(i / (4 * width)) >> 1)) % 2) ? 255 : 0;
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789 '];
  let stage, footer, frameId = 0;
  const rec = { inputNames: ['x'], outputNames: ['y'], run: async ({ x }) => {
    const text = stage++ === 0 ? title : footer;
    const steps = text.length * 2 + 1, classes = chars.length, batch = x.dims[0];
    const logits = new Float32Array(batch * steps * classes);
    for (let b = 0; b < batch; b++) for (let i = 0; i < steps; i++) logits[(b * steps + i) * classes + (i % 2 ? chars.indexOf(text[(i - 1) / 2]) : 0)] = 1;
    return { y: { data: logits, dims: [batch, steps, classes] } };
  } };
  const ort = { Tensor: class { constructor(_type, data, dims) { this.data = data; this.dims = dims; } } };
  const reader = createReader({ rec, ort, index: readerIndex, chars, refineCorners: false, listStamp: false });
  const quad = [[40, 28], [160, 28], [160, 252], [40, 252]].map(([x, y]) => ({ x, y }));
  return text => async opts => {
    stage = 0; footer = text;
    return reader.read({ data, width, height }, null, { ...opts, frameId: ++frameId, quad });
  };
}
const hit = card => ({ ok: true, number: 1, title: card.name, scryfallId: card.id.slice(4), set: card.set_id, num: card.number, via: 'title+set+collector' });
const frame = (...results) => ({ ok: true, frame: { width: 200, height: 280 }, candidates: results.map((_, i) => ({ eligible: true, status: 'ready', box: [40 + i * 140, 28, 120, 224], number: i + 1 })), results });
const picker = { ok: false, number: 1, title: 'Hornet Queen', choices: twins };
const serverHit = (card, via, extra = {}) => ({ ok: true, number: 1, title: card.name, card, via, cached: false, ...extra });
const certified = card => serverHit(card, 'title+set+collector', { collector_proof_id: card.id.slice(4) });
const flicker = { id: 'mtg-f55e7ec5-6488-483f-8020-b48e1a951f09', name: 'Flicker', set_id: 'uds', number: '9' };
const flickerIndex = loadIndex({ names: ['flicker', 'flickering hound'], canon: {}, excluded: [], sets: ['uds', 'fra'], uniqueAlias: {},
  byTitle: { flicker: [0], 'flickering hound': [1, 2] }, printings: [[flicker.id.slice(4), 'uds', '9'], ['686f3a25-305d-4f02-8972-eba7b8e9635f', 'fra', '7'], ['4ac7452d-92b0-4532-96ed-a510a354b31f', 'fra', '359']] });
const tickUntil = async f => {
  for (let i = 0; i < 150; i++) { if (f()) return; await act(() => delay(10)); }
  assert.ok(f(), 'timed out waiting for scanner');
};

// Vite resolves the component exactly as it does in the application. Replace
// its browser boundaries using a virtual module (no source rewrites or test
// hooks in production). Vite is closed and the camera unmounted on failure.
test('FastScanner: exact first add, fresh retry, swaps, server hedge, and explicit picker', async t => {
  const { window } = parseHTML('<html><body><div id="app"></div></body></html>');
  const stream = { getTracks: () => [], getVideoTracks: () => [{}] };
  const globals = { window, document: window.document, IS_REACT_ACT_ENVIRONMENT: true,
    localStorage: { getItem: () => null, setItem() {} },
    navigator: { mediaDevices: { getUserMedia: async () => stream, enumerateDevices: async () => [] } },
  };
  const restore = [];
  const install = (k, value) => { const prior = Object.getOwnPropertyDescriptor(globalThis, k); Object.defineProperty(globalThis, k, { configurable: true, writable: true, value }); restore.push(() => prior ? Object.defineProperty(globalThis, k, prior) : delete globalThis[k]); };
  for (const [k, v] of Object.entries(globals)) install(k, v);
  t.after(() => { for (const fn of restore.reverse()) fn(); });
  window.isSecureContext = true;
  const ctx = new Proxy({}, { get: (_, k) => k === 'measureText' ? () => ({ width: 1 }) : () => {} });
  window.HTMLCanvasElement.prototype.getContext = () => ctx;
  window.HTMLCanvasElement.prototype.toBlob = cb => cb(new Blob(['frame']));
  const records = [], reads = [], hydrated = [], sent = [], queue = [];
  let nextRead, server = frame(), serverCalls = 0, hydratedCached = false, seq = 0;
  install('fetch', async (url, init) => {
    let ans = [];
    if (url === '/api/cardscan/frame') { serverCalls++; ans = server; }
    if (url === '/api/collection/bulk-add') {
      const { card_ids } = JSON.parse(init.body); sent.push(card_ids.map(c => c.card_id));
      ans = { entries: card_ids.map((c, i) => ({ index: i, card_id: c.card_id, id: i + 1 })) };
    }
    return { ok: true, status: 200, json: async () => ans };
  });
  let deviceAvailable = true;
  const io = { needsServer, loadClientScan: async () => ({ ok: deviceAvailable, error: deviceAvailable ? undefined : 'unsupported browser' }), resetOnDevice() {},
    async readOnDevice(_s, _w, _h, opts) { reads.push(opts); const input = queue.length ? queue.shift() : await new Promise(r => { nextRead = r; }); return typeof input === 'function' ? input(opts) : input; },
    lastFrameJpeg: () => new Blob(['jpeg']), isHydrated: () => hydratedCached, takeHydrateMs: () => 0,
    hydrateResults: async rows => rows.map(r => {
      if (!r.ok) return r;
      hydrated.push(r.scryfallId);
      return { ...r, card: twins.find(c => c.id === `mtg-${r.scryfallId}`) };
    }),
    frameClock: () => null, newFrameAfter() {}, lastCapturedFrame: () => null, fetchChoices: async () => twins,
  };
  const tel = { device() {}, begin({ mode }) { const rec = { mode }; return { id: String(++seq), local() {}, server() {}, mark() {}, set: o => Object.assign(rec, o), get: k => rec[k], end: o => records.push({ ...rec, ...o }) }; } };
  install('__scanTestIO', io); install('__scanTestTelemetry', tel);
  const replacements = { '../utils/clientScan': `export const { ${Object.keys(io).join(',')} } = globalThis.__scanTestIO;`, '../utils/scanTelemetry': 'export const scanTelemetry = globalThis.__scanTestTelemetry;' };
  const vite = await createServer({ root: fileURLToPath(new URL('../../', import.meta.url)), configFile: false, logLevel: 'error', server: { middlewareMode: true, hmr: false, watch: null }, appType: 'custom', plugins: [{ name: 'scanner-boundaries', enforce: 'pre', resolveId: id => Object.hasOwn(replacements, id) ? `\0${id}` : null, load: id => id.startsWith('\0') ? replacements[id.slice(1)] : null }] });
  try {
    const { default: FastScanner } = await vite.ssrLoadModule('/src/components/FastScanner.jsx');
    const root = createRoot(document.getElementById('app'));
    const q = sel => document.querySelector(sel), all = sel => Array.from(document.querySelectorAll(sel));
    const click = sel => act(async () => { const el = q(sel); assert.ok(el, sel); el.click(); });
    const shutter = '.fs-shutter', send = '.fs-send button:last-child', mode = '.fs-dock button:last-child';
    const pass = async out => {
      const before = records.filter(r => r.mode !== 'hydrate').length;
      if (nextRead) { const resume = nextRead; nextRead = null; await act(async () => resume(out)); } else queue.push(out);
      await tickUntil(() => records.filter(r => r.mode !== 'hydrate').length > before);
      return records.filter(r => r.mode !== 'hydrate').at(-1);
    };
    try {
      await act(async () => root.render(React.createElement(FastScanner, {})));
      const v = q('video'); Object.assign(v, { play: async () => {}, readyState: 4, videoWidth: 1080, videoHeight: 720 });
      await click('.fs-empty button'); await click(shutter);
      const capture = scriptedCamera();
      const staleGuess = frame({ ...hit(regular), guess: 'context', via: 'title + guess' });
      assert.equal((await pass(staleGuess)).outcome, 'miss');
      assert.equal(q('.fs-cards'), null); assert.deepEqual(hydrated, []);
      assert.ok(!reads[0].guess, 'the production caller must not even request guesses');
      assert.equal((await pass(capture('slz en'))).outcome, 'miss', 'real reader retries unreadable collector, not a fallback');
      assert.equal((await pass(frame(picker))).outcome, 'choice');
      assert.equal(q('.fs-pill-value').textContent, '0'); assert.equal(q(send).disabled, true);
      assert.equal(q('.is-choice img,.is-choice .fs-card-price'), null, 'no candidate art or quote masquerades as the scan');
      assert.equal((await pass(capture('slz en u 0320'))).outcome, 'added');
      assert.equal(q('.is-choice'), null); assert.match(q('.fs-card-meta').textContent, /#320/);
      assert.equal((await pass(capture('slz en u 0320'))).outcome, 'repeat');
      assert.equal((await pass(capture('slz en u 0078'))).outcome, 'added', 'same title, same place, different proven number');
      assert.deepEqual(all('.fs-card-meta').map(e => e.textContent), ['SLZ · #78', 'SLZ · #320']);
      // Auto fallback with no usable local read: even a successful HTTP
      // response with a hydrated card cannot smuggle a guessed ID into Send.
      server = frame({ ...certified(regular), guess: 'fallback' });
      assert.equal((await pass({ ...frame(hit(full)), results: [] })).outcome, 'miss');
      await click(shutter); await click(send); assert.deepEqual(sent, [[regular.id, full.id]]);
      await click(mode); hydratedCached = true;
      const single = async (local, remote) => { server = remote; queue.push(local); const count = records.length; await click(shutter); await tickUntil(() => records.length > count); return records.at(-1); };
      const clipped = await scriptedCamera('flicker', flickerIndex)('')({});
      assert.equal(clipped.results[0].ok, false, 'local reader cannot prove Flicker from a clipped Flickering Hound');
      assert.equal((await single(clipped, frame(serverHit(flicker, 'unique physical printing')))).outcome, 'miss', 'the server hedge must not turn a clipped title into UDS #9');
      assert.equal(q('.fs-cards'), null);
      for (const bad of [serverHit(regular, 'title + guess'), serverHit(regular, 'context'), serverHit(regular, null), serverHit(regular, 'unique printed title', { cached: true }), serverHit(regular, 'title+set+collector'), serverHit(regular, 'title+collector (retro frame)')]) {
        assert.equal((await single(frame(), frame(bad))).outcome, 'miss'); assert.equal(q('.fs-cards'), null);
      }
      const blocked = { ok: false, number: 1, title: regular.name, code_digits: true, error: 'exact printing not resolved' };
      assert.equal((await single(frame(blocked), frame(certified(full)))).outcome, 'miss', 'the shutter hedge cannot undo a local proof veto');
      assert.equal((await single(frame(), frame(picker))).outcome, 'choice'); assert.equal(q(send).disabled, true);
      await click('.is-choice .fs-card-edit'); await click('.fs-sheet-grid li:last-child button');
      assert.equal(q(send).disabled, false); await click(send); assert.deepEqual(sent.at(-1), [full.id]);
      const one = await single(frame(), frame(serverHit(regular, 'title + guess'), { ...certified(regular), number: 2 }, { ...picker, number: 3 }));
      assert.equal(one.outcome, 'added'); await click(send); assert.deepEqual(sent.at(-1), [regular.id]);
      assert.ok(q('.is-choice')); assert.equal(q(send).disabled, true, 'mixed Send leaves the question behind');
      assert.equal((await single(frame(hit(full)), frame(certified(regular)))).answered_by, 'client');
      await click(send); assert.deepEqual(sent.at(-1), [full.id]);
      assert.ok(serverCalls > 0); assert.ok(reads.every(o => !o.guess));
      // Without a worker there is no local veto to lean on. The same server
      // contract protects the manual shutter, and still sends a certified ID.
      deviceAvailable = false;
      await act(async () => root.render(React.createElement(FastScanner, { key: 'server-only' })));
      Object.assign(q('video'), { play: async () => {}, readyState: 4, videoWidth: 1080, videoHeight: 720 });
      await click('.fs-empty button'); await click(mode);
      const readCount = reads.length;
      for (const via of ['unique physical printing', 'unique printed title']) {
        const count = records.length, calls = serverCalls;
        server = frame(serverHit(flicker, via)); await click(shutter);
        await tickUntil(() => records.length > count);
        assert.equal(serverCalls, calls + 1); assert.equal(records.at(-1).answered_by, 'server');
        assert.equal(records.at(-1).outcome, 'miss'); assert.equal(q('.fs-cards'), null);
      }
      server = frame(certified(full)); await click(shutter); await click(send);
      assert.deepEqual(sent.at(-1), [full.id]); assert.equal(reads.length, readCount);
    } finally { await act(async () => root.unmount()); }
  } finally { await vite.close(); }
});
