import test from 'node:test';
import assert from 'node:assert/strict';
import { loadIndex, footerNumbers, footerNumbersPadded, strongNumbers, footerCodes, resolveFooter, maskSetCodes, voteFooter } from '../../../shared/clientScan/text.mjs';
import { guessNumbers } from '../../../shared/clientScan/guess.mjs';
import { createReader, CORN_SIZE, sceneFingerprint, sameScene } from '../../../shared/clientScan/pipeline.mjs';

// Issue #179: collector-number edge cases B1 / B3 / B4 and the outline cost
// on empty frames.

const ix = () => loadIndex({
  names: ['shock', 'grief', 'fury'], canon: {}, excluded: [], sets: ['m21', '2x2', 'sta', 'mh2'],
  printings: [['shock-m21', 'm21', '21'], ['shock-sta', 'sta', '44'], ['shock-2x2', '2x2', '2'], ['grief', 'mh2', '87'], ['fury', 'mh2', '126']],
  byTitle: { shock: [0, 1, 2], grief: [3], fury: [4] }, uniqueAlias: {},
});

// --- B1: set-code digits are not collector numbers -------------------------
test('#179 B1: digits inside a set code are never collector numbers', () => {
  const x = ix();
  assert.ok(footerNumbers(['M21·EN']).includes('21'), 'premise: the bare parser reads #21');
  assert.deepEqual(footerNumbers(['M21·EN'], x), []);
  assert.deepEqual(footerNumbers(['M21 EN'], x), []);
  assert.deepEqual(footerNumbers(['M21EN'], x), []);
  assert.deepEqual(footerNumbers(['2X2 • EN'], x), []);
  assert.equal(strongNumbers(['M21·EN', 'M21 EN'], x).size, 0, 'two strips of the code line are not two reads of #21');
  assert.deepEqual(footerNumbersPadded(['M21·EN'], x), []);
  assert.deepEqual([...guessNumbers(['M21·EN', 'M21·EN'], x).keys()], []);
  // The code itself is still read, and a real number next to it still counts.
  assert.deepEqual(footerCodes(x, ['M21·EN']), ['m21']);
  assert.deepEqual(footerNumbers(['0021 M', 'M21·EN'], x), ['21']);
  assert.deepEqual(footerNumbers(['044/281 C', 'M21·EN'], x), ['44']);
  // Not a set code: left alone (a rarity letter glued to a padded number).
  assert.deepEqual(footerNumbers(['R0264'], x), footerNumbers(['R0264']));
  assert.equal(maskSetCodes(x, 'R0264'), 'R0264');
  assert.equal(maskSetCodes(x, 'M21·EN'), '   ·EN');
});

test('#179 B1: a footer that only read the set code proves no printing', () => {
  const x = ix();
  const raws = ['M21·EN', 'M21·EN'];
  // Old parse: code m21 + "number" 21 = M21 #21 for Shock, a wrong exact proof
  // whenever the card in hand is another printing.
  assert.equal(resolveFooter(x, 'shock', footerCodes(x, raws), footerNumbersPadded(raws), strongNumbers(raws)), 0, 'premise');
  assert.equal(resolveFooter(x, 'shock', footerCodes(x, raws), footerNumbersPadded(raws, x), strongNumbers(raws, x)), null);
  assert.equal(voteFooter(x, 'shock', [['2X2 EN 002'], ['2X2·EN']]), null, 'a code token never votes for its own digits');
});

// --- pipeline fakes ----------------------------------------------------------
function fake(textFor, { corners = [0.2, 0.1, 0.8, 0.1, 0.8, 0.9, 0.2, 0.9], index = ix(), present = () => true } = {}) {
  const ort = { Tensor: class { constructor(t, d, s) { this.data = d; this.dims = s; } } };
  const cornelius = { run: async () => ({ corners: { data: present() ? corners : [0, 0, 0, 0, 0, 0, 0, 0] }, sharpness: { data: [present() ? 0.9 : 0] } }) };
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789/ '];
  let calls = 0;
  const rec = {
    inputNames: ['x'], outputNames: ['y'],
    run: async ({ x }) => {
      calls++;
      const n = x.dims[0], texts = Array.from({ length: n }, () => textFor(calls, n));
      const steps = Math.max(1, ...texts.map(t => t.length)) * 2 + 1, classes = chars.length;
      const data = new Float32Array(n * steps * classes);
      for (let b = 0; b < n; b++) for (let s = 0; s < steps; s++) data[(b * steps + s) * classes + (s % 2 ? chars.indexOf(texts[b][(s - 1) / 2] ?? '') : 0)] = 1;
      return { y: { data, dims: [n, steps, classes] } };
    },
  };
  const reader = createReader({ ort, cornelius, rec, chars, index, refineCorners: false, clock: () => 0, listStamp: false });
  return { reader, calls: () => calls };
}
function sharpFrame(w = 200, h = 280) {
  const data = new Uint8ClampedArray(w * h * 4);
  for (let y = 0; y < h; y++) for (let x = 0; x < w; x++) { const i = (y * w + x) * 4, v = ((x >> 1) + (y >> 1)) % 2 ? 255 : 0; data[i] = data[i + 1] = data[i + 2] = v; data[i + 3] = 255; }
  return { data, width: w, height: h };
}
const small = new Uint8ClampedArray(CORN_SIZE * CORN_SIZE * 4);

test('#179 B1: pipeline: a footer reading only "M21 EN" never proves M21 #21', async () => {
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : 'm21 en'));
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(res.ok, false, JSON.stringify(res));
  assert.equal(res.title, 'shock');
});

// --- B3: the art-signature cache never emits an identity without OCR ---------
test('#179 B3: a carried identity is re-emitted only after this frame\'s title names it', async () => {
  let title = 'grief';
  const { reader, calls } = fake((c, n) => (n === 2 || n === 3 ? title : 'zz'));
  const a = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(a.ok, true); assert.equal(a.title, 'grief');
  const n0 = calls();
  const b = await reader.read(sharpFrame(), small);
  assert.equal(b.results[0].cached, true, 'same card: carried');
  assert.equal(calls(), n0 + 1, 'after exactly one title-confirm call');
  assert.equal(b.timings.cache_confirm, 1);
  // Another card laid at the same spot with the same art signature (the fake
  // frame is identical): the old cache emitted Grief again with no OCR.
  title = 'fury';
  const c = await reader.read(sharpFrame(), small);
  assert.notEqual(c.results[0].cached, true, 'a different title is never carried');
  assert.equal(c.results[0].title, 'fury', JSON.stringify(c.results[0]));
  assert.equal(c.timings.cache_confirm, 0);
});

test('#179 B3: an unreadable title on the confirm call drops the carried identity', async () => {
  let title = 'grief';
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? title : 'zz'));
  assert.equal((await reader.read(sharpFrame(), small)).results[0].ok, true);
  title = '';
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(r.cached, true);
  assert.equal(r.ok, false);
});

// --- B4: the in-frame footprint check applies to every quad ------------------
test('#179 B4: a card inside the 1% band whose padded strips leave the frame never reads clamped pixels', async () => {
  // Bottom edge 5.6 px above a 280 px frame (> the 2.8 px band, so not a
  // near-edge card): the padded footer rows (7.9% below the outline) project
  // past the frame. Old code sampled them from repeated edge rows.
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : '044/281 c sta en'), { corners: [0.2, 0.1, 0.8, 0.1, 0.8, 0.98, 0.2, 0.98] });
  const out = await reader.read(sharpFrame(), small);
  const res = out.results[0];
  assert.equal(out.candidates[0].near_edge, undefined, 'premise: not a near-edge card');
  assert.ok(out.timings.pad_fit || res.near_edge_partial, `stage re-projected or skipped whole: ${JSON.stringify(out.timings)}`);
  if (res.ok) assert.equal(res.scryfallId, 'shock-sta');
});

// --- outline cost on empty frames -------------------------------------------
test('#179: an unchanged empty scene skips the paper outline, a bounded number of times', async () => {
  const { reader } = fake(() => '', { present: () => false });
  const scene = new Uint8ClampedArray(CORN_SIZE * CORN_SIZE * 4).fill(90);
  const runs = () => reader.stats.outlineRuns;
  for (let i = 0; i < 5; i++) assert.equal(await reader.probe(scene, 4, 1920, 1080), null);
  // 1 run, 3 skips, then a forced re-run.
  assert.equal(runs(), 2);
  // A card-sized change (here a bright rectangle over ~12% of the frame)
  // is looked for at once.
  const withCard = Uint8ClampedArray.from(scene);
  for (let y = 100; y < 260; y++) for (let x = 150; x < 260; x++) { const o = (y * CORN_SIZE + x) * 4; withCard[o] = withCard[o + 1] = withCard[o + 2] = 240; }
  const before = runs();
  await reader.probe(withCard, 4, 1920, 1080);
  assert.equal(runs(), before + 1);
  // reset() forgets the empty scene.
  reader.reset();
  const r0 = runs();
  await reader.probe(withCard, 4, 1920, 1080);
  assert.equal(runs(), r0 + 1);
});

test('#179: sameScene tolerates sensor noise but not a card-sized change', () => {
  const a = new Uint8ClampedArray(CORN_SIZE * CORN_SIZE * 3);
  for (let i = 0; i < a.length; i++) a[i] = 100 + ((i * 7919) % 9) - 4;
  const b = a.map((v, i) => v + ((i * 104729) % 7) - 3);
  assert.equal(sameScene(sceneFingerprint(a, 3), sceneFingerprint(b, 3)), true);
  const c = Uint8ClampedArray.from(a);
  // 4% of the frame (the outline's minimum card) brighter by 60 levels.
  for (let y = 0; y < 77; y++) for (let x = 0; x < 77; x++) for (let k = 0; k < 3; k++) c[(y * CORN_SIZE + x) * 3 + k] += 60;
  assert.equal(sameScene(sceneFingerprint(a, 3), sceneFingerprint(c, 3)), false);
});
