import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { gunzipSync } from 'node:zlib';
import { createReader } from '../../../shared/clientScan/pipeline.mjs';
import { loadIndex } from '../../../shared/clientScan/text.mjs';
import { planWordCheck, confirmWordCheck } from '../../../shared/clientScan/variantFooter.mjs';

const title = 'saruman the white';
// Run the same trajectories with the complete production session index when supplied.
const ix = process.env.SCAN_WITNESS_INDEX ? loadIndex(JSON.parse(gunzipSync(readFileSync(process.env.SCAN_WITNESS_INDEX)))) : loadIndex({
  names: [title], canon: {}, excluded: [], sets: ['ltr', 'm21', 'con'], uniqueAlias: {}, byTitle: { [title]: [0, 1] },
  printings: [['1bfccbab-29fa-4e92-8919-6cd4815fb655', 'ltr', '67'], ['64a5787a-fc14-4758-8dea-828cd22daa04', 'ltr', '518'], ['max', 'ltr', '600']],
});
const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789- /&©'];
const width = 200, height = 280, data = new Uint8ClampedArray(width * height * 4);
for (let i = 0; i < data.length; i++) data[i] = (i % 4 === 3 || ((i >> 3) + (Math.floor(i / (width * 4)) >> 1)) % 2) ? 255 : 0;
const quad = [[40, 28], [160, 28], [160, 252], [40, 252]].map(([x, y]) => ({ x, y }));
function camera(index = ix) {
  let batches, frameId = 0;
  const rec = { inputNames: ['x'], outputNames: ['y'], async run({ x }) {
    const texts = batches.shift() || [], n = x.dims[0], steps = 2 * Math.max(0, ...texts.map(t => t.length)) + 1;
    const data = new Float32Array(n * steps * chars.length);
    for (let b = 0; b < n; b++) for (let s = 0; s < steps; s++) data[(b * steps + s) * chars.length + (s % 2 ? chars.indexOf(texts[b]?.[(s - 1) / 2] ?? '') : 0)] = 1;
    return { y: { data, dims: [n, steps, chars.length] } };
  } };
  const ort = { Tensor: class { constructor(_type, _data, dims) { this.dims = dims; } } };
  const reader = createReader({ ort, rec, chars, index, refineCorners: false, listStamp: false });
  const scan = async (first, { name = title, last, auto = false } = {}) => {
    batches = [[name], first, [], [], [], [], [last || '']];
    return (await reader.read({ data, width, height }, null, { frameId: ++frameId, quad, requireStill: auto })).results[0];
  };
  scan.reset = reader.reset;
  return scan;
}
const miss = r => assert.equal(r.ok, false, JSON.stringify(r));
const plains = process.env.SCAN_WITNESS_INDEX ? ix : loadIndex({ names: ['plains'], canon: {}, excluded: [], sets: ['zen', 'md1'], uniqueAlias: {}, byTitle: { plains: [0, 1, 2, 3, 4] },
  printings: [['md1-19', 'md1', '19'], ['full', 'zen', '230'], ['regular', 'zen', '230a'], ['full2', 'zen', '231'], ['regular2', 'zen', '231a'], ['max', 'zen', '249']] });
test('ZEN Plains: repeated copyright fragments cannot prove MD1 19, even across frames', async () => {
  for (const fragment of ['&019', ' & 0 19', '&0 19', '©019']) {
    const scan = camera(plains);
    for (const first of [[fragment], [fragment], [fragment, '& 1993-2009 wizards of th', fragment], ['md1 en', fragment]]) {
      const r = await scan(first, { name: 'plains' }); miss(r); assert.equal(r.scryfallId, undefined);
    }
  }
});
test('an independent collector 019 is still evidence on a frame with copyright text', async () => {
  for (const first of [['019', '019'], ['md1 en', '019'], ['md1 en', '019', '&019']]) {
    const r = await camera(plains)(first, { name: 'plains' }); assert.deepEqual([r.set, r.num], ['md1', '19']);
  }
});
test('a parsed foreign set vetoes complementary confirmation, on this or a retained frame', async () => {
  for (const code of ['m21 en', 'm21', 'm21en']) miss(await camera()(['0518', code], { last: 'ltr-en' }));
  const scan = camera(); miss(await scan(['m21 en'])); miss(await scan(['0518'], { last: 'ltr-en' }));
  // A normal-stage exact pair or repeated collector cannot bypass the veto.
  for (const raws of [['m21 en', 'ltr en', '0518'], ['0518', 'm21 en', '0518']]) {
    const r = await camera()(raws); miss(r); assert.ok(r.blocked_via);
  }
});
test('bounded foreign fields veto without reading set-code substrings out of words', async () => {
  for (const field of ['u 0518 m21', 'm21 0518', 'u 0518-m21', '0518 m21 en artist']) {
    miss(await camera()([field, 'ltr en']));
  }
  for (const safe of ['control', 'xm21x']) assert.equal((await camera()(['u 0518', 'ltr en', safe])).num, '518');
});
test('a vetoed proof cannot shed its conflict during stationary collector-only retries', async () => {
  for (const auto of [false, true]) {
    const scan = camera(); miss(await scan(['m21 en', '0518', 'ltr en'], { auto }));
    // One weak read is not reconciliation; neither are repeated weak reads.
    for (let i = 0; i < 10; i++) miss(await scan(['0518'], { auto }));
    scan.reset();
    assert.equal((await scan(['ltr en', '0518'], { auto })).num, '518');
  }
});
test('a first-stage set+collector cannot overrule a strong opposing collector of this title', async () => {
  const name = 'wrath of god';
  const index = process.env.SCAN_WITNESS_INDEX ? ix : loadIndex({ names: [name], canon: {}, excluded: [], sets: ['10e', '8ed'], uniqueAlias: {}, byTitle: { [name]: [0, 1] },
    printings: [['tenth', '10e', '61'], ['eighth', '8ed', '58']] });
  for (const opposed of [['058/350'], ['058/350r'], ['0058', '0058']]) {
    const r = await camera(index)(['10e en', '0061', ...opposed], { name });
    miss(r); assert.ok(r.collector_conflict);
  }
  assert.equal((await camera(index)(['10e en', '0061'], { name })).num, '61');
});
test('physical twins cannot offer a narrowed picker over contradictory footer fields', async () => {
  const index = loadIndex({ names: [title], canon: {}, excluded: [], sets: ['ltr', 'm21', 'plst'], uniqueAlias: {}, byTitle: { [title]: [0, 1, 2] },
    printings: [['base', 'ltr', '518'], ['sheet', 'plst', 'LTR-518'], ['other', 'm21', '67']] });
  for (const field of ['u 0518 m21', '067/350']) {
    const r = await camera(index)(['ltr en', '0518', field]);
    miss(r); assert.equal(r.choices, undefined, JSON.stringify(r));
  }
  assert.equal((await camera(index)(['ltr en', '0518'])).choices.length, 2);
});
test('two decodings of one Zeta field are not an independent opposing collector', async () => {
  const name = 'thought scour';
  const index = loadIndex({ names: [name], canon: {}, excluded: [], sets: ['slz', 'sch'], uniqueAlias: {}, byTitle: { [name]: [0, 1] },
    printings: [['zeta', 'slz', '31'], ['other', 'sch', '51']] });
  const field = 'slz en c oosi'; // oosi could be either 0031 or 0051
  assert.equal((await camera(index)([field, field], { name })).scryfallId, 'zeta');
  // The separate N/T field is still a veto, even when it shares the crop.
  const r = await camera(index)([`${field} 051/300`, field], { name });
  miss(r); assert.ok(r.collector_conflict);
});
test('an earlier collector cannot identify a nearby same-title frame that reads only the common set', async () => {
  for (const auto of [false, true]) {
    const scan = camera(); miss(await scan(['0518'], { auto })); miss(await scan(['ltr en'], { auto }));
    assert.equal((await scan(['ltr en', '0067'], { auto })).num, '67');
  }
});
test('same-frame complementary proof and a genuine current-frame vote still resolve', async () => {
  assert.equal((await camera()(['0518'], { last: 'ltr-en' })).num, '518');
  const scan = camera(); miss(await scan(['0518'])); assert.equal((await scan(['0518'])).num, '518');
  const vote = camera(); miss(await vote(['518813'])); assert.equal((await vote(['518924'])).num, '518');
  const conflict = camera(); miss(await conflict(['518813', '067824'])); miss(await conflict(['518924']));
});
test('combined set/number variants cannot borrow the missing distinguishing field', async () => {
  const index = loadIndex({ names: [title], canon: {}, excluded: [], sets: ['ltr', 'm21'], uniqueAlias: {}, byTitle: { [title]: [0, 1, 2] },
    printings: [['a', 'ltr', '518'], ['b', 'ltr', '67'], ['c', 'm21', '518']] });
  for (const [a, b] of [['0518', 'ltr en'], ['ltr en', '0518']]) {
    const scan = camera(index); miss(await scan([a])); miss(await scan([b]));
    assert.equal((await scan(['ltr en', '0518'])).scryfallId, 'a');
  }
});
test('the canonical title cannot refresh or recreate a similar printed alias', async () => {
  const alias = `${title} x`;
  const index = loadIndex({ names: [title, alias], canon: { 1: title }, excluded: [], sets: ['ltr'], byTitle: { [title]: [0, 1] },
    uniqueAlias: { [title]: [[alias, 1]] }, printings: [['regular', 'ltr', '67'], ['alt', 'ltr', '518']] });
  const scan = camera(index); assert.equal((await scan([], { name: alias })).scryfallId, 'alt');
  miss(await scan([])); miss(await camera(index)([]));
});

test('a pooled number retains a fresh distinguishing set but cannot supply one', async () => {
  const index = loadIndex({ names: [title], canon: {}, excluded: [], sets: ['ltr', 'm21'], uniqueAlias: {}, byTitle: { [title]: [0, 1] },
    printings: [['ltr-copy', 'ltr', '518'], ['m21-copy', 'm21', '518']] });
  const scan = camera(index); miss(await scan(['0518']));
  assert.equal((await scan(['ltr en'])).scryfallId, 'ltr-copy');
  const swapped = camera(index); miss(await swapped(['ltr en'])); miss(await swapped(['0518']));
});

test('Aeve saved frame: a wider read of the same rules row distinguishes a clipped word from a foreign set', () => {
  const name = 'aeve progenitor ooze';
  const index = loadIndex({ names: [name], canon: {}, excluded: [], sets: ['mh2', 'pmh2', 'con', 'm21'], byTitle: { [name]: [0, 1, 2, 3] }, uniqueAlias: {},
    printings: [['base', 'mh2', '148'], ['retro', 'mh2', '409'], ['variant', 'mh2', '459'], ['promo', 'pmh2', '148s']] });
  const read = text => ({ text, conf: 0.96 });
  const rects = [[0, 0.22, 0.86, 0.89], [0, 0.22, 0.84, 0.87]];
  const p = code => planWordCheck(index, [0], ['148/50', code].map(read), rects);
  const check = (a, b, nt) => confirmWordCheck(index, name, [0], p('con'), [a, b, nt].map(read));
  assert.equal(check('contror.', 'contor.', '148/303R'), true);
  for (const code of ['con en', 'con-en', 'm21', 'm21en']) assert.equal(p(code), null);
  assert.equal(planWordCheck(index, [0], ['148/50', 'con'].map(read), [...rects].reverse()), null, 'not above the collector');
  for (const [a, b, nt] of [['con', 'contor.', '148/303R'], ['con en', 'control.', '148/303'], ['conenartist.', 'control.', '148/303'],
    ['contror.', 'contor.', '409/450'], ['contror.', 'contor.', '148/50'], ['contror.', 'contor.', '148/999']]) assert.equal(check(a, b, nt), false);
});
