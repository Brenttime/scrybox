import test from 'node:test';
import assert from 'node:assert/strict';
import { isChunkError, reloadForNewDeploy } from './lazyView.js';

test('isChunkError recognises stale-chunk failures from every browser', () => {
  for (const m of [
    'Failed to fetch dynamically imported module: https://x/assets/a.js',
    'Importing a module script failed.',
    'error loading dynamically imported module',
    'Unable to preload CSS for /assets/a.css',
  ]) {
    assert.equal(isChunkError(new Error(m)), true, m);
    assert.equal(isChunkError(m), true, `string ${m}`);
  }
  assert.equal(isChunkError(new TypeError('x is undefined')), false);
  assert.equal(isChunkError(null), false);
});

test('reloadForNewDeploy reloads at most once per 30 s', (t) => {
  const store = new Map();
  globalThis.sessionStorage = { getItem: k => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)) };
  let reloads = 0;
  globalThis.window = { location: { reload: () => { reloads++; } } };
  let now = 1_000_000;
  t.mock.method(Date, 'now', () => now);
  t.after(() => { delete globalThis.window; delete globalThis.sessionStorage; });

  assert.equal(reloadForNewDeploy(), true);
  assert.equal(reloadForNewDeploy(), false, 'loop guard');
  now += 29_999;
  assert.equal(reloadForNewDeploy(), false);
  now += 1;
  assert.equal(reloadForNewDeploy(), true);
  assert.equal(reloads, 2);
});
