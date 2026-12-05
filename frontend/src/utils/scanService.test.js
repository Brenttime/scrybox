import test from 'node:test';
import assert from 'node:assert/strict';
import { watchScanService, SERVICE_RETRY_MS } from './scanService.js';

const flush = () => new Promise(r => setImmediate(r));
function harness(replies) {
  const states = [], waits = [], calls = [];
  let pending = null;
  const fetchFn = url => {
    calls.push(url);
    const r = replies.shift();
    return r instanceof Error ? Promise.reject(r) : Promise.resolve(r);
  };
  const setTimer = (fn, ms) => { waits.push(ms); pending = fn; return waits.length; };
  const fire = () => { const fn = pending; pending = null; fn(); };
  return { states, waits, calls, fetchFn, setTimer, fire, onState: s => states.push(s) };
}

test('warm-up 503 then healthy: retries with backoff and recovers without remount', async () => {
  const h = harness([{ ok: false, status: 503 }, new Error('net'), { ok: true, status: 200 }]);
  watchScanService({ ...h, clearTimer: () => {} });
  await flush();
  assert.deepEqual(h.states, [false]);
  h.fire(); await flush();
  h.fire(); await flush();
  assert.deepEqual(h.states, [false, false, true]);
  assert.deepEqual(h.waits, SERVICE_RETRY_MS.slice(0, 2), 'no timer after healthy');
  assert.deepEqual(h.calls, Array(3).fill('/api/cardscan/status'));
});

test('backoff caps at the last delay', async () => {
  const h = harness(Array(8).fill({ ok: false, status: 503 }));
  watchScanService({ ...h, clearTimer: () => {} });
  for (let i = 0; i < 7; i++) { await flush(); h.fire(); }
  await flush();
  assert.equal(h.waits.at(-1), SERVICE_RETRY_MS.at(-1));
  assert.equal(h.waits.length, 8);
});

test('401 is not an engine outage: no state, no retry', async () => {
  const h = harness([{ ok: false, status: 401 }]);
  watchScanService({ ...h, clearTimer: () => {} });
  await flush();
  assert.deepEqual(h.states, []);
  assert.deepEqual(h.waits, []);
});

test('stop cancels the pending retry and ignores a late reply', async () => {
  let cleared = null;
  const h = harness([{ ok: false, status: 503 }]);
  const stop = watchScanService({ ...h, clearTimer: t => { cleared = t; } });
  stop();
  await flush();
  assert.deepEqual(h.states, []);
  assert.deepEqual(h.waits, []);
  const h2 = harness([{ ok: false, status: 503 }]);
  const stop2 = watchScanService({ ...h2, clearTimer: t => { cleared = t; } });
  await flush();
  stop2();
  assert.equal(cleared, 1);
});
