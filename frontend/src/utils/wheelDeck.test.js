import test from 'node:test';
import assert from 'node:assert/strict';
import { createWheelDeck } from './wheelDeck.js';
import { deckNameFor } from './commanderWheel.js';

const json = (status, body) => ({ ok: status >= 200 && status < 300, status, json: async () => body });
function stubFetch(t, responses) {
  const calls = [];
  t.mock.method(globalThis, 'fetch', async (url, init) => {
    calls.push({ url, init });
    const r = responses.shift();
    if (r instanceof Error) throw r;
    return r;
  });
  return calls;
}
const card = { name: 'Atraxa, Grand Unifier', color_identity: ['W', 'U', 'B', 'G'] };

test('posts a 100-card Commander deck seeded with the commander, then reports it landed', async (t) => {
  const calls = stubFetch(t, [json(201, { id: 9 }), json(200, { cards: [{ name: card.name }] })]);
  assert.deepEqual(await createWheelDeck(card, 'rolled'), { id: 9, landed: true });
  assert.equal(calls[0].url, '/api/decks');
  assert.equal(calls[0].init.method, 'POST');
  const body = JSON.parse(calls[0].init.body);
  assert.deepEqual(body, {
    name: deckNameFor(card), description: 'rolled', format: 'Commander / EDH',
    category: 'Casual', target_size: 100, decklist_text: `1 ${card.name}`,
  });
  assert.equal(calls[1].url, '/api/decks/9');
});

test('a failed or empty read-back still returns the new deck, landed=false', async (t) => {
  stubFetch(t, [json(201, { id: 3 }), json(500, {})]);
  assert.deepEqual(await createWheelDeck(card, ''), { id: 3, landed: false });
  t.mock.restoreAll();
  stubFetch(t, [json(201, { id: 4 }), new Error('offline')]);
  assert.deepEqual(await createWheelDeck(card, ''), { id: 4, landed: false });
  t.mock.restoreAll();
  stubFetch(t, [json(201, { id: 5 }), json(200, { cards: [] })]);
  assert.deepEqual(await createWheelDeck(card, ''), { id: 5, landed: false });
});

test('create failures throw with the status', async (t) => {
  stubFetch(t, [json(400, { error: 'bad' })]);
  await assert.rejects(createWheelDeck(card, ''), /create deck 400/);
  t.mock.restoreAll();
  stubFetch(t, [json(200, {})]);
  await assert.rejects(createWheelDeck(card, ''), /create deck 200/, 'ok without an id is still a failure');
  t.mock.restoreAll();
  stubFetch(t, [{ ok: false, status: 502, json: async () => { throw new SyntaxError('html'); } }]);
  await assert.rejects(createWheelDeck(card, ''), /create deck 502/, 'non-JSON error page');
});
