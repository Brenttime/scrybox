import test from 'node:test';
import assert from 'node:assert/strict';
import { createReader } from '../../../shared/clientScan/pipeline.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';

const title = 'flickering hound';
const regular = ['686f3a25-305d-4f02-8972-eba7b8e9635f', 'fra', '7'];
const alternate = ['4ac7452d-92b0-4532-96ed-a510a354b31f', 'fra', '359'];
const promo = ['a52af69b-f061-4db8-b566-1f48be50f7f0', 'pfra', '7p'];
function index(printings, pool = printings.map((_, i) => i)) {
  return loadIndex({ names: [title], canon: {}, excluded: [], sets: [...new Set(printings.map(p => p[1]))],
    byTitle: { [title]: pool }, uniqueAlias: {}, printings });
}

// Only OCR is scripted; exercise the production reader, including its carry.
function reader(index, observedTitle = title, options = {}) {
  const width = 200, height = 280, data = new Uint8ClampedArray(width * height * 4);
  for (let i = 0; i < data.length; i++) data[i] = i % 4 === 3 || (((i >> 3) + (Math.floor(i / (4 * width)) >> 1)) % 2) ? 255 : 0;
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789 '];
  let stage, footer, frameId = 0;
  const rec = { inputNames: ['x'], outputNames: ['y'], run: async ({ x }) => {
    const text = stage++ === 0 ? observedTitle : footer;
    const steps = text.length * 2 + 1, classes = chars.length, batch = x.dims[0];
    const logits = new Float32Array(batch * steps * classes);
    for (let b = 0; b < batch; b++) for (let i = 0; i < steps; i++) logits[(b * steps + i) * classes + (i % 2 ? chars.indexOf(text[(i - 1) / 2]) : 0)] = 1;
    return { y: { data: logits, dims: [batch, steps, classes] } };
  } };
  const ort = { Tensor: class { constructor(_type, data, dims) { this.data = data; this.dims = dims; } } };
  const camera = createReader({ rec, ort, index, chars, refineCorners: false, listStamp: false, ...options });
  const quad = [[40, 28], [160, 28], [160, 252], [40, 252]].map(([x, y]) => ({ x, y }));
  return async text => {
    stage = 0; footer = text;
    return (await camera.read({ data, width, height }, null, { quad, frameId: ++frameId })).results[0];
  };
}
function picker(result, rows) {
  assert.equal(result.ok, false); assert.equal(result.scryfallId, undefined);
  assert.deepEqual(result.choices.map(c => c.scryfallId).sort(), rows.map(p => p[0]).sort());
}
test('base footer cannot identify the original over its stamped promo', async () => {
  picker(await reader(index([regular, alternate, promo]))('fra en u 0007'), [regular, promo]);
});
test('a unique title projection must not prove or carry the base ID', async () => {
  const scan = reader(index([regular, promo], [0]));
  picker(await scan(''), [regular, promo]); picker(await scan(''), [regular, promo]);
});
test('a unique printed alias does not exclude a stamped copy of that printing', async () => {
  const alias = 'scripted printed alias';
  const ix = loadIndex({ names: [title, alias], canon: { 1: title }, excluded: [], sets: ['fra', 'pfra'],
    byTitle: { [title]: [0, 1, 2] }, uniqueAlias: { [title]: [[alias, 0]] }, printings: [regular, alternate, promo] });
  picker(await reader(ix, alias)(''), [regular, promo]);
});
test('a footer picker includes List and both stamped promo types', async () => {
  const list = ['list', 'plst', 'FRA-7'], prerelease = ['prerelease', 'pfra', '7s'];
  picker(await reader(index([regular, alternate, promo, list, prerelease]))('fra en u 0007'), [regular, promo, list, prerelease]);
});
test('unchanged ID: separately numbered alternate remains proved', async () => {
  assert.equal((await reader(index([regular, alternate, promo]))('fra en u 0359')).scryfallId, alternate[0]);
});
test('unchanged ID: independent List stamp still proves the sheet printing', async () => {
  const list = ['sheet-id', 'plst', 'FRA-7'];
  const scan = reader(index([regular, alternate, promo, list]), title, {
    listStamp: true, stampReader: () => ({ verdict: 'present', ncc: 1, contrast: 2, sharp: 90 }),
  });
  assert.equal((await scan('fra en u 0007')).scryfallId, list[0]);
});
test('reading the catalog-only suffix does not certify the promo either', async () => {
  const result = await reader(index([regular, alternate, promo]))('pfra en u 0007p');
  assert.equal(result.ok, false); assert.equal(result.scryfallId, undefined);
});
test('unchanged ID: a duplicate row is not a different printing', async () => {
  assert.equal((await reader(index([regular, alternate, [regular[0], 'pfra', '7p']]))('fra en u 0007')).scryfallId, regular[0]);
});
test('unchanged ID: arbitrary set suffixes and embedded digits are not promo overlays', async () => {
  const ix = index([regular, alternate, ['other', 'xfra', '7'], ['insert', 'pfra', 'A7-2']]);
  assert.equal((await reader(ix)('fra en u 0007')).scryfallId, regular[0]);
});
test('104k-entry proof inspects no unrelated printing after index load', async () => {
  const rows = [regular, alternate, promo, ...Array.from({ length: 104000 }, (_, i) => [`filler-${i}`, 'zzz', String(i)])];
  const ix = index(rows, [0, 1, 2]);
  ix.printings = new Proxy(ix.printings, { get(a, k) {
    if (typeof k === 'string' && /^\d+$/.test(k)) assert.ok(+k < 3, `unrelated printing accessed: ${k}`);
    return a[k];
  } });
  picker(await reader(ix)('fra en u 0007'), [regular, promo]);
});
