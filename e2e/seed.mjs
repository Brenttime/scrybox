// Seed a throwaway Scrybox instance for the Playwright suite.
// Usage: SCRYBOX_E2E_BASE_URL=http://host:3001 node seed.mjs
// Creates the admin account through the real first-run bootstrap API, then
// adds a few cards (picked from the committed local-Scryfall bulk fixture, so
// no network is needed), one deck and one list. Writes ids to .seed.json.
import { readFileSync, writeFileSync } from 'node:fs';
import { gunzipSync } from 'node:zlib';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import { CREDS, SEED_FILE } from './fixtures/constants.js';

const here = dirname(fileURLToPath(import.meta.url));
const BASE = process.env.SCRYBOX_E2E_BASE_URL;
if (!BASE) throw new Error('SCRYBOX_E2E_BASE_URL is required');
if (/:(3001|3002|3443|13443)$/.test(new URL(BASE).host) && /^(localhost|127\.|192\.168\.4\.37)/.test(new URL(BASE).hostname)) {
  throw new Error(`refusing to seed what looks like production: ${BASE}`);
}

const bulk = gunzipSync(readFileSync(join(here, '..', 'server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz')))
  .toString('utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l));
const pick = (name, set) => {
  const c = bulk.find((x) => x.name === name && x.set === set);
  if (!c) throw new Error(`fixture lacks ${name} (${set})`);
  return { id: `mtg-${c.id}`, name: c.name, set: c.set };
};
export const CARDS = {
  bolt: pick('Lightning Bolt', 'sld'),
  elves: pick('Llanowar Elves', 'm12'),
  counterspell: pick('Counterspell', 'dmr'),
  blackBolt: pick('Black Bolt, Inhuman King', 'msc'),
  dvana: pick("D'Vana Tendi, Optimistic Ensign", 'trk'),
};

async function call(method, path, token, body) {
  const res = await fetch(BASE + path, {
    method,
    headers: { 'Content-Type': 'application/json', ...(token ? { Authorization: `Bearer ${token}` } : {}) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  if (!res.ok) throw new Error(`${method} ${path} -> ${res.status} ${text.slice(0, 300)}`);
  return text ? JSON.parse(text) : {};
}

const cfg = await call('GET', '/api/auth/config');
const auth = cfg.setupRequired
  ? await call('POST', '/api/auth/bootstrap', null, CREDS)
  : await call('POST', '/api/auth/login', null, CREDS);
const { token } = auth;
// Mark first-run setup done so the wizard overlay does not cover every view.
await call('PUT', '/api/settings', token, { setup_complete: true });

const add = (card, quantity) => call('POST', '/api/collection', token, {
  card_id: card.id, quantity, condition: 'Near Mint', printing: 'Normal', language: 'English', purchase_price: 0, stackable: true,
});
await add(CARDS.bolt, 4);
await add(CARDS.elves, 2);
await add(CARDS.counterspell, 1);
await add(CARDS.blackBolt, 1);

const deck = await call('POST', '/api/decks', token, { name: 'Seed Deck', format: 'commander' });
await call('POST', `/api/decks/${deck.id}/cards`, token, { card_id: CARDS.bolt.id, quantity: 1 });
const list = await call('POST', '/api/lists', token, { name: 'Seed List' });
await call('POST', `/api/lists/${list.id}/cards`, token, { card_id: CARDS.counterspell.id, quantity: 1 });

writeFileSync(join(here, SEED_FILE), JSON.stringify({ base: BASE, token, user: auth.user, deckId: deck.id, listId: list.id, cards: CARDS }, null, 2));
console.log(`seeded ${BASE}: user ${CREDS.username}, deck ${deck.id}, list ${list.id}`);
