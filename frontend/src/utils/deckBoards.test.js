import assert from 'node:assert/strict';
import { test } from 'node:test';
import { boardEnabled, boardPayload, boardsReadOnly, boardsText, buildDeckBoardsExport, resolveBoardsText, updateBoardPayload } from './deckBoards.js';

const deck = {
  cards: [{ id: 'aggregated', name: 'Island', quantity: 3 }],
  mainboard: [
    { id: 'island-a', name: 'Island', quantity: 2 },
    { id: 'island-b', name: 'Island', quantity: 1 },
    { id: 'opt', name: 'Opt', quantity: 1 },
  ],
  sideboard: [{ id: 'negate', name: 'Negate', quantity: 1 }],
  maybeboard: [{ id: 'consider', name: 'Consider', quantity: 2 }],
  sideboard_enabled: true,
  maybeboard_enabled: false,
};
const noSearch = async () => { throw new Error('Existing cards should not be searched'); };

test('all boards round-trip exact persisted identities with IDs only for duplicate names', async () => {
  const text = boardsText(deck);
  assert.match(text, /Main\n2 Island \[id:island-a\]\n1 Island \[id:island-b\]\n1 Opt\n/);
  assert.match(text, /Sideboard\n1 Negate\n\nMaybeboard\n2 Consider$/);
  assert.doesNotMatch(text, /\[id:opt\]|aggregated/);
  const result = await resolveBoardsText(text, deck, noSearch);
  assert.deepEqual(result.errors, []);
  const { sideboard_enabled, maybeboard_enabled, ...expected } = boardPayload(deck);
  assert.deepEqual(result.boards, expected);
  assert.equal(sideboard_enabled, true);
  assert.equal(maybeboard_enabled, false);
});

test('full exports include only enabled sideboards, preserving disabled board contents', () => {
  for (const format of ['plain', 'mtga']) {
    assert.match(buildDeckBoardsExport(deck, format), /Sideboard\n1 Negate$/);
    const disabled = { ...deck, sideboard_enabled: false };
    const text = buildDeckBoardsExport(disabled, format);
    assert.doesNotMatch(text, /Sideboard|Negate|Consider/);
    assert.match(text, /2 Island\n1 Island\n1 Opt/);
    assert.equal(disabled.sideboard[0].id, 'negate', 'retained sideboard is not deleted');
    assert.match(buildDeckBoardsExport({ ...deck, sideboard_enabled: undefined }, format),
      /Sideboard\n1 Negate$/, 'legacy nonempty sideboard uses boardEnabled fallback');
  }
  assert.doesNotMatch(buildDeckBoardsExport(deck, 'buylist'), /Sideboard|Negate|Consider/);
});

test('selected-board add, quantity and remove preserve other boards and disabled contents', () => {
  for (const board of ['sideboard', 'maybeboard']) {
    const original = boardPayload(deck);
    const payload = updateBoardPayload(deck, board, 'new-card', 2);
    assert.deepEqual(payload.main, original.main);
    assert.deepEqual(payload[board === 'sideboard' ? 'maybeboard' : 'sideboard'],
      original[board === 'sideboard' ? 'maybeboard' : 'sideboard']);
    assert.equal(payload.maybeboard_enabled, false);
    assert.deepEqual(payload[board].at(-1), { card_id: 'new-card', quantity: 2 });
  }
  assert.deepEqual(updateBoardPayload(deck, 'sideboard', 'negate', 3).sideboard,
    [{ card_id: 'negate', quantity: 3 }]);
  assert.deepEqual(updateBoardPayload(deck, 'sideboard', 'negate', 0).sideboard, []);
  assert.equal(deck.sideboard[0].quantity, 1, 'source snapshot is never mutated');
  assert.equal(boardEnabled(deck, 'maybeboard'), false, 'explicit off wins over existing cards');
  assert.equal(boardEnabled({ sideboard_enabled: true }, 'sideboard'), true, 'empty enabled board is visible');
});

test('moving an unambiguous card keeps its existing printing without search', async () => {
  const result = await resolveBoardsText('Main\nSideboard\n2 Opt\nMaybeboard', deck, noSearch);
  assert.deepEqual(result.errors, []);
  assert.deepEqual(result.boards.sideboard, [{ card_id: 'opt', quantity: 2 }]);
});

test('common main section aliases are recognized case-insensitively', async () => {
  for (const header of ['Mainboard', 'Main Deck', 'MAINBOARD:', 'main deck:']) {
    const result = await resolveBoardsText(`Sideboard\n1 Negate\n${header}\n2 Opt`, deck, noSearch);
    assert.deepEqual(result.errors, []);
    assert.deepEqual(result.boards.main, [{ card_id: 'opt', quantity: 2 }]);
    assert.deepEqual(result.boards.sideboard, [{ card_id: 'negate', quantity: 1 }]);
  }
});

test('new names use exact collection matches and cache repeat lookups', async () => {
  const names = [];
  const result = await resolveBoardsText('Main\n2 New Spell\nSideboard:\n1 new spell\nMaybeboard', deck, async name => {
    names.push(name);
    return [{ id: 'wrong', name: 'New Spell Extra' }, { id: 'new', name: 'New Spell' }, { id: 'reprint', name: 'New Spell' }];
  });
  assert.deepEqual(result.errors, []);
  assert.deepEqual(names, ['New Spell']);
  assert.deepEqual(result.boards.main, [{ card_id: 'new', quantity: 2 }]);
  assert.deepEqual(result.boards.sideboard, [{ card_id: 'new', quantity: 1 }]);
});

test('every malformed, unmatched, ambiguous or forged-ID line is reported', async () => {
  const text = 'Main\n0 Opt\n-1 Opt\n1.5 Opt\nOpt\n2147483648 Opt\n1 Missing\n1 Island\n1 Opt [id:forged]\nconstructor';
  const result = await resolveBoardsText(text, deck, async () => [{ id: 'almost', name: 'Missing Card' }]);
  assert.deepEqual(result.errors.map(e => e.line), [2, 3, 4, 5, 6, 7, 8, 9, 10]);
  assert.equal(result.errors.find(e => e.line === 7).reason, 'unmatched');
  assert.equal(result.errors.find(e => e.line === 8).reason, 'ambiguous');
  assert.deepEqual(result.boards.main, []);
});

test('duplicate rows merge safely and reject quantity overflow', async () => {
  const result = await resolveBoardsText('1 Opt\n2 Opt', deck, noSearch);
  assert.deepEqual(result.boards.main, [{ card_id: 'opt', quantity: 3 }]);
  assert.deepEqual(result.errors, []);
  const overflow = await resolveBoardsText('2147483647 Opt\n1 Opt', deck, noSearch);
  assert.equal(overflow.errors[0].reason, 'invalid');
});

test('failed card searches reject instead of producing an incomplete replacement', async () => {
  await assert.rejects(resolveBoardsText('1 New Spell', deck, async () => { throw new Error('offline'); }), /offline/);
});

test('built and synced decks are read-only; ordinary decks remain editable', () => {
  assert.equal(boardsReadOnly({ checked_out: 1 }), true);
  assert.equal(boardsReadOnly({ source: 'moxfield' }), true);
  assert.equal(boardsReadOnly(deck), false);
});
