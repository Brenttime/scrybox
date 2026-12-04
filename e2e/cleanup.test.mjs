// Offline tests for the per-test cleanup helper: `node --test` in e2e/.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { trackNew } from './fixtures/cleanup.mjs';

function fakeApi(rows, { failFirstGet = false } = {}) {
  let gets = 0;
  const deleted = [];
  return {
    deleted,
    list: async () => {
      gets += 1;
      if (failFirstGet && gets === 1) throw new Error('GET /api/decks -> 500');
      return rows.map((id) => ({ id }));
    },
    remove: async (id) => { deleted.push(id); rows.splice(rows.indexOf(id), 1); },
    idOf: (r) => r.id,
  };
}

test('deletes only ids created after the snapshot', async () => {
  const rows = [1, 2];
  const api = fakeApi(rows);
  const t = trackNew(api);
  await t.snapshot();
  rows.push(3, 4);
  assert.deepEqual(await t.cleanup(), [3, 4]);
  assert.deepEqual(api.deleted, [3, 4]);
  assert.deepEqual(rows, [1, 2]);
});

test('a failed snapshot deletes nothing (no empty-baseline wipe)', async () => {
  const rows = [1, 2];
  const api = fakeApi(rows, { failFirstGet: true });
  const t = trackNew(api);
  await assert.rejects(t.snapshot(), /500/);
  assert.deepEqual(await t.cleanup(), []);
  assert.deepEqual(api.deleted, []);
});

test('one failed DELETE does not stop the rest, and is reported', async () => {
  const rows = [1];
  const api = fakeApi(rows);
  const t = trackNew({ ...api, remove: async (id) => { if (id === 2) throw new Error('500'); await api.remove(id); } });
  await t.snapshot();
  rows.push(2, 3);
  await assert.rejects(t.cleanup(), /could not delete 2: 500/);
  assert.deepEqual(api.deleted, [3]);
});

test('cleanup without a snapshot deletes nothing', async () => {
  const api = fakeApi([1, 2]);
  assert.deepEqual(await trackNew(api).cleanup(), []);
  assert.deepEqual(api.deleted, []);
});
