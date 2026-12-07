// Mount the real Auto loop. Only the camera/worker response and HTTP transport
// are scripted; hydration, candidate association, row editing and Send are real.
import test from 'node:test';
import assert from 'node:assert/strict';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { readFileSync } from 'node:fs';
import { parseHTML } from 'linkedom';
import { createServer } from 'vite';
import React, { act } from 'react';
import { createRoot } from 'react-dom/client';
import { loadIndex } from '../../../shared/clientScan/text.mjs';

const index = loadIndex(JSON.parse(readFileSync(new URL('./fixtures/zeta-title-index.json', import.meta.url))));
const twins = ['78', '320'].map(number => {
  const [uuid] = index.byTitle['hornet queen'].map(i => index.printings[i]).find(p => p[1] === 'slz' && p[2] === number);
  return { id: `mtg-${uuid}`, set_id: 'slz', number, name: 'Hornet Queen' };
});
const [regular, full] = twins;
const proof = card => ({ ok: true, title: card.name, via: 'title+set+collector', scryfallId: card.id.slice(4), set: card.set_id, num: card.number, footer_ocr: `${card.set_id} en u ${card.number.padStart(4, '0')}` });
const picker = { ok: false, title: full.name, choices: twins.map(c => ({ scryfallId: c.id.slice(4), set: c.set_id, num: c.number })) };
// null = visible outline without a read; vacant = no outline at that position.
const vacant = Symbol('vacant');
const frame = (...slots) => ({ ok: true, frame: { width: 1200, height: 700 }, candidates: slots.flatMap((slot, i) => slot === vacant ? [] : [{ number: i + 1, box: [40 + i * 550, 40, 350, 520], eligible: true, status: 'ready' }]), results: slots.flatMap((r, i) => r && r !== vacant ? [{ number: i + 1, ...r }] : []) });
const wait = async check => {
  for (let i = 0; i < 160 && !check(); i++) await act(() => delay(10));
  assert.ok(check(), 'Auto pass did not complete');
};

async function mounted(t) {
  const { window } = parseHTML('<html><body><div id="app"></div></body></html>');
  const stream = { getTracks: () => [], getVideoTracks: () => [{}] };
  const sent = [], passes = [];
  let deliver, sendGate, choiceFailure = false, clock = Date.now();
  t.mock.method(Date, 'now', () => clock);
  const io = { resetOnDevice() {}, loadClientScan: async () => ({ ok: true }), readOnDevice: () => new Promise(r => { deliver = r; }), lastCapturedFrame: () => null };
  const telemetry = { device() {}, begin({ mode }) { const fields = {}; return { mark() {}, local() {}, server() {}, set: o => Object.assign(fields, o), get: k => fields[k], end: o => { if (mode === 'auto') passes.push(o); } }; } };
  const globals = { window, document: window.document, IS_REACT_ACT_ENVIRONMENT: true, __trayIo: io, __trayTelemetry: telemetry,
    localStorage: { getItem: () => null }, navigator: { mediaDevices: { getUserMedia: async () => stream, enumerateDevices: async () => [] } },
    fetch: async (url, init) => {
      const body = init?.body && JSON.parse(init.body);
      let ans = [];
      if (url === '/api/cardscan/cards') ans = { ok: true, results: body.results.map(h => ({ number: h.number, ok: true, card: twins.find(c => c.id === `mtg-${h.scryfallId}`) })) };
      if (url === '/api/cardscan/choices') ans = choiceFailure ? { ok: false } : { ok: true, cards: twins };
      if (url === '/api/collection/bulk-add') { sent.push(body.card_ids.map(c => [c.card_id, c.quantity])); if (sendGate) await sendGate; ans = { entries: body.card_ids.map((c, i) => ({ index: i, card_id: c.card_id, id: i + 1 })) }; }
      return { ok: true, status: 200, json: async () => ans };
    } };
  const restore = Object.entries(globals).map(([key, value]) => {
    const prev = Object.getOwnPropertyDescriptor(globalThis, key);
    Object.defineProperty(globalThis, key, { configurable: true, writable: true, value });
    return () => prev ? Object.defineProperty(globalThis, key, prev) : delete globalThis[key];
  });
  window.isSecureContext = true;
  window.HTMLCanvasElement.prototype.getContext = () => new Proxy({}, { get: (_, k) => k === 'measureText' ? () => ({ width: 1 }) : () => {} });
  const replacements = { '../utils/clientScan': `export * from '/src/utils/clientScan.js'; export const { ${Object.keys(io).join(',')} } = globalThis.__trayIo;`, '../utils/scanTelemetry': 'export const scanTelemetry = globalThis.__trayTelemetry;' };
  const vite = await createServer({ root: fileURLToPath(new URL('../../', import.meta.url)), configFile: false, logLevel: 'error', server: { middlewareMode: true, hmr: false, ws: false, watch: null }, appType: 'custom', plugins: [{ name: 'auto-boundaries', enforce: 'pre', resolveId: id => Object.hasOwn(replacements, id) ? `\0${id}` : null, load: id => id.startsWith('\0') ? replacements[id.slice(1)] : null }] });
  const root = createRoot(document.getElementById('app'));
  t.after(async () => { await act(async () => root.unmount()); await vite.close(); restore.forEach(f => f()); });
  const component = (await vite.ssrLoadModule('/src/components/FastScanner.jsx')).default;
  await act(async () => root.render(React.createElement(component)));
  const q = s => document.querySelector(s);
  Object.assign(q('video'), { play: async () => {}, readyState: 4, videoWidth: 1200, videoHeight: 700 });
  const click = async s => { assert.ok(q(s), s); await act(async () => q(s).click()); };
  await click('.fs-empty button'); await click('.fs-shutter');
  return { click, q, later: ms => { clock += ms; }, failChoices: value => { choiceFailure = value; },
    sent, holdSend: () => { let release; sendGate = new Promise(r => { release = r; }); return () => act(async () => release()); },
    pass: async (...slots) => {
      await wait(() => !!deliver); const resume = deliver; deliver = null; const count = passes.length;
      await act(async () => resume(frame(...slots))); await wait(() => passes.length > count); return passes.at(-1).outcome;
    },
    send: async () => { const button = '.fs-send button:last-child'; assert.equal(q(button).disabled, false); await click(button); return sent.at(-1); },
  };
}

test('Auto: proof of a new copy resolves its own question inside the ID cooldown', async t => {
  const a = await mounted(t);
  await a.pass(proof(full)); await a.pass(); await a.pass(picker);
  assert.ok(a.q('.is-choice'));
  assert.equal(await a.pass(proof(full)), 'added'); assert.equal(a.q('.is-choice'), null);
  assert.deepEqual(await a.send(), [[full.id, 1], [full.id, 1]]);
});
test('Auto: exact answer keeps the edited quantity of its picker row', async t => {
  const a = await mounted(t);
  await a.pass(picker); await a.click('.is-choice .fs-qty button:last-child'); await a.pass(proof(full));
  assert.deepEqual(await a.send(), [[full.id, 2]]);
});
test('Auto: another visible copy of one printing counts once per occupied position', async t => {
  const a = await mounted(t);
  await a.pass(proof(full)); await a.pass(proof(full), proof(full)); a.later(11000);
  assert.equal(await a.pass(proof(full), proof(full)), 'repeat');
  assert.deepEqual(await a.send(), [[full.id, 1], [full.id, 1]]);
});
test('Auto after Send: a second #320 counts while the original remains visible but unreadable', async t => {
  const a = await mounted(t);
  await a.pass(proof(full)); assert.deepEqual(await a.send(), [[full.id, 1]]);
  assert.equal(await a.pass(null, proof(full)), 'added');
  assert.match(a.q('.fs-card-meta').textContent, /#320/);
  assert.deepEqual(await a.send(), [[full.id, 1]]);
  a.later(11000);
  assert.equal(await a.pass(proof(full), null), 'repeat');
  assert.equal(await a.pass(null, proof(full)), 'repeat');
  assert.equal(a.q('.fs-card'), null);
});
test('Auto after Send: a single #320 moved right is not simultaneous evidence of two copies', async t => {
  const a = await mounted(t);
  await a.pass(proof(full)); await a.send();
  assert.equal(await a.pass(vacant, proof(full)), 'repeat');
  assert.equal(a.q('.fs-card'), null);
});
test('Auto during Send: snapshot quantity is locked until acknowledgement', async t => {
  const a = await mounted(t), plus = '.fs-qty button:last-child';
  await a.pass(proof(full)); await a.click(plus);
  const acknowledge = a.holdSend(); await a.click('.fs-send button:last-child');
  assert.deepEqual(a.sent, [[[full.id, 2]]]);
  assert.equal(a.q(plus).disabled, true); assert.equal(a.q('.fs-qty button:first-child').disabled, true);
  await a.click(plus); assert.equal(a.q('.fs-qty span').textContent, '2');
  await acknowledge(); a.later(11000);
  assert.equal(await a.pass(proof(full)), 'repeat');
  assert.equal(a.q('.fs-card'), null); assert.equal(a.sent.length, 1);
});
test('Auto: #320 → #78 → #320 at one place records the third presentation', async t => {
  const a = await mounted(t);
  await a.pass(proof(full)); await a.pass(proof(regular)); a.later(11000); await a.pass(proof(full));
  assert.deepEqual(await a.send(), [[full.id, 1], [regular.id, 1], [full.id, 1]]);
});
test('Auto: later proof cannot double-count a card its user just picked', async t => {
  const a = await mounted(t);
  await a.pass(picker); await a.click('.is-choice .fs-card-edit'); await a.click('.fs-sheet-grid li:first-child button');
  assert.equal(await a.pass(proof(full)), 'repeat'); assert.deepEqual(await a.send(), [[regular.id, 1]]);
  await a.pass(); a.later(11000); await a.pass(proof(full)); assert.deepEqual(await a.send(), [[full.id, 1]]);
});
test('Auto: failed choices hydration cannot swallow a neighbouring local proof', async t => {
  const a = await mounted(t);
  a.failChoices(true); assert.equal(await a.pass(proof(full), picker), 'added');
  assert.deepEqual(await a.send(), [[full.id, 1]]);
  a.failChoices(false); await a.pass(proof(full), picker); assert.ok(a.q('.is-choice'));
  assert.equal(a.q('.fs-send button:last-child').disabled, true);
});
