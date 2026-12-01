import test from 'node:test';
import assert from 'node:assert/strict';
import { getRememberedTab, getRememberedView, forgetOpenSubviews, rememberView, clearRememberedView, rememberOpen, clearOpen } from './viewMemory.js';

// Minimal in-memory localStorage; `broken` makes every call throw (private mode).
function installStorage() {
  const map = new Map();
  const store = {
    broken: false,
    map,
    getItem(k) { if (store.broken) throw new Error('blocked'); return map.has(k) ? map.get(k) : null; },
    setItem(k, v) { if (store.broken) throw new Error('quota'); map.set(k, String(v)); },
    removeItem(k) { if (store.broken) throw new Error('blocked'); map.delete(k); },
  };
  globalThis.localStorage = store;
  return store;
}
const login = (s, username) => s.setItem('bindarr_user', JSON.stringify({ username }));

test('fresh, garbage and unknown entries boot on the dashboard', () => {
  const s = installStorage();
  assert.equal(getRememberedTab(), 'dashboard');
  login(s, 'brent');
  s.setItem('scrybox_view_brent', 'renamed-tab');
  assert.equal(getRememberedTab(), 'dashboard');
  s.setItem('scrybox_view_brent', '{"tab":"nope"}');
  assert.deepEqual(getRememberedView(), { tab: 'dashboard' });
});

test('tab memory is per username and survives a rewritten user blob', () => {
  const s = installStorage();
  login(s, 'brent');
  rememberView('collection');
  s.setItem('bindarr_user', JSON.stringify({ username: 'brent', share_token: 'rotated' }));
  assert.equal(getRememberedTab(), 'collection');
  login(s, 'totoro');
  assert.equal(getRememberedTab(), 'dashboard');
  rememberView('settings');
  login(s, 'brent');
  assert.equal(getRememberedTab(), 'collection');
});

test('corrupt user JSON falls into the anon bucket instead of throwing', () => {
  const s = installStorage();
  s.setItem('bindarr_user', '{oops');
  assert.doesNotThrow(() => rememberView('collection'));
  assert.equal(getRememberedTab(), 'collection');
  s.map.delete('bindarr_user');
  assert.equal(getRememberedTab(), 'collection', 'same anonymous bucket');
  login(s, 'brent');
  assert.equal(getRememberedTab(), 'dashboard', 'not leaked into a real account');
});

test('an open deck is restored across refresh, and opening one updates the saved entry immediately', () => {
  const s = installStorage();
  login(s, 'brent');
  rememberView('deckbuilder');
  assert.deepEqual(getRememberedView(), { tab: 'deckbuilder' });
  rememberOpen('deckbuilder', 42);
  assert.deepEqual(getRememberedView(), { tab: 'deckbuilder', deckId: '42' });
  clearOpen('deckbuilder');
  assert.deepEqual(getRememberedView(), { tab: 'deckbuilder' });
});

test('opening a list while on another tab does not switch the remembered tab', () => {
  const s = installStorage();
  login(s, 'brent');
  rememberView('collection');
  rememberOpen('lists', 7);
  assert.deepEqual(getRememberedView(), { tab: 'collection' });
  rememberView('lists');
  assert.deepEqual(getRememberedView(), { tab: 'lists', listId: '7' });
});

test('a deliberate tab switch forgets open deck/list ids', () => {
  const s = installStorage();
  login(s, 'brent');
  rememberOpen('lists', 7);
  forgetOpenSubviews();
  rememberView('lists');
  assert.deepEqual(getRememberedView(), { tab: 'lists' });
});

test('clearRememberedView drops only the named (or current) account', () => {
  const s = installStorage();
  login(s, 'other');
  rememberView('rules');
  login(s, 'brent');
  rememberView('collection');
  clearRememberedView();
  assert.equal(getRememberedTab(), 'dashboard');
  login(s, 'other');
  assert.equal(getRememberedTab(), 'rules', 'other account untouched');
  login(s, 'brent');
  clearRememberedView('other');
  login(s, 'other');
  assert.equal(getRememberedTab(), 'dashboard', 'named account cleared');
});

test('blocked storage never throws', () => {
  const s = installStorage();
  s.broken = true;
  assert.equal(getRememberedTab(), 'dashboard');
  assert.deepEqual(getRememberedView(), { tab: 'dashboard' });
  assert.doesNotThrow(() => {
    rememberView('deckbuilder'); rememberView('collection'); forgetOpenSubviews();
    rememberOpen('deckbuilder', 1); clearOpen('lists'); clearRememberedView(); clearRememberedView('x');
  });
});
