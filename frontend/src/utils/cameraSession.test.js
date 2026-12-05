// Camera start/stop races (#220): late getUserMedia after stop/unmount,
// overlapping starts resolving out of order, and a <video> that won't play.
import test from 'node:test';
import assert from 'node:assert/strict';
import { createCameraSession } from './cameraSession.js';

const fakeStream = name => {
  const track = { stopped: false, stop() { this.stopped = true; } };
  return { name, track, getTracks: () => [track], get stopped() { return track.stopped; } };
};
const deferred = () => {
  let resolve, reject;
  const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
  return { promise, resolve, reject };
};

test('stream that resolves after stop (unmount during the prompt) is stopped, not attached', async () => {
  const cam = createCameraSession();
  const gum = deferred();
  const attached = [];
  const p = cam.start({ acquire: () => gum.promise, attach: async s => { attached.push(s); } });
  cam.stop();
  const s = fakeStream('late');
  gum.resolve(s);
  assert.deepEqual(await p, { stale: true });
  assert.equal(s.stopped, true);
  assert.deepEqual(attached, []);
  assert.equal(cam.stream, null);
});

test('two starts resolving in reverse order: the newest stays attached and live', async () => {
  const cam = createCameraSession();
  const g1 = deferred(), g2 = deferred();
  const attached = [];
  const attach = async s => { attached.push(s.name); };
  const p1 = cam.start({ acquire: () => g1.promise, attach });
  const p2 = cam.start({ acquire: () => g2.promise, attach });
  const s1 = fakeStream('old'), s2 = fakeStream('new');
  g2.resolve(s2);
  assert.deepEqual(await p2, { stream: s2 });
  g1.resolve(s1);
  assert.deepEqual(await p1, { stale: true });
  assert.equal(s1.stopped, true);
  assert.equal(s2.stopped, false);
  assert.equal(cam.stream, s2);
  assert.deepEqual(attached, ['new']);
});

test('play() rejection surfaces the error and stops the stream', async () => {
  const cam = createCameraSession();
  const s = fakeStream('cam');
  await assert.rejects(
    cam.start({ acquire: async () => s, attach: async () => { throw new Error('NotAllowedError'); } }),
    /NotAllowedError/,
  );
  assert.equal(s.stopped, true);
  assert.equal(cam.stream, null);
});

test('stop during attach: stale result, no error, stream stopped once owned', async () => {
  const cam = createCameraSession();
  const s = fakeStream('cam');
  const play = deferred(), entered = deferred();
  const p = cam.start({ acquire: async () => s, attach: () => { entered.resolve(); return play.promise; } });
  await entered.promise;
  cam.stop();
  play.reject(new Error('AbortError'));
  assert.deepEqual(await p, { stale: true });
  assert.equal(s.stopped, true);
});

test('acquire rejection after stop is stale, not an error; a current one throws', async () => {
  const cam = createCameraSession();
  const gum = deferred();
  const p = cam.start({ acquire: () => gum.promise, attach: async () => {} });
  cam.stop();
  gum.reject(new Error('NotAllowedError'));
  assert.deepEqual(await p, { stale: true });
  await assert.rejects(cam.start({ acquire: async () => { throw new Error('denied'); }, attach: async () => {} }), /denied/);
});

test('a new start stops the previous live stream', async () => {
  const cam = createCameraSession();
  const a = fakeStream('a'), b = fakeStream('b');
  await cam.start({ acquire: async () => a, attach: async () => {} });
  await cam.start({ acquire: async () => b, attach: async () => {} });
  assert.equal(a.stopped, true);
  assert.equal(b.stopped, false);
  assert.equal(cam.stream, b);
});

test('isCurrent() lets acquire skip a fallback request once superseded', async () => {
  const cam = createCameraSession();
  const first = deferred();
  let calls = 0;
  const p = cam.start({
    acquire: async isCurrent => {
      calls++;
      try { return await first.promise; } catch (e) {
        if (!isCurrent()) throw e;
        calls++; return fakeStream('fallback');
      }
    },
    attach: async () => {},
  });
  cam.stop();
  first.reject(new Error('OverconstrainedError'));
  assert.deepEqual(await p, { stale: true });
  assert.equal(calls, 1);
});
