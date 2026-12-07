import test from 'node:test';
import assert from 'node:assert/strict';
import { createReader } from '../../../shared/clientScan/pipeline.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';

const name = 'oboro palace in the clouds';
const index = loadIndex({ names: [name], canon: {}, excluded: [], sets: ['slz'], printings: [['ob', 'slz', '119']], byTitle: { [name]: [0] }, uniqueAlias: {} });
const frame = { width: 200, height: 280, data: new Uint8ClampedArray(200 * 280 * 4) };
for (let y = 0; y < frame.height; y++) for (let x = 0; x < frame.width; x++) {
  const i = (y * frame.width + x) * 4;
  frame.data.fill(((x >> 1) + (y >> 1)) % 2 ? 255 : 0, i, i + 3);
  frame.data[i + 3] = 255;
}
const portrait = [{ x: 40, y: 28 }, { x: 160, y: 28 }, { x: 160, y: 252 }, { x: 40, y: 252 }];
const wrapped = ['oboro palace in', 'the clouds', 'legendary land'];
const junk = ['一', '1'];

// Script ONNX outputs by batch. The reader still crops, decodes, matches,
// applies its normal title proof, and handles duplicate frames itself.
function harness(options = {}) {
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz 1-_一'];
  let queue;
  const rec = { inputNames: ['x'], outputNames: ['y'], run: async ({ x }) => {
    assert.ok(queue.length, 'unexpected additional recognizer call');
    const next = queue.shift(), n = x.dims[0];
    const texts = Array.from({ length: n }, (_, i) => Array.isArray(next) ? next[i] ?? '' : next);
    const steps = 1 + 2 * Math.max(...texts.map(t => t.length)), classes = chars.length;
    const data = new Float32Array(n * steps * classes);
    texts.forEach((t, b) => [...t].forEach((c, i) => { data[(b * steps + 2 * i + 1) * classes + chars.indexOf(c)] = 1; }));
    return { y: { dims: [n, steps, classes], data } };
  } };
  const reader = createReader({ ort: { Tensor: class { constructor(_, __, dims) { this.dims = dims; } } }, rec, chars, index,
    refineCorners: false, paperOutline: false, listStamp: false, ...options });
  return { reader, async read(frameId, batches, overrides = {}) {
    queue = [...batches];
    const out = await reader.read(frame, null, { quad: portrait, requireStill: true, frameId, ...overrides });
    assert.deepEqual(queue, [], 'every scripted batch must run');
    return out;
  } };
}

test('default shadows the opportunity but preserves the same-frame wrapped-title proof', async () => {
  const { read } = harness();
  const r = await read(7, [junk, '', wrapped]);
  assert.equal(r.candidates[0].status, 'ready');
  assert.equal(r.results[0].scryfallId, 'ob');
  assert.equal(r.timings.rec_calls, 3);
  assert.equal(r.timings.title_fresh.decision, 'shadow');
  assert.equal(r.timings.title_fresh.named, true);
  assert.ok(Number.isFinite(r.timings.title_fresh.rescue_ms));
});

test('replay defers once, emits no identity, and pays rescue debt despite duplicate and empty frames', async () => {
  const { read } = harness({ replayFreshTitle: true });
  const r = await read(8, [junk, '_']);
  assert.equal(r.candidates[0].status, 'ready');
  assert.equal(r.timings.rec_calls, 2);
  assert.equal(r.results[0].ok, false);
  assert.equal(r.results[0].title, null);
  assert.deepEqual(r.results[0].title_raw.map(e => e[2]).sort(), [1, 1, 2, 2, 2]);
  assert.equal(r.timings.title_fresh.decision, 'deferred');
  assert.equal((await read(8, [])).candidates[0].duplicate, true);
  assert.deepEqual((await read(9, [], { quad: null })).candidates, []);
  const f = await read(10, [junk, '', wrapped]);
  assert.equal(f.results[0].scryfallId, 'ob');
  assert.equal(f.timings.title_fresh.decision, 'followup');
  assert.equal(f.timings.title_fresh.from, 8);
  assert.equal(f.timings.title_fresh.named, true);
});

test('partial text on either pass and wide art boxes keep two-line rescue immediately', async () => {
  const wide = [{ x: 20, y: 100 }, { x: 180, y: 100 }, { x: 180, y: 180 }, { x: 20, y: 180 }];
  for (const [first, tight, quad] of [['oboro palace in', '', portrait], ['', 'oboro palace in', portrait], [junk, '', wide]]) {
    const r = await harness({ replayFreshTitle: true }).read(1, [first, tight, wrapped], { quad });
    assert.equal(r.results[0].scryfallId, 'ob');
    assert.equal(r.timings.title_fresh, undefined);
  }
});

test('a clean tight read after blank first is not deferred; shutter and fingerprint frames never defer', async () => {
  const named = await harness({ replayFreshTitle: true }).read(1, ['', name]);
  assert.equal(named.results[0].scryfallId, 'ob');
  assert.equal(named.timings.rec_calls, 2);
  for (const [id, requireStill] of [[1, false], ['p123', true], [null, true]]) {
    const r = await harness({ replayFreshTitle: true }).read(id, ['', '', wrapped], { requireStill });
    assert.equal(r.results[0].scryfallId, 'ob');
    assert.equal(r.timings.title_fresh, undefined);
  }
});

test('shadow measures fruitless rescue; persistent junk gets at most one consecutive proposal', async () => {
  const { read, reader } = harness();
  for (const [id, decision] of [[4, 'shadow'], [5, 'followup'], [6, 'shadow']]) {
    const r = await read(id, ['', '', '']);
    assert.equal(r.timings.title_fresh.decision, decision);
    assert.equal(r.timings.title_fresh.named, false);
    assert.equal(r.results[0].error, 'no confident card title');
  }
  reader.reset();
  assert.equal((await read(1, ['', '', ''])).timings.title_fresh.decision, 'shadow');
});
