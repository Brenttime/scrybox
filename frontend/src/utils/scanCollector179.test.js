import test from 'node:test';
import assert from 'node:assert/strict';
import { loadIndex, footerNumbers, footerNumbersPadded, paddedNumbers, strongNumbers, footerCodes, resolveFooter, setCodeSpans, retroNumberAt, inSetCode, voteFooterGroup, scopeDigitCodes } from '../../../shared/clientScan/text.mjs';
import { createReader, CORN_SIZE, sceneFingerprint, sameScene, footerGroup, retroProvable } from '../../../shared/clientScan/pipeline.mjs';

// Issue #179: collector-number edge cases B1 / B3 / B4 and the outline cost
// on empty frames.

const ix = () => loadIndex({
  names: ['shock', 'grief', 'fury'], canon: {}, excluded: [], sets: ['m21', '2x2', 'sta', 'mh2'],
  printings: [['shock-m21', 'm21', '21'], ['shock-sta', 'sta', '44'], ['shock-2x2', '2x2', '2'], ['grief', 'mh2', '87'], ['fury', 'mh2', '126'], ['shock-m21-274', 'm21', '274']],
  byTitle: { shock: [0, 1, 2, 5], grief: [3], fury: [4] }, uniqueAlias: {},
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
  // The code itself is still read, and a real number next to it still counts.
  assert.deepEqual(footerCodes(x, ['M21·EN']), ['m21']);
  assert.deepEqual(footerNumbers(['0021 M', 'M21·EN'], x), ['21']);
  assert.deepEqual(footerNumbers(['044/281 C', 'M21·EN'], x), ['44']);
  // Not a set code: left alone (a rarity letter glued to a padded number).
  assert.deepEqual(footerNumbers(['R0264'], x), footerNumbers(['R0264']));
  assert.deepEqual(setCodeSpans(x, 'R0264'), []);
  // Separators do not hide the code: footerCodes reads m21 from 'M 21 EN',
  // so that '21' is the code (review R1-B2); a clipped 'M21E' too.
  assert.deepEqual(footerNumbers(['M 21 EN'], x), []);
  assert.deepEqual(footerNumbers(['M21E'], x), []);
  // Tokens keep their boundaries (review R1-B1): the total of 'M21/274' is
  // never a number, and a code never glues a rarity to digits after it.
  assert.deepEqual(footerNumbers(['M21/274'], x), []);
  assert.deepEqual(strongNumbers(['M21/274', 'M21/274'], x).size, 0);
  assert.deepEqual(paddedNumbers(['C M21 OOSI'], x), paddedNumbers(['C M21 OOSI']));
  assert.deepEqual(paddedNumbers(['C M21 OOSI'], x), []);
  // Retro lines: the selected token's own span decides.
  const at = (t) => { const r = retroNumberAt(t); return r && inSetCode(x, t, r.start, r.end); };
  assert.equal(at('2020 wizards m21'), true);
  assert.equal(at('  Wizards of the Coast 274'), false);
  assert.equal(retroNumberAt('  Wizards of the Coast 274').start, 23);
});

test('#179 B1: set-code digits never prove, change or complete a footer group; they may still veto', () => {
  const x = ix();
  const raws = ['M21·EN', 'M21·EN'];
  // Old parse: code m21 + "number" 21 = M21 #21 for Shock, a wrong exact proof
  // whenever the card in hand is another printing.
  assert.equal(resolveFooter(x, 'shock', footerCodes(x, raws), footerNumbersPadded(raws), strongNumbers(raws)), 0, 'premise');
  assert.equal(footerGroup(x, 'shock', raws), null);
  assert.equal(footerGroup(x, 'shock', ['M 21 EN']), null);
  assert.equal(footerGroup(x, 'shock', ['M21/274']), null, 'the total after a code is not #274');
  // A real number still proves, as before ...
  assert.deepEqual(footerGroup(x, 'shock', ['STA·EN', '044/281 C']), [1]);
  // ... but where the code's own digits name another printing of the title
  // (Shock M21 #21), they still veto exactly as the old parse did: the old
  // reads were ambiguous here, so they stay unresolved (never a new proof).
  assert.equal(footerGroup(x, 'shock', ['M21·EN', '274/274 R']), null);
  // The old parse made this ambiguous (M21 #21 vs STA #44): it stays so.
  assert.equal(resolveFooter(x, 'shock', footerCodes(x, ['m21 en', 'sta 044']), footerNumbersPadded(['m21 en', 'sta 044']), strongNumbers(['m21 en', 'sta 044'])), null, 'premise');
  assert.equal(footerGroup(x, 'shock', ['m21 en', 'sta 044']), null);
});

// --- pipeline fakes ----------------------------------------------------------
function fake(textFor, { corners = [0.2, 0.1, 0.8, 0.1, 0.8, 0.9, 0.2, 0.9], index = ix(), present = () => true } = {}) {
  const ort = { Tensor: class { constructor(t, d, s) { this.data = d; this.dims = s; } } };
  const cornelius = { run: async () => ({ corners: { data: present() ? corners : [0, 0, 0, 0, 0, 0, 0, 0] }, sharpness: { data: [present() ? 0.9 : 0] } }) };
  const chars = ['', ...'abcdefghijklmnopqrstuvwxyz0123456789/ .'];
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
  const env = { ort, cornelius, rec, chars, index, refineCorners: false, clock: () => 0, listStamp: false };
  const reader = createReader({ ...env });
  reader.__env = env;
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

test('#179 B1: pipeline: a copyright line ending in a set code proves no retro number', async () => {
  // 4-strip batches are the wide and retro stages; everything else unreadable.
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : n === 4 ? '2020 wizards m21' : 'zz'));
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(res.ok, false, JSON.stringify(res));
});

// Review R2 counterexamples (synthetic OCR, the reviewer's scripts).
const shockIx = (printings, byTitle) => loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['m21', 'sta'], printings, byTitle: { shock: byTitle }, uniqueAlias: {} });
// plan(n, k): text for the k-th recognizer batch of n strips (textFor is
// called once per strip, so batches are counted by call number).
const batches = (plan) => { const seen = {}; let last = -1; return (c, n) => { if (c !== last) { last = c; seen[n] = (seen[n] || 0) + 1; } return plan(n, seen[n]); }; };

test('#179 review R2-B1: a retro "m21/274" never proves M21 #21', async () => {
  const index = shockIx([['21', 'm21', '21'], ['217', 'm21', '217'], ['max', 'm21', '300'], ['44', 'sta', '44']], [0, 1, 3]);
  // 4-strip batches: wide first, then retro.
  const { reader } = fake(batches((n, k) => (n === 2 || n === 3 ? 'shock' : n === 4 && k === 2 ? 'm21/274' : 'zz')), { index });
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(r.ok, true, JSON.stringify(r));
});

test('#179 review R2-B2: the pooled vote never joins a code\'s digits ("m21.7" is not #217)', async () => {
  const index = shockIx([['21', 'm21', '21'], ['217', 'm21', '217'], ['max', 'm21', '300'], ['44', 'sta', '44']], [1, 3]);
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : 'm21.7'), { index });
  for (let i = 0; i < 3; i++) {
    const r = (await reader.read(sharpFrame(), small)).results[0];
    assert.notEqual(r.ok, true, `frame ${i}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R2-B3: a proof main made only from code digits stops the frame (no other printing instead)', async () => {
  // Main: first batch 'm21 en' = M21 #21. Rejecting that must not open a
  // later exit that answers STA #21 from the retro '021/300'.
  const index = shockIx([['21a', 'm21', '21'], ['21b', 'sta', '21'], ['maxa', 'm21', '274'], ['maxb', 'sta', '350']], [0, 1]);
  const { reader } = fake(batches((n, k) => (n === 2 || n === 3 ? 'shock' : n === 6 && k === 1 ? 'm21 en' : n === 4 ? '021/300' : 'zz')), { index });
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(r.ok, false, JSON.stringify(r));
  assert.equal(r.code_digits, true);
});

test('#179 review R3-B1: a code-digit stop drops the pooled reads (no later proof from them)', async () => {
  // Shock is printed in J22 too (#179 R15: only the title's own digit codes
  // are set-code digits).
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['j22', 'sta', 'akh'], printings: [['A', 'sta', '22'], ['B', 'akh', '44'], ['C', 'j22', '99']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });
  let f = 0, k = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : f === 1 ? (k++ === 0 ? '044' : 'j22 en') : 'akh'), { index });
  f = 1;
  const a = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(a.ok, false); assert.equal(a.code_digits, true, JSON.stringify(a));
  f = 2;
  const b = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(b.ok, true, `a frame reading only 'akh' proves nothing: ${JSON.stringify(b)}`);
});

test('#179 review R3-B2: a retro number counts only if its own token is outside the code ("wizards m21/21")', async () => {
  const index = shockIx([['21', 'm21', '21'], ['217', 'm21', '217'], ['max', 'm21', '300'], ['44', 'sta', '44']], [0, 1, 3]);
  const { reader } = fake(batches((n, k) => (n === 2 || n === 3 ? 'shock' : n === 4 && k === 2 ? 'wizards m21/21' : 'zz')), { index });
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(r.ok, true, JSON.stringify(r));
});

test('#179 review R3-B3: the pooled vote never counts a set total ("m21.7" + "m21/217")', async () => {
  const index = shockIx([['a', 'm21', '217'], ['b', 'sta', '44'], ['max', 'm21', '300']], [0, 1]);
  let strip = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : n === 4 ? 'zz' : strip++ % 2 ? 'm21/217' : 'm21.7'), { index });
  for (let i = 0; i < 2; i++) {
    const r = (await reader.read(sharpFrame(), small)).results[0];
    assert.notEqual(r.ok, true, `frame ${i}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R3-B4: a verify pass stopped on code digits stays pending', async () => {
  const index = shockIx([['a', 'm21', '21'], ['b', 'sta', '44']], [0, 1]);
  let frame = 0, batch = 0, last = -1;
  const { reader } = fake((c, n) => { if (c !== last) { last = c; batch++; } return n === 2 || n === 3 ? 'shock' : frame === 2 ? 'm21 en' : frame >= 3 && batch === 3 ? 'sta 044' : 'zz'; }, { index });
  const out = [];
  for (frame = 1; frame <= 3; frame++) {
    batch = 0;
    out.push(await reader.read(sharpFrame(), small, { requireStill: true, frameId: frame, guess: { sets: ['m21'] } }));
  }
  assert.equal(out[0].results[0].scryfallId, 'a'); assert.ok(out[0].results[0].guess);
  assert.equal(out[1].timings.guess_verify, 1); assert.equal(out[1].results[0].code_digits, true);
  assert.equal(out[2].timings.guess_verify, 1, 'verify runs again');
  assert.ok(!out[2].timings.pooled_frames, 'the withheld verify read was not pooled (main never pools a verify read)');
  assert.equal(out[2].results[0].scryfallId, 'b', JSON.stringify(out[2].results[0]));
});

test('#179 review R3-5: guess hints are unchanged by the set-code rule (same guess as main)', async () => {
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['sta', 'akh', 'm21'], printings: [['A', 'sta', '21'], ['B', 'akh', '21'], ['C', 'm21', '99']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : 'm21 en'), { index });
  const r = (await reader.read(sharpFrame(), small, { guess: { sets: ['sta'] } })).results[0];
  assert.equal(r.scryfallId, 'A', JSON.stringify(r)); assert.ok(r.guess);
});

// Review R4: the cascade is main's; only its answer is filtered.
const listIx = () => loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['m21', 'sta', 'plst'],
  printings: [['a', 'm21', '21'], ['l', 'plst', 'M21-21'], ['b', 'sta', '44']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });

test('#179 review R4-B1: a withheld picker keeps main\'s pooled state (no exact answer from a later tall read)', async () => {
  let frame = 1, batch = 0, last = -1;
  const { reader } = fake((c, n) => { if (c !== last) { last = c; batch++; } return n === 2 || n === 3 ? 'shock' : frame === 1 ? 'm21 en' : batch === 3 ? 'sta 044' : 'zz'; }, { index: listIx() });
  batch = 0;
  const a = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(a.ok, false); assert.equal(a.code_digits, true, JSON.stringify(a));
  frame = 2; batch = 0;
  const b = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(b.ok, true, `main answers the pooled picker here, never STA #44: ${JSON.stringify(b)}`);
  assert.equal(b.code_digits, true, 'the pooled picker is withheld, not emitted');
});

test('#179 review R4-B2: a withheld answer still records the List-stamp veto (stampAbsentPick never picks the original)', async () => {
  let frame = 1;
  const present = { verdict: 'present', ncc: 1, contrast: 100, sharp: 1000, wide: { ncc: 1, contrast: 100 }, occl: { skin: 0, glare: 0 } };
  const absent = { verdict: 'absent', ncc: 0, contrast: 0, sharp: 1000, wide: { ncc: 0, contrast: 0 }, occl: { skin: 0, glare: 0 } };
  const f = fake((c, n) => (n === 2 || n === 3 ? 'shock' : frame === 1 ? 'm21 en' : 'm21 021'), { index: listIx() });
  const reader = createReader({ ...f.reader.__env, stampAbsentPick: true, listStamp: true, stampReader: () => (frame === 1 ? present : absent) });
  const out = [];
  for (frame = 1; frame <= 3; frame++) out.push((await reader.read(sharpFrame(), small, { requireStill: true, frameId: frame })).results[0]);
  assert.notEqual(out[0].ok, true, JSON.stringify(out[0]));
  for (const r of out) assert.ok(!(r.ok && r.scryfallId === 'a'), `never the original: ${JSON.stringify(r)}`);
});

test('#179 review R4-B3: the filtered vote equals the plain vote when no set code is involved ("080/303/1847")', () => {
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['sta', 'akh'], printings: [['s184', 'sta', '184'], ['k44', 'akh', '44'], ['s300', 'sta', '300']], byTitle: { shock: [0, 1] }, uniqueAlias: {} });
  for (const t of ['080/303/1847', '080/303', 'akh 044/281 c', '1847 080/303']) {
    const frames = [[t], [t]];
    assert.deepEqual(voteFooterGroup(index, 'shock', frames, true), voteFooterGroup(index, 'shock', frames), t);
  }
  assert.deepEqual(voteFooterGroup(index, 'shock', [['080/303/1847'], ['080/303/1847']], true), [0], 'premise: the plain vote answers #184 here');
});

test('#179 review R5-B1: a clear-absent first frame waits as on main (no guess from a code-digit own proof)', async () => {
  const absent = { verdict: 'absent', ncc: 0, contrast: 0, sharp: 1000, wide: { ncc: 0, contrast: 0 }, occl: { skin: 0, glare: 0 } };
  const f = fake((c, n) => (n === 2 || n === 3 ? 'shock' : 'm21 en'), { index: listIx() });
  const reader = createReader({ ...f.reader.__env, stampAbsentPick: true, listStamp: true, stampReader: () => absent });
  const r = (await reader.read(sharpFrame(), small, { requireStill: true, frameId: 1, guess: { sets: ['m21'] } })).results[0];
  assert.equal(r.stamp_wait, true, JSON.stringify(r));
  assert.notEqual(r.ok, true);
});

test('#179 review R5-B2: a verify read whose picker was withheld is not pooled', async () => {
  let frame = 0, batch = 0, last = -1;
  const { reader } = fake((c, n) => { if (c !== last) { last = c; batch++; } return n === 2 || n === 3 ? 'shock' : frame === 2 ? 'm21 en' : frame === 3 && batch === 3 ? 'sta 044' : 'zz'; }, { index: listIx() });
  const out = [];
  for (frame = 1; frame <= 3; frame++) {
    batch = 0;
    out.push(await reader.read(sharpFrame(), small, { requireStill: true, frameId: frame, ...(frame === 1 ? { guess: { sets: ['sta'] } } : {}) }));
  }
  assert.equal(out[0].results[0].scryfallId, 'b'); assert.ok(out[0].results[0].guess, JSON.stringify(out[0].results[0]));
  assert.equal(out[1].timings.guess_verify, 1); assert.equal(out[1].results[0].code_digits, true, JSON.stringify(out[1].results[0]));
  assert.ok(!out[2].timings.pooled_frames, JSON.stringify(out[2].timings));
  assert.equal(out[2].results[0].scryfallId, 'b', JSON.stringify(out[2].results[0]));
});

test('#179 review R6: a set code is never a total, a suffix overlap keeps the digits, retro keeps main\'s token', () => {
  const x = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['40k', 'akh', 'm21', 'sta'],
    printings: [['k5', '40k', '5'], ['a5', 'akh', '5'], ['m44', 'm21', '44'], ['s55', 'sta', '55']], byTitle: { shock: [1, 2, 3] }, uniqueAlias: {} });
  assert.equal(strongNumbers(['5/40k']).get('5'), 40, 'premise: the plain parse reads a total of 40');
  assert.equal(strongNumbers(['5/40k'], x).has('5'), false);
  assert.ok(footerNumbers(['5/40k'], x).includes('5'), 'the bare 5 still counts');
  const n = footerNumbers(['44m21'], x);
  assert.ok(n.includes('44') && !n.includes('21') && !n.includes('44m'), JSON.stringify(n));
  for (const g of ['044m21', '0044m21', '44m21en']) {
    const k = footerNumbers([g], x);
    assert.ok(k.includes('44') && !k.includes('21'), `${g}: ${JSON.stringify(k)}`);
  }
  assert.equal(retroProvable(x, '\u212A2020 044'), true, 'Kelvin sign: lowercasing would change the copyright classification');
  assert.equal(retroProvable(x, '2020 wizards m21'), false);
});

test('#179 review R7-B1: a zero-padded number glued to a set code never proves the code\'s digits ("044m21")', async () => {
  const index = shockIx([['shock-m21', 'm21', '21'], ['max', 'm21', '300'], ['s44', 'sta', '44']], [0, 2]);
  let strip = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? 'm21 en' : '044m21'), { index });
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(r.ok, false, JSON.stringify(r)); assert.equal(r.code_digits, true);
});

test('#179 review R8-B1: split and digit-leading codes after a padded number ("044 m 21 en", "0442x2")', async () => {
  const cases = [
    [shockIx([['shock-m21', 'm21', '21'], ['max', 'm21', '300'], ['s44', 'sta', '44']], [0, 2]), '044 m 21 en', 'm21 en'],
    [loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['2x2', 'sta'], printings: [['x2', '2x2', '2'], ['max', '2x2', '300'], ['s44', 'sta', '44']], byTitle: { shock: [0, 2] }, uniqueAlias: {} }), '0442x2', '2x2 en'],
  ];
  for (const [index, glued, clean] of cases) {
    let strip = 0;
    const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? clean : glued), { index });
    const r = (await reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok, false, `${glued}: ${JSON.stringify(r)}`);
    assert.equal(r.code_digits, true, `${glued}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R9-S1: a digit-bearing code is never read across a word or number boundary ("rna 250/259 c")', async () => {
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['rna', 'a25'], printings: [['r250', 'rna', '250'], ['r259', 'rna', '259'], ['a', 'a25', '1']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });
  assert.ok(footerNumbers(['rna 250/259 c'], index).includes('250'));
  let strip = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? 'rna en' : 'rna 250/259 c'), { index });
  const r = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(r.ok, true, JSON.stringify(r)); assert.equal(r.scryfallId, 'r250', JSON.stringify(r));
});

test('#179 review R10-B1/R11-B1: OCR letters glued to a code still mark it ("044 cm21 en", "0044rmh2 en", "004lcm21 en")', async () => {
  const mh2 = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['mh2', 'sta'], printings: [['x2', 'mh2', '2'], ['max', 'mh2', '300'], ['s44', 'sta', '44']], byTitle: { shock: [0, 2] }, uniqueAlias: {} });
  const m21 = () => shockIx([['shock-m21', 'm21', '21'], ['max', 'm21', '300'], ['s44', 'sta', '44']], [0, 2]);
  for (const [index, glued, clean] of [[m21(), '044 c m21 en', 'm21 en'], [m21(), '044 cm21 en', 'm21 en'], [m21(), '044/274 cm21 en', 'm21 en'], [mh2, '0044rmh2 en', 'mh2 en'], [m21(), '0041cm21 en', 'm21 en'], [m21(), '004lcm21 en', 'm21 en'], [m21(), '004lc m21 en', 'm21 en'], [m21(), '044acm21 en', 'm21 en']]) {
    let strip = 0;
    const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? clean : glued), { index });
    const r = (await reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok, false, `${glued}: ${JSON.stringify(r)}`);
    assert.equal(r.code_digits, true, `${glued}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R11: code spans respect real set-code tokens and number fields on both sides', () => {
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['2xm', 'cm1', 'rna', '3ed', 'bbd', 'ren', 'm21', 'mh2', '2x2', 'cm2', 'c13', '4bb', 'h1r', 'a25'], printings: [], byTitle: {}, uniqueAlias: {} });
  // Positive controls: the number is its own field.
  for (const [f, n] of [['2xm 21/280 c', '21'], ['cm1 1/280 c', '1'], ['c 044 bbd en', '44'], ['c 1 3ed en', '1'], ['rna 250/259 c', '250']]) {
    assert.ok(footerNumbers([f], index).includes(n), `${f}: ${JSON.stringify(footerNumbers([f], index))}`);
  }
  // Negatives: every code digit stays proof-less, whatever is glued or split.
  for (const [f, bad] of [['044 cm21 en', '21'], ['0442 x 2 en', '2'], ['0044 2.x 2 en', '2'], ['044h 1 ren', '1'], ['044m 2 1 en', '21'], ['004lcm21 en', '21']]) {
    assert.ok(!footerNumbers([f], index).includes(bad), `${f}: ${JSON.stringify(footerNumbers([f], index))}`);
  }
});

test('#179 review R12-B1: the answer\'s own set code may not account for every copy of its number ("044 cm2 1 en")', async () => {
  // Ugin, the Spirit Dragon's live pool shape: M21 #1/#279/#285, FRF #1.
  const printings = [['m1', 'm21', '1'], ['m279', 'm21', '279'], ['m285', 'm21', '285'], ['f1', 'frf', '1'], ['c1', 'cm1', '1'], ['c2', 'cm1', '2'], ['m21n', 'm21', '21']];
  const mk = (pool) => loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['cm1', 'cm2', 'm21', 'frf'], printings, byTitle: { shock: pool }, uniqueAlias: {} });
  const run = async (glued, clean, pool = [0, 1, 2, 3]) => {
    let strip = 0;
    const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? clean : glued), { index: mk(pool) });
    return (await reader.read(sharpFrame(), small)).results[0];
  };
  for (const glued of ['044cm2 1 en', '044 cm2 1 en', '044 cm2.1 en']) {
    const r = await run(glued, 'm21 en');
    assert.equal(r.ok, false, `${glued}: ${JSON.stringify(r)}`);
  }
  // Positive controls: the number is printed outside the code.
  for (const [glued, clean, id, pool] of [['cm1 1/280 c', 'cm1 en', 'c1', [4, 5, 3]], ['0021/274 r m21 en', 'm21 en', 'm21n', [6, 1, 2, 3]], ['0001/280 m m21 en', 'm21 en', 'm1', [0, 1, 2, 3]]]) {
    const r = await run(glued, clean, pool);
    assert.equal(r.ok && r.scryfallId, id, `${glued}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R13: digits of a code the evidence names prove nothing, in any set or stage; separate fields still do', async () => {
  // Terror of the Peaks' live pool shape: M21 #164/#369, PSPL #1, OTJ #149.
  const mk = (pool) => loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['cm2', 'm21', 'pspl', 'otj', 'frf'], printings: [['m164', 'm21', '164'], ['m369', 'm21', '369'], ['p1', 'pspl', '1'], ['o149', 'otj', '149'], ['m1', 'm21', '1'], ['m279', 'm21', '279'], ['f1', 'frf', '1']], byTitle: { shock: pool }, uniqueAlias: {} });
  const terror = [0, 1, 2, 3], ugin = [4, 5, 6];
  const alt = (glued, clean) => { let strip = 0; return (c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? clean : glued); };
  // B1: the split m21 leaves '1', which setlessly named PSPL #1.
  for (const glued of ['044 cm2 1 en', '044 cm2.1 en']) {
    const r = (await fake(alt(glued, 'm21 en'), { index: mk(terror) }).reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok, false, `${glued}: ${JSON.stringify(r)}`); assert.equal(r.code_digits, true, `${glued}: ${JSON.stringify(r)}`);
  }
  // B2: the retro numerator is m21's last digit.
  for (const line of ['044 cm2 1/274', '044 cm2.1/274']) {
    const { reader } = fake(batches((n, k) => (n === 2 || n === 3 ? 'shock' : n === 4 && k === 2 ? line : 'zz')), { index: mk(ugin) });
    const r = (await reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok, false, `${line}: ${JSON.stringify(r)}`); assert.equal(r.code_digits, true, `${line}: ${JSON.stringify(r)}`);
  }
  // S1 controls (main's answers): an OCR-padded field and a setless vote.
  const r1 = (await fake(alt('r 0l64', 'm21 en'), { index: mk(terror) }).reader.read(sharpFrame(), small)).results[0];
  assert.equal(r1.ok && r1.scryfallId, 'm164', JSON.stringify(r1));
  const { reader } = fake(alt('1647280', 'zz'), { index: mk(terror) });
  let r2;
  for (let i = 0; i < 2; i++) r2 = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(r2.ok && r2.scryfallId, 'm164', JSON.stringify(r2));
});

test('#179 review R5-S1: set-code spans and number tokens share lowercase coordinates ("İİİ m21")', () => {
  const x = shockIx([['21', 'm21', '21'], ['max', 'm21', '300']], [0]);
  assert.equal(footerGroup(x, 'shock', ['İİİ m21', 'İİİ m21']), null);
  assert.deepEqual([...strongNumbers(['İİİ m21/274'], x).keys()], []);
  assert.deepEqual(footerNumbers(['İİİ m21'], x), []);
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

test('#179 review R1-B3: an alias-proven printing is carried only while its alias is read', async () => {
  const index = loadIndex({
    names: ['bolt', 'bolt alias'], canon: { 1: 'bolt' }, excluded: [], sets: ['lea', '2x2'],
    printings: [['bolt-lea', 'lea', '161'], ['bolt-2x2', '2x2', '117']],
    byTitle: { bolt: [0, 1] }, uniqueAlias: { bolt: [['bolt alias', 0]] },
  });
  let title = 'bolt alias', footer = 'zz';
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? title : footer), { index });
  const a = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(a.scryfallId, 'bolt-lea'); assert.equal(a.via, 'unique printed title');
  assert.equal((await reader.read(sharpFrame(), small)).results[0].cached, true, 'premise: carried');
  // The ordinary-title printing laid at the same spot (same art signature).
  title = 'bolt'; footer = '2x2 117/274';
  const b = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(b.cached, true);
  assert.equal(b.scryfallId, 'bolt-2x2', JSON.stringify(b));
});

// --- B4: reverted in R15 (saved-frame replay) -------------------------------
test('#179 R15: a card inside the 1% band runs every stage as main does (no all-quads footprint skip; clamped padding is main behaviour, not proven harmless)', async () => {
  // Bottom edge 5.6 px above a 280 px frame (> the 2.8 px band, so not a
  // near-edge card): the padded footer rows (7.9% below the outline) project
  // past the frame, but the true card is wholly in frame. The all-quads check
  // (9b2714e5) re-projected or skipped such stages and lost 35 correct
  // saved-frame reads; the near-edge rule alone governs off-frame strips.
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : '044/281 c sta en'), { corners: [0.2, 0.1, 0.8, 0.1, 0.8, 0.98, 0.2, 0.98] });
  const out = await reader.read(sharpFrame(), small);
  const res = out.results[0];
  assert.equal(out.candidates[0].near_edge, undefined, 'premise: not a near-edge card');
  assert.equal(out.timings.pad_fit, undefined, JSON.stringify(out.timings));
  assert.equal(res.near_edge_partial, undefined, JSON.stringify(res));
  // Exactly the read of the same card well inside the frame.
  const { reader: inner } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : '044/281 c sta en'));
  assert.deepEqual(res, (await inner.read(sharpFrame(), small)).results[0]);
});

// --- R15: only the read title's own digit codes are set-code digits ----------
// Saved-frame replay losses of 9b2714e5: rarity 'P0228' read as code p02
// (Herald's Horn FIC 228), 'uQQ06' as q06 (Hop to It SOA 6), '(c) 2024' as
// c20 (Smokestack MB2 232). None of those titles is printed in that set.
const hornIx = () => loadIndex({
  names: ['horn', 'other', 'shock'], canon: {}, excluded: [], sets: ['fic', 'cmm', 'p02', 'm21'],
  printings: [['horn-fic', 'fic', '228'], ['horn-cmm', 'cmm', '953'], ['other-p02', 'p02', '28'], ['shock-m21', 'm21', '21'], ['shock-fic', 'fic', '7']],
  byTitle: { horn: [0, 1], other: [2], shock: [3, 4] }, uniqueAlias: {},
});
test('#179 R15: a digit code the title is not printed under is not set-code digits', () => {
  const x = hornIx();
  assert.deepEqual(setCodeSpans(x, 'P0228'), [[0, 3]], 'premise: p02 is a digit code of the index');
  assert.deepEqual(setCodeSpans(scopeDigitCodes(x, 'horn'), 'P0228'), []);
  assert.deepEqual(footerNumbers(['P0228'], scopeDigitCodes(x, 'horn')), footerNumbers(['P0228']));
  // The B1 hazard is untouched: a title printed in M21 still drops 'M21' digits.
  assert.deepEqual(footerNumbers(['M21·EN'], scopeDigitCodes(x, 'shock')), []);
  assert.equal(scopeDigitCodes(scopeDigitCodes(x, 'horn'), 'shock'), scopeDigitCodes(x, 'shock'), 'scoping always starts from the full index');
});
test('#179 review R15 blocker: a standalone foreign code field still withholds ("purify" + "c19 en" is not ULG #19)', async () => {
  // Purify the Grave C19 #71 with a clipped title read 'purify' (an exact
  // index name). Main and the unscoped-run parse prove Purify ULG #19 from
  // the C19 code's own digits.
  const index = loadIndex({ names: ['purify', 'purify the grave'], canon: {}, excluded: [], sets: ['c19', 'ulg', 'ema'],
    printings: [['purify-ulg', 'ulg', '19'], ['purify-ema', 'ema', '30'], ['ptg-c19', 'c19', '71']], byTitle: { purify: [0, 1], 'purify the grave': [2] }, uniqueAlias: {} });
  const x = scopeDigitCodes(index, 'purify');
  assert.deepEqual(footerNumbers(['c19 en'], x), []);
  assert.deepEqual(footerNumbers(['C19EN'], x), []);
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'purify' : 'c19 en'), { index });
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(res.ok, true, JSON.stringify(res));
  assert.equal(res.scryfallId, undefined);
});
test('#179 R15: pipeline: "fic en" + "p0228" proves FIC 228 as main does', async () => {
  let k = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'horn' : k++ % 2 ? 'fic en' : 'p0228'), { index: hornIx() });
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(res.code_digits, undefined, JSON.stringify(res));
  assert.equal(res.scryfallId, 'horn-fic', JSON.stringify(res));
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
  // A card whose block means match the empty scene (mean-preserving texture)
  // is not seen by the fingerprint: it is still looked for within
  // OUTLINE_MAX_SKIPS + 1 probes, never later (review R1 should-fix).
  reader.reset();
  const flat = new Uint8ClampedArray(CORN_SIZE * CORN_SIZE * 4).fill(128);
  const textured = Uint8ClampedArray.from(flat);
  for (let y = 96; y < 288; y++) for (let x = 120; x < 264; x++) { const o = (y * CORN_SIZE + x) * 4, v = (x + y) % 2 ? 228 : 28; textured[o] = textured[o + 1] = textured[o + 2] = v; }
  await reader.probe(flat, 4, 1920, 1080);
  const r1 = runs();
  let probes = 0;
  while (runs() === r1) { await reader.probe(textured, 4, 1920, 1080); probes++; assert.ok(probes <= 4); }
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

test('#179 review R14-B1: a code spelled across the winning number proves nothing, also when no strip names it', async () => {
  const mk = (pool) => loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['cm2', 'm21', 'pspl', 'otj', 'cm1', 'm11', 'rna', 'a25'], printings: [['m164', 'm21', '164'], ['m369', 'm21', '369'], ['p1', 'pspl', '1'], ['o149', 'otj', '149'], ['c1', 'cm1', '1'], ['c2', 'cm1', '2'], ['r250', 'rna', '250'], ['r1', 'rna', '1']], byTitle: { shock: pool }, uniqueAlias: {} });
  const terror = [0, 1, 2, 3];
  const alt = (glued, clean) => { let strip = 0; return (c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? clean : glued); };
  for (const [glued, clean] of [['044 cm2 1 en', 'zz'], ['044 cm2.1 en', '044cm21 en'], ['016a cm2 1 en', '016acm21 en']]) {
    const r = (await fake(alt(glued, clean), { index: mk(terror) }).reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok, false, `${glued}: ${JSON.stringify(r)}`); assert.equal(r.code_digits, true, `${glued}: ${JSON.stringify(r)}`);
  }
  // Retro: earlier stages unreadable, the copyright line ends in m21's '1'.
  const { reader } = fake(batches((n, k) => (n === 2 || n === 3 ? 'shock' : n === 4 && k === 2 ? 'wizards 044 cm2 1' : 'zz')), { index: mk(terror) });
  const rr = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(rr.ok, false, JSON.stringify(rr)); assert.equal(rr.code_digits, true, JSON.stringify(rr));
  // Positive controls: N/T numbers a code merely overlaps (m11, a25) still prove.
  for (const [glued, clean, id, pool] of [['cm1 1/280 c', 'cm1 en', 'c1', [4, 5, 2]], ['rna 250/259 c', 'rna en', 'r250', [6, 7, 2]]]) {
    const r = (await fake(alt(glued, clean), { index: mk(pool) }).reader.read(sharpFrame(), small)).results[0];
    assert.equal(r.ok && r.scryfallId, id, `${glued}: ${JSON.stringify(r)}`);
  }
});

test('#179 review R14-S1: the vote recheck narrows by the original set codes (Ugin 0017280 + m21 en stays M21 #1)', async () => {
  const x = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['m21', 'frf'], printings: [['m1', 'm21', '1'], ['m279', 'm21', '279'], ['f1', 'frf', '1']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });
  let strip = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : strip++ % 2 ? 'm21 en' : '0017280'), { index: x });
  let r;
  for (let i = 0; i < 2; i++) r = (await reader.read(sharpFrame(), small)).results[0];
  assert.equal(r.ok && r.scryfallId, 'm1', JSON.stringify(r));
  assert.notEqual(r.code_digits, true);
});

test('#179 review R14-S2: the two-frame clear-absent pick records frame one with the emission evidence check', async () => {
  const x = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['m21', 'cm2', 'plst'], printings: [['o', 'm21', '1'], ['l', 'plst', 'M21-1'], ['z', 'm21', '279']], byTitle: { shock: [0, 1, 2] }, uniqueAlias: {} });
  let frame = 1, i = 0;
  const f = fake((c, n) => (n === 2 || n === 3 ? 'shock' : frame === 1 ? (i++ % 2 ? 'm21 en' : '044 cm2 1 en') : 'm21 001'), { index: x });
  const absent = { verdict: 'absent', ncc: 0, contrast: 0, sharp: 1000, wide: { ncc: 0, contrast: 0 }, occl: { skin: 0, glare: 0 } };
  const reader = createReader({ ...f.reader.__env, stampAbsentPick: true, listStamp: true, stampReader: () => absent });
  const out = [];
  for (frame = 1; frame <= 2; frame++) out.push((await reader.read(sharpFrame(), small, { requireStill: true, frameId: frame })).results[0]);
  assert.equal(out[0].stamp_wait, true, JSON.stringify(out[0]));
  assert.notEqual(out[1].ok && out[1].scryfallId, 'o', JSON.stringify(out[1]));
});

// --- #250: set-code digit edge cases left after #179 -------------------------
test('#250: blanking one code keeps an overlapping code\'s digits out ("m3 c19" is not M3C #19)', async () => {
  const index = loadIndex({ names: ['coram the undertaker', 'other'], canon: {}, excluded: [], sets: ['m3c', 'c19', 'ema'],
    printings: [['coram-m3c', 'm3c', '19'], ['coram-m3c-x', 'm3c', '230'], ['other-c19', 'c19', '5']],
    byTitle: { 'coram the undertaker': [0, 1], other: [2] }, uniqueAlias: {} });
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'coram the undertaker' : 'm3 c19'), { index });
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(res.ok, true, JSON.stringify(res));
  assert.equal(res.scryfallId, undefined);
  // A real number next to the same code line still proves.
  const { reader: real } = fake((c, n) => (n === 2 || n === 3 ? 'coram the undertaker' : c % 2 ? 'm3 c19' : '0019/300 r'), { index });
  assert.equal((await real.read(sharpFrame(), small)).results[0].scryfallId, 'coram-m3c');
});
test('#250: a code field split at its letter/digit seam ("purify" + "c 19 en") is not ULG #19', async () => {
  const index = loadIndex({ names: ['purify', 'purify the grave'], canon: {}, excluded: [], sets: ['c19', 'ulg', 'ema'],
    printings: [['purify-ulg', 'ulg', '19'], ['purify-ema', 'ema', '30'], ['ptg-c19', 'c19', '71']], byTitle: { purify: [0, 1], 'purify the grave': [2] }, uniqueAlias: {} });
  const x = scopeDigitCodes(index, 'purify');
  assert.deepEqual(footerNumbers(['c 19 en'], x), []);
  // Not the split code: a padded number after a rarity letter, a 3-digit number.
  assert.deepEqual(footerNumbers(['c 0019'], x), ['19']);
  assert.deepEqual(footerNumbers(['c 190'], x), ['190']);
  // An 'N/T' numerator after a rarity letter is a printed number (review R1).
  assert.deepEqual(setCodeSpans(x, 'c 19/300'), []);
  assert.deepEqual(footerNumbers(['c 19/300'], x), ['19']);
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'purify' : 'c 19 en'), { index });
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(res.ok, true, JSON.stringify(res));
  assert.equal(res.scryfallId, undefined);
});
test('#250 review R1-B1: an excluded code keeps its total out ("c19/21" + "m21 en" is not M21 #21)', async () => {
  const index = loadIndex({ names: ['shock'], canon: {}, excluded: [], sets: ['m21', 'sta', 'c19'],
    printings: [['shock-m21', 'm21', '21'], ['shock-sta', 'sta', '44']], byTitle: { shock: [0, 1] }, uniqueAlias: {} });
  let k = 0;
  const { reader } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : k++ % 2 ? 'm21 en' : 'c19/21'), { index });
  const res = (await reader.read(sharpFrame(), small)).results[0];
  assert.notEqual(res.ok, true, JSON.stringify(res));
  assert.equal(res.scryfallId, undefined);
  // R2: a suffixed numerator is a number too ('c 19a/21' is not code c19 + '/21').
  let j = 0;
  const { reader: sfx } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : j++ % 2 ? 'm21 en' : 'c 19a/21'), { index });
  const r2 = (await sfx.read(sharpFrame(), small)).results[0];
  assert.notEqual(r2.ok, true, JSON.stringify(r2));
  // R3: the whole total ('c19/999921') and a split code's language tail ('c 19en/21').
  for (const strip of ['c19/999921', 'c 19en/21']) {
    let q = 0;
    const { reader: r } = fake((c, n) => (n === 2 || n === 3 ? 'shock' : q++ % 2 ? 'm21 en' : strip), { index });
    const out = (await r.read(sharpFrame(), small)).results[0];
    assert.notEqual(out.ok, true, `${strip}: ${JSON.stringify(out)}`);
  }
});
test('#250 review R1-B2: the two-frame clear-absent pick does not record "m3 c19" as frame-one proof', async () => {
  const x = loadIndex({ names: ['coram'], canon: {}, excluded: [], sets: ['m3c', 'c19', 'plst'], printings: [['o', 'm3c', '19'], ['l', 'plst', 'M3C-19'], ['z', 'm3c', '279']], byTitle: { coram: [0, 1, 2] }, uniqueAlias: {} });
  let frame = 1;
  const f = fake((c, n) => (n === 2 || n === 3 ? 'coram' : frame === 1 ? 'm3 c19' : 'm3c 0019'), { index: x });
  const absent = { verdict: 'absent', ncc: 0, contrast: 0, sharp: 1000, wide: { ncc: 0, contrast: 0 }, occl: { skin: 0, glare: 0 } };
  const reader = createReader({ ...f.reader.__env, stampAbsentPick: true, listStamp: true, stampReader: () => absent });
  const out = [];
  for (frame = 1; frame <= 2; frame++) out.push((await reader.read(sharpFrame(), small, { requireStill: true, frameId: frame })).results[0]);
  assert.equal(out[0].stamp_wait, true, JSON.stringify(out[0]));
  assert.notEqual(out[1].ok && out[1].scryfallId, 'o', JSON.stringify(out[1]));
});
