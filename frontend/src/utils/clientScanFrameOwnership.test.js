// #209: a read that fails before drawing (reader reload failure) must not let
// the server fallback upload the PREVIOUS read's frame. Real clientScan.js with
// fake Worker/canvas globals; each canvas "encodes" the source it last drew.
import test from 'node:test';
import assert from 'node:assert/strict';
import { register } from 'node:module';

register('data:text/javascript,' + encodeURIComponent(`
export async function resolve(spec, ctx, next) {
  try { return await next(spec, ctx); } catch (e) {
    if (/^\\.\\.?\\//.test(spec) && !/\\.[mc]?js$/.test(spec)) return next(spec + '.js', ctx);
    throw e;
  }
}`));

let loadReply = () => ({ ready: true, info: { threads: 1 } });
const workers = [];
globalThis.localStorage = { getItem: () => null };
globalThis.DecompressionStream = class {};
globalThis.window = globalThis;
globalThis.Worker = class {
  constructor() { this.dead = false; workers.push(this); }
  terminate() { this.dead = true; }
  postMessage(msg) {
    const data = msg.type === 'load' ? loadReply()
      : msg.type === 'probe' ? { out: { candidates: [] }, quad: null } : {};
    queueMicrotask(() => { if (!this.dead) this.onmessage({ data: { ...data, id: msg.id } }); });
  }
};
globalThis.OffscreenCanvas = class {
  constructor(w, h) { this.width = w; this.height = h; this.drawn = null; }
  getContext() {
    return {
      drawImage: (src) => { this.drawn = src.tag; },
      getImageData: (x, y, w, h) => ({ data: new Uint8ClampedArray(w * h * 4) }),
    };
  }
  convertToBlob() { return Promise.resolve({ frameOf: this.drawn }); }
};
const cs = await import('./clientScan.js');
const src = (tag) => ({ tag });

test('reload failure before the draw: no stale previous-card JPEG', async () => {
  const a = await cs.readOnDevice(src('A'), 1280, 720);
  assert.equal(a.error, undefined);
  assert.deepEqual(await cs.lastFrameJpeg(), { frameOf: 'A' }, 'a drawn read reuses its own frame');
  // The worker crashes after startup (models lost) and the reload fails.
  loadReply = () => ({ ready: false, error: 'reload failed', threads: 1 });
  workers[workers.length - 1].onerror({ message: 'crash' });
  const b = await cs.readOnDevice(src('B'), 1280, 720);
  assert.match(b.error, /reload failed/);
  assert.equal(await cs.lastFrameJpeg(), null, 'card A must not be uploaded for card B');
});
