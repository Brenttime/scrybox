import test from 'node:test';
import assert from 'node:assert/strict';
import { createReader } from '../../../shared/clientScan/pipeline.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';

const title = 'flickering hound';
const regular = ['686f3a25-305d-4f02-8972-eba7b8e9635f', 'fra', '7'];
const alternate = ['4ac7452d-92b0-4532-96ed-a510a354b31f', 'fra', '359'];
const promo = ['a52af69b-f061-4db8-b566-1f48be50f7f0', 'pfra', '7p'];
function index(printings, pool = printings.map((_, i) => i), titleName = title) {
  return loadIndex({ names: [titleName], canon: {}, excluded: [], sets: [...new Set(printings.map(p => p[1]))],
    byTitle: { [titleName]: pool }, uniqueAlias: {}, printings });
}

// Only OCR is scripted; exercise the production reader, including its carry.
function reader(index, observedTitle = title, options = {}) {
  const width = 200, height = 280, data = new Uint8ClampedArray(width * height * 4);
  for (let i = 0; i < data.length; i++) data[i] = i % 4 === 3 || (((i >> 3) + (Math.floor(i / (4 * width)) >> 1)) % 2) ? 255 : 0;
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789 /'];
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
const plains = [
  ['58a735c9-08a1-4950-bf8c-ed1cfba76765', 'bfz', '250'],
  ['84908444-ee0f-430b-9a5e-f6810aa8bce1', 'bfz', '250a'],
];
for (const projected of [0, 1]) {
  test(`BFZ ${plains[projected][2]}: a projected unique title or alias cannot identify the art`, async () => {
    const scan = reader(index(plains, [projected], 'plains'), 'plains');
    picker(await scan(''), plains); picker(await scan(''), plains);
    const alias = 'printed plains';
    const ix = loadIndex({ names: ['plains', alias], canon: { 1: 'plains' }, excluded: [], sets: ['bfz'],
      byTitle: { plains: [0, 1] }, uniqueAlias: { plains: [[alias, projected]] }, printings: plains });
    picker(await reader(ix, alias)(''), plains);
  });
}
test('BFZ footer is a picker in either catalog order, including an apparent suffix', async () => {
  for (const rows of [plains, [...plains].reverse()]) {
    // The production fraction parser checks its denominator against the set maximum.
    const ix = index([...rows, ['forest', 'bfz', '274']], [0, 1], 'plains');
    const scan = reader(ix, 'plains');
    picker(await scan('bfz en l 0250'), plains);
    picker(await scan('250/274 l bfz en'), plains);
    const result = await scan('bfz en 250a');
    assert.equal(result.ok, false); assert.equal(result.scryfallId, undefined);
  }
});
test('a BFZ footer choice retains its List sibling and both arts', async () => {
  const sheet = ['sheet', 'plst', 'BFZ-250'];
  picker(await reader(index([...plains, sheet], undefined, 'plains'), 'plains')('bfz en l 0250'), [...plains, sheet]);
});
test('the title-only escape picker expands BFZ rows omitted from the title projection', async () => {
  const sheet = ['sheet', 'plst', 'BFZ-250'];
  const rows = [...plains, sheet];
  const result = await reader(index(rows, [0, 2], 'plains'), 'plains')('');
  assert.equal(result.ok, false);
  assert.deepEqual(result.title_choices.map(c => c.scryfallId).sort(), rows.map(row => row[0]).sort());
});
test('a missing BFZ sibling is not evidence for the indexed art', async () => {
  for (const row of plains) {
    const result = await reader(index([row], undefined, 'plains'), 'plains')('');
    assert.equal(result.ok, false); assert.equal(result.scryfallId, undefined);
    assert.ok(!result.choices?.length, 'do not offer a single known-wrong-or-right choice');
  }
});
test('a printed ZEN suffix is not a BFZ-style collision', async () => {
  const rows = [['full', 'zen', '230'], ['regular', 'zen', '230a']];
  assert.equal((await reader(index(rows, undefined, 'plains'), 'plains')('zen en 230')).scryfallId, rows[0][0]);
  // The guard must not collapse catalog IDs, even when the title projection is unique.
  assert.equal((await reader(index(rows, [1], 'plains'), 'plains')('')).scryfallId, rows[1][0]);
});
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
