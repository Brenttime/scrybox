import test from 'node:test';
import assert from 'node:assert/strict';
import { familyCodes, masterSets, filterMasterSets, commanderQuery, dedupeCommanders, pickWinner, landingRotation, sliceAtPointer, transformDegrees, identityLetters, sliceColor, deckNameFor } from './commanderWheel.js';

const tree = [
  { set_code: 'fin', name: 'Final Fantasy', release_date: '2025-06-13', children: [
    { code: 'fic', name: 'Final Fantasy Commander', type: 'commander' },
    { code: 'tfin', name: 'Final Fantasy Tokens', type: 'token' },
    { set_code: 'fca', name: 'Final Fantasy: Through the Ages', children: [{ code: 'pfca', name: 'deep' }] },
  ] },
  { set_code: 'mbc', name: 'Mystery Booster Commander Edition', release_date: '2025-07-01', children: [] },
  { set_code: 'tdm', name: 'Some Tokens', release_date: '2025-01-01', children: [] },
];

test('familyCodes walks every descendant', () => {
  assert.deepEqual(familyCodes(tree[0]), ['fin', 'fic', 'fca', 'pfca']);
});

test('masterSets: newest first, token-only families dropped', () => {
  const m = masterSets(tree);
  assert.deepEqual(m.map(f => f.code), ['mbc', 'fin']);
  assert.equal(filterMasterSets(m, 'through the ages')[0].code, 'fin');
  assert.equal(filterMasterSets(m, 'fic')[0].code, 'fin');
});

test('commanderQuery ORs every set and keeps reprint printings', () => {
  assert.equal(commanderQuery(['fin', 'fic']), 'is:commander -is:funny (e:fin or e:fic) unique:prints');
  assert.equal(commanderQuery(['mbc']), 'is:commander -is:funny e:mbc unique:prints');
  assert.equal(commanderQuery(['bad code;']), '');
});

test('dedupeCommanders prefers the in-set printing', () => {
  const rows = [
    { name: 'Atraxa', set_id: 'one', image_url: 'x', released_at: '2023' },
    { name: 'Atraxa', set_id: 'fca', image_url: 'y', released_at: '2025' },
    { name: 'Cloud', set_id: 'fin', image_url: 'z' },
  ];
  const out = dedupeCommanders(rows, ['fca', 'fin']);
  assert.equal(out.length, 2);
  assert.equal(out[0].set_id, 'fca');
});

test('pickWinner covers the whole pool', () => {
  const pool = Array.from({ length: 200 }, (_, i) => ({ name: `c${i}` }));
  assert.equal(pickWinner(pool, () => 0.999), 199);
  assert.equal(pickWinner(pool, () => 0), 0);
  assert.equal(pickWinner([], Math.random), -1);
});

test('sliceAtPointer agrees with landingRotation for every slice', () => {
  for (const n of [3, 24, 196]) {
    for (let idx = 0; idx < n; idx += Math.max(1, Math.floor(n / 7))) {
      for (const j of [0.01, 0.5, 0.99]) {
        assert.equal(sliceAtPointer(landingRotation({ from: 37, index: idx, count: n, jitter: j }), n), idx);
      }
    }
  }
});

test('landingRotation puts the slice centre under the top pointer', () => {
  for (const [idx, n] of [[0, 24], [5, 24], [2, 3]]) {
    const r = landingRotation({ from: 100, index: idx, count: n });
    assert.ok(r >= 100 + 5 * 360);
    const centre = (idx + 0.5) * (360 / n);
    assert.ok(Math.abs(((r + centre) % 360)) < 1e-9 || Math.abs(((r + centre) % 360) - 360) < 1e-9);
  }
});

test('deckNameFor uses the front face', () => {
  assert.equal(deckNameFor({ name: 'Cloud // Strife' }), 'Cloud (Wheel)');
});

test('transformDegrees reads the live rotation and rejects anything else', () => {
  const r = 30 * Math.PI / 180;
  assert.ok(Math.abs(transformDegrees(`matrix(${Math.cos(r)}, ${Math.sin(r)}, ${-Math.sin(r)}, ${Math.cos(r)}, 0, 0)`) - 30) < 1e-9);
  assert.equal(transformDegrees('none'), null);
  assert.equal(transformDegrees(undefined), null);
});

test('identityLetters keeps WUBRG only', () => {
  assert.deepEqual(identityLetters('w,u b'), ['W', 'U', 'B']);
  assert.deepEqual(identityLetters(null), []);
});

test('identityLetters maps /api/search colour names to WUBRG', () => {
  assert.deepEqual(identityLetters(['Blue']), ['U']);
  assert.deepEqual(identityLetters(['Green']), ['G']);
  assert.deepEqual(identityLetters(['Green', 'White']), ['W', 'G']);
  assert.deepEqual(identityLetters(['W', 'U']), ['W', 'U']);
});

test('sliceColor treats a mono-colour name as mono, not multicolour', () => {
  assert.equal(sliceColor(['Blue'], 0), '#3a7bc8');
  assert.equal(sliceColor(['Blue', 'Red'], 0), '#c9a43a');
});
