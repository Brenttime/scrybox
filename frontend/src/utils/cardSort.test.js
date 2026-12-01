import test from 'node:test';
import assert from 'node:assert/strict';
import './fixtures/viteResolve.mjs';

const { sortCardsByOrder, getPrintingRank, LANGUAGE_ORDER } = await import('./cardSort.js');
const names = (cards) => cards.map(c => c.name);

test('getPrintingRank: nonfoil first by default, foil first on request, unknown last', () => {
  assert.ok(getPrintingRank('Normal') < getPrintingRank('Holofoil'));
  assert.ok(getPrintingRank('Holofoil', 'foils_first') < getPrintingRank('Normal', 'foils_first'));
  assert.ok(getPrintingRank('Etched') > getPrintingRank('Holofoil'));
});

test('LANGUAGE_ORDER puts English first', () => {
  const first = Object.entries(LANGUAGE_ORDER).sort((a, b) => a[1] - b[1])[0][0];
  assert.equal(first, 'English');
});

test('named schemes: name, price desc, newest scanned first with entry_id tie-break', () => {
  const cards = () => [
    { name: 'b', price_trend: 1, added_at: '2026-01-02 00:00:00', entry_id: 1 },
    { name: 'a', price_trend: 5, added_at: '2026-01-01 00:00:00', entry_id: 2 },
    { name: 'c', price_trend: 3, added_at: '2026-01-02 00:00:00', entry_id: 3 },
  ];
  assert.deepEqual(names(sortCardsByOrder(cards(), 'name-asc')), ['a', 'b', 'c']);
  assert.deepEqual(names(sortCardsByOrder(cards(), 'price-desc')), ['a', 'c', 'b']);
  assert.deepEqual(names(sortCardsByOrder(cards(), 'scanned-desc')), ['c', 'b', 'a']);
});

test('sorts in place and returns the same array', () => {
  const cards = [{ name: 'b' }, { name: 'a' }];
  assert.equal(sortCardsByOrder(cards, 'name-asc'), cards);
  assert.deepEqual(names(cards), ['a', 'b']);
});

test('unknown, custom and malformed orders leave the input untouched', () => {
  for (const order of ['custom', 'nope', '[not json', undefined, null, []]) {
    const cards = [{ name: 'b' }, { name: 'a' }];
    assert.deepEqual(names(sortCardsByOrder(cards, order)), ['b', 'a'], String(order));
  }
});

test('JSON and array criteria; set ranks follow the release-ordered sets list', () => {
  const sets = [{ name: 'Alpha' }, { name: 'Zendikar' }, { name: 'Beta' }];
  const cards = () => [
    { name: 'x', set_name: 'Beta', number: '10' },
    { name: 'y', set_name: 'Zendikar', number: '2' },
    { name: 'z', set_name: 'Zendikar', number: '10' },
    { name: 'w', set_name: 'Unknown', number: '1' },
  ];
  const crit = [{ by: 'set' }, { by: 'number' }];
  assert.deepEqual(names(sortCardsByOrder(cards(), crit, null, sets)), ['y', 'z', 'x', 'w'], 'chronological, unknown set last, numbers numeric');
  assert.deepEqual(names(sortCardsByOrder(cards(), JSON.stringify(crit))), ['x', 'w', 'y', 'z'], 'no sets list: alphabetical set names');
});

test('number falls back to string order for non-numeric collector numbers', () => {
  const cards = [{ name: 'b', number: '12b' }, { name: 'a', number: '12a' }, { name: 'c', number: '3' }];
  assert.deepEqual(names(sortCardsByOrder(cards, [{ by: 'number' }])), ['c', 'a', 'b']);
});

test('printing honours foilSorting; language and rarity use their category order', () => {
  const p = () => [{ name: 'f', printing: 'Holofoil' }, { name: 'n', printing: 'Normal' }];
  assert.deepEqual(names(sortCardsByOrder(p(), [{ by: 'printing' }])), ['n', 'f']);
  assert.deepEqual(names(sortCardsByOrder(p(), [{ by: 'printing' }], 'foils_first')), ['f', 'n']);
  const l = [{ name: 'k', language: 'Klingon' }, { name: 'j', language: 'Japanese' }, { name: 'e', language: 'English' }];
  assert.deepEqual(names(sortCardsByOrder(l, 'language')), ['e', 'j', 'k']);
  const r = [{ name: 'm', rarity: 'mythic' }, { name: 'c', rarity: 'common' }, { name: 'r', rarity: 'rare' }];
  assert.deepEqual(names(sortCardsByOrder(r, [{ by: 'rarity', dir: 'desc' }])), ['m', 'r', 'c']);
});

test('color sorts WUBRG by first identity colour, JSON strings or arrays, colorless last', () => {
  const cards = [
    { name: 'none', color_identity: '[]' },
    { name: 'green', color_identity: ['G'] },
    { name: 'white', color_identity: '["W","U"]' },
    { name: 'blue', color_identity: ['Blue'] },
    { name: 'broken', color_identity: '{oops' },
  ];
  const out = names(sortCardsByOrder(cards, [{ by: 'color' }, { by: 'name' }]));
  assert.deepEqual(out.slice(0, 3), ['white', 'blue', 'green']);
  assert.deepEqual(out.slice(3).sort(), ['broken', 'none'], 'malformed JSON reads as colorless');
});

test('cmc treats a missing mana value as 0', () => {
  const cards = [{ name: 'b', cmc: 3 }, { name: 'a' }, { name: 'c', cmc: 1 }];
  assert.deepEqual(names(sortCardsByOrder(cards, [{ by: 'cmc' }])), ['a', 'c', 'b']);
});
