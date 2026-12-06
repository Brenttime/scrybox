import test from 'node:test';
import assert from 'node:assert/strict';
import { openScannerCamera, tuneScannerCamera } from './scannerCamera.js';

test('expired device id falls back to rear camera with the original resolution and rate', async () => {
  const calls = [];
  const stream = {};
  const media = { async getUserMedia(req) {
    calls.push(req);
    if (calls.length === 1) throw new DOMException('stale', 'OverconstrainedError');
    return stream;
  } };
  assert.equal(await openScannerCamera(media, 'old'), stream);
  const size = { width: { ideal: 2560 }, height: { ideal: 1440 }, frameRate: { ideal: 30 } };
  assert.deepEqual(calls, [
    { audio: false, video: { ...size, deviceId: { exact: 'old' } } },
    { audio: false, video: { ...size, facingMode: { ideal: 'environment' } } },
  ]);
});

test('denied permission does not cause a second camera request', async () => {
  let calls = 0;
  await assert.rejects(openScannerCamera({ async getUserMedia() {
    calls++; throw new DOMException('no', 'NotAllowedError');
  } }, 'saved'), { name: 'NotAllowedError' });
  assert.equal(calls, 1);
});

test('only renegotiate a decoded low-res stream with HD capability; failure is nonfatal', async () => {
  const calls = [];
  const track = { getConstraints: () => ({ frameRate: { ideal: 30 } }),
    async applyConstraints(c) { calls.push(c); throw new Error('unsupported'); } };
  const hd = { width: { max: 1920 } };
  for (const [w, h, caps] of [[0, 0, hd], [720, 1280, hd], [480, 640, {}], [480, 640, { width: { max: 640 } }]]) {
    await tuneScannerCamera(track, { videoWidth: w, videoHeight: h }, caps);
  }
  assert.deepEqual(calls, []);
  await tuneScannerCamera(track, { videoWidth: 480, videoHeight: 640 }, hd);
  assert.deepEqual(calls, [{ frameRate: { ideal: 30 }, width: { ideal: 1920 }, height: { ideal: 1080 } }]);
});

test('focus keeps existing HD constraints and optional controls', async () => {
  const previous = { width: { ideal: 2560 }, advanced: [{ exposureMode: 'continuous' }] };
  let applied;
  await tuneScannerCamera({ getConstraints: () => previous, applyConstraints(c) { applied = c; } },
    { videoWidth: 1080, videoHeight: 1920 }, { focusMode: ['continuous'] });
  assert.deepEqual(applied, { width: previous.width, advanced: [{ exposureMode: 'continuous' }, { focusMode: 'continuous' }] });
  assert.equal(previous.advanced.length, 1);
});