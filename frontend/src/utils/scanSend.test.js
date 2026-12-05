import test from 'node:test';
import assert from 'node:assert/strict';
import { sendInChunks } from './scanSend.js';

const rows = n => Array.from({ length: n }, (_, i) => ({ key: `k${i}` }));
const ok = part => ({ okRows: part, entries: part.map(r => ({ id: r.key })) });

test('network error on a later chunk still reports the acknowledged rows (#219)', async () => {
  const parts = [rows(250), rows(1).map(r => ({ key: 'late' }))];
  const calls = [];
  const out = await sendInChunks(parts, async (part) => {
    calls.push(part.length);
    if (calls.length === 2) throw new TypeError('Failed to fetch');
    return ok(part);
  });
  assert.deepEqual(calls, [250, 1]);
  assert.equal(out.sentRows.length, 250);
  assert.equal(out.entries.length, 250);
  assert.ok(out.error instanceof TypeError);
  assert.ok(!out.sentRows.some(r => r.key === 'late'));
});

test('first failure stops the loop; later chunks are not posted', async () => {
  let n = 0;
  const out = await sendInChunks([rows(2), rows(2), rows(2)], async (part) => {
    n += 1;
    if (n === 2) throw new Error('send failed');
    return ok(part);
  });
  assert.equal(n, 2);
  assert.equal(out.sentRows.length, 2);
  assert.equal(out.error.message, 'send failed');
});

test('a failure on the first chunk reports nothing sent', async () => {
  const out = await sendInChunks([rows(3)], async () => { throw new TypeError('Failed to fetch'); });
  assert.deepEqual(out.sentRows, []);
  assert.ok(out.error);
});

test('all chunks succeed: partial okRows are kept, no error', async () => {
  const out = await sendInChunks([rows(2), rows(2)], async part => ({ okRows: part.slice(1), entries: [] }));
  assert.equal(out.sentRows.length, 2);
  assert.equal(out.error, null);
});
