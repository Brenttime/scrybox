import test from 'node:test';
import assert from 'node:assert/strict';
import { register } from 'node:module';
import { gzipSync } from 'node:zlib';
import { scanTelemetry } from './scanTelemetry.js';

// Exercise both production message handlers, the real reader and the actual
// telemetry POST serializer. Substitute only browser APIs, assets and ONNX.
const ort = `export const env = {wasm:{}}; export class Tensor {};
  export const InferenceSession = {create: async () => ({run: () => globalThis.runModel()})};`;
register('data:text/javascript,' + encodeURIComponent(`
  export async function resolve(spec, ctx, next) {
    if (spec === 'onnxruntime-web/wasm') return {shortCircuit:true,url:${JSON.stringify('data:text/javascript,' + encodeURIComponent(ort))}};
    try { return await next(spec, ctx); } catch (e) {
      if (spec.startsWith('.') && !/\\.[mc]?js$/.test(spec)) return next(spec + '.js', ctx);
      throw e;
    }
  }`));

test('probe clock legs, detector and optional outline reach telemetry, without returning pixels', async (t) => {
  if (!globalThis.navigator) globalThis.navigator = { userAgent: 'test' };
  let ticks = 1000, inWorker = false, detectMs = 15, mode = 'empty';
  let worker, batch;
  const readbacks = [], replies = [];
  t.mock.method(performance, 'now', () => ticks - (inWorker ? 200 : 0));
  t.mock.getter(performance, 'timeOrigin', () => 100000 + (inWorker ? 200 : 0));
  globalThis.runModel = () => {
    ticks += detectMs;
    if (mode === 'error') throw new Error('detector rejected');
    return { sharpness: { data: [mode === 'empty' ? 0 : 1] }, corners: { data: [0,0,0.7,0,0.7,0.9,0,0.9] } };
  };
  globalThis.self = { postMessage(msg, transfer) {
    const data = structuredClone(msg, { transfer });
    replies.push(data);
    inWorker = false; ticks += 7; queueMicrotask(() => worker.onmessage({ data }));
  } };
  globalThis.Worker = class {
    constructor() { worker = this; }
    postMessage(msg, transfer) {
      const data = structuredClone(msg, { transfer });
      if (msg.small) assert.equal(msg.small.byteLength, 0, 'the worker owns the transferred buffer');
      queueMicrotask(() => { ticks += 11; inWorker = true; self.onmessage({ data }); });
    }
  };
  globalThis.OffscreenCanvas = class {
    constructor(w, h) { this.width = w; this.height = h; }
    getContext() { return { drawImage() {}, getImageData: (_x, _y, w, h) => {
      readbacks.push(w); return { data: new Uint8ClampedArray(w * h * 4) };
    } }; }
  };
  t.mock.method(globalThis, 'fetch', async (url, opts) => {
    if (url === '/api/cardscan/telemetry') { batch = JSON.parse(opts.body); return new Response(); }
    if (url.endsWith('manifest.json')) return Response.json({ index:'ix.gz', rec:'rec', dict:'dict' });
    if (url.endsWith('ix.gz')) return new Response(gzipSync(JSON.stringify({ names:[], sets:[], printings:[] })));
    return new Response('a');
  });
  await import('./clientScanWorker.js');
  const { readOnDevice } = await import('./clientScan.js');
  async function pass(outcome) {
    const out = await readOnDevice({}, 240, 320);
    const tel = scanTelemetry.begin({ mode:'auto', sw:240, sh:320 });
    tel.local(out); tel.end({ outcome });
    return out;
  }
  await pass('no-card'); // retained ordinary sample
  await pass('no-card'); // ordinary sample suppressed
  detectMs = 927;
  const empty = await pass('no-card'); // slow empty must survive sampling
  assert.deepEqual(empty.candidates, []);
  assert.deepEqual(readbacks, [384,384,384], 'no quad: never read full-frame pixels');
  mode = 'clipped'; detectMs = 18;
  const card = await pass('miss');
  assert.equal(card.candidates.length, 1);
  assert.ok(!card.results.some(r => r.ok), 'a corner hit alone is not proof');
  assert.deepEqual(readbacks.slice(-2), [384,240]);
  mode = 'error';
  assert.match((await pass('miss')).error, /detector rejected/);
  scanTelemetry.flush();
  assert.equal(batch.records.length, 4);
  const [first, stalled, clipped, failed] = batch.records;
  assert.equal(first.ms.probe_outline_runs, 1);
  assert.equal(stalled.ms.probe_outline_runs, 0, 'unchanged scene skipped the expensive outline');
  assert.equal(stalled.ms.probe_outline_ms, 0);
  assert.equal(stalled.ms.probe_detect_ms, 927);
  assert.equal(stalled.ms.probe_worker_ms, 927);
  assert.equal(stalled.ms.probe_outbound_ms, 11);
  assert.equal(stalled.ms.probe_inbound_ms, 7);
  assert.equal(stalled.ms.probe_ms, 945);
  assert.ok(!('probe_outline_ms' in clipped.ms), 'corners bypass outline on probe');
  assert.equal(clipped.ms.probe_detect_ms, 18);
  assert.equal(failed.ms.probe_detect_ms, 18);
  assert.equal(failed.local_error, 'detector rejected');
  assert.ok(replies.every(r => !('small' in r)), 'no unused return transfer, including error');
});
