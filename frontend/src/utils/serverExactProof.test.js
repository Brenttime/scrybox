import test from 'node:test';
import assert from 'node:assert/strict';
import { exactFrame } from './fastScan.js';

const id = '8ad6ca9e-727f-4df9-9e8a-5ad173156b4a';
const card = { id: `mtg-${id}`, name: 'Hornet Queen', set_id: 'slz', number: '320' };
const success = { ok: true, number: 1, card, title: card.name, cached: false, via: 'title+set+collector', collector_proof_id: id };
const adjudicate = row => exactFrame({ results: [row] }, true).results[0];

test('a certified server response cannot identify either BFZ layout from its shared footer', () => {
  for (const [id, number] of [['58a735c9-08a1-4950-bf8c-ed1cfba76765', '250'], ['84908444-ee0f-430b-9a5e-f6810aa8bce1', '250a']]) {
    const row = { ...success, title: 'Plains', collector_proof_id: id, card: { id: `mtg-${id}`, name: 'Plains', set_id: 'bfz', number } };
    assert.equal(adjudicate(row).ok, false);
    assert.equal(adjudicate(row).card, undefined);
    assert.equal(adjudicate({ ...row, card: { ...row.card, set_id: undefined } }).ok, false);
    assert.equal(adjudicate({ ...row, card: { ...row.card, number: undefined } }).ok, false);
    const local = { ok: true, title: 'Plains', scryfallId: id, set: 'bfz', num: number, via: 'unique physical printing' };
    assert.equal(exactFrame({ results: [local] }).results[0].ok, false);
  }
});

test('server proof is bound to the fresh observed printing and the exact wire contract', () => {
  assert.equal(adjudicate(success), success);
  for (const change of [
    { via: 'unique physical printing' }, { via: 'unique printed title' }, { via: 'title+collector (retro frame)' },
    { cached: true }, { cached: undefined }, { cached: 0 }, { cached: 'false' },
    { collector_proof_id: undefined }, { collector_proof_id: [id] }, { collector_proof_id: '' },
    { collector_proof_id: '69e90acc-96c3-4f4b-96cd-e6998c75824d' }, { card: { ...card, id } },
    { title: '' }, { title: ' ' }, { title: true }, { title: 'Flicker' }, { ok: 1 },
    { choices: [card] }, { choices: {} }, { guess_of: 'another printing' }, { guess: 'context' },
  ]) {
    const result = adjudicate({ ...success, ...change });
    assert.equal(result.ok, false, JSON.stringify(change));
    assert.equal(result.card, undefined);
  }
});
