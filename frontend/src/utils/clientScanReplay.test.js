// Offline client-scan replay harness (scripts/client-scan-replay.mjs, #187):
// scoring rules, the built-in PNG decoder and an end-to-end CLI run on the
// committed tiny fixture (scripts/client-scan-replay/fixture) with a stub
// reader, so the frame loop, server-answer scoring and baseline gate are
// exercised without ORT models or the card index.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import zlib from 'node:zlib';
import { fileURLToPath } from 'node:url';
import { verdict, diffRuns, serverAnswer, summarize } from '../../../scripts/client-scan-replay/score.mjs';
import { decodePng, decodeFrame } from '../../../scripts/client-scan-replay/image.mjs';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../../..');
const script = path.join(root, 'scripts/client-scan-replay.mjs');
const fixture = path.join(root, 'scripts/client-scan-replay/fixture');
const stub = path.join(fixture, 'stub-reader.mjs');
const frames = path.join(fixture, 'frames');
const baseline = path.join(fixture, 'baseline.json');

function run(...args) {
  const r = spawnSync(process.execPath, [script, '--reader-module', stub, ...args], { cwd: root, encoding: 'utf8' });
  return { code: r.status, out: r.stdout + r.stderr };
}

const srv = (ids, titles = []) => ({ cards: 1, ids, label: '', titles });

test('verdict: agree, wrong, guessDiff, titleConflict, clientOnly, serverOnly, bothMiss', () => {
  assert.equal(verdict({ ok: true, id: 'a', server: srv(['a']) }), 'agree');
  assert.equal(verdict({ ok: true, id: 'b', title: 'X', server: srv(['a'], ['X']) }), 'wrong');
  assert.equal(verdict({ ok: true, id: 'b', title: 'X', guess: { sure: true }, server: srv(['a'], ['X']) }), 'guessDiff');
  assert.equal(verdict({ ok: true, id: 'b', title: 'Y', guess: { sure: true }, server: srv(['a'], ['X']) }), 'wrong');
  assert.equal(verdict({ ok: true, id: 'b', title: 'Y', server: srv([], ['X']) }), 'titleConflict');
  assert.equal(verdict({ ok: true, id: 'b', title: "Y-y's", server: srv([], ["y y s"]) }), 'clientOnly');
  assert.equal(verdict({ ok: true, id: 'b', title: 'Y', server: null }), 'clientOnly');
  assert.equal(verdict({ ok: false, server: srv(['a']) }), 'serverOnly');
  assert.equal(verdict({ ok: false, server: null }), 'bothMiss');
});

test('serverAnswer keeps proved ids and every read title', () => {
  const s = serverAnswer({ candidates: [{}, {}], results: [{ ok: true, card: { id: 'i', name: 'N', set: 's', num: '1' } }, { ok: false, title: 'T' }] });
  assert.deepEqual(s, { cards: 2, ids: ['i'], label: 'N[s 1]', titles: ['N', 'T'] });
  assert.equal(serverAnswer(null), null);
});

test('diffRuns: lost / changed / new wrong / gained / fixed and frame-set mismatch', () => {
  const row = (frame, ok, id, v) => ({ frame, ok, id, got: id || 'miss', verdict: v });
  const base = { rows: [row('a', true, 'A', 'agree'), row('b', true, 'B', 'agree'), row('c', false, null, 'bothMiss'), row('d', true, 'D', 'wrong'), row('e', true, 'E', 'agree')] };
  const cand = { rows: [row('a', false, null, 'serverOnly'), row('b', true, 'Z', 'wrong'), row('c', true, 'C', 'clientOnly'), row('d', true, 'A', 'agree'), row('f', true, 'F', 'agree')] };
  const d = diffRuns(base, cand);
  assert.deepEqual(d.lost.map(i => i.frame), ['a']);
  assert.deepEqual(d.changed.map(i => i.frame), ['b', 'd']);
  assert.deepEqual(d.newWrong.map(i => i.frame), ['b']);
  assert.deepEqual(d.gained.map(i => i.frame), ['c']);
  assert.deepEqual(d.fixedWrong.map(i => i.frame), ['d']);
  assert.deepEqual(d.onlyBaseline, ['e']);
  assert.deepEqual(d.onlyCandidate, ['f']);
  assert.equal(d.pass, false);
  assert.equal(diffRuns(base, base).pass, true);
  // A gain alone is not a regression.
  assert.equal(diffRuns({ rows: [row('c', false, null, 'bothMiss')] }, { rows: [row('c', true, 'C', 'clientOnly')] }).pass, true);
  // A wrong row that stays wrong (pre-existing) is not new.
  assert.equal(diffRuns({ rows: [row('w', true, 'W', 'wrong')] }, { rows: [row('w', true, 'W', 'wrong')] }).pass, true);
});

test('summarize counts verdicts', () => {
  const s = summarize([{ ok: true, id: 'a', server: srv(['a']), status: 'ready', ms: 5, recCalls: 2, timings: {} }, { ok: false, server: null, status: 'no card', ms: 1, recCalls: 0 }]);
  assert.equal(s.agree, 1); assert.equal(s.bothMiss, 1); assert.equal(s.recCallsPerMatch, 2); assert.deepEqual(s.gated, { ready: 1, 'no card': 1 });
});

// Encode an RGB(A) image as PNG using every row filter type (0-4), so the
// decoder's unfiltering is checked against known pixels.
function encodePng(w, h, ch, px) {
  const crcT = Array.from({ length: 256 }, (_, n) => { let c = n; for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1; return c >>> 0; });
  const crc = (b) => { let c = 0xffffffff; for (const x of b) c = crcT[(c ^ x) & 255] ^ (c >>> 8); return (c ^ 0xffffffff) >>> 0; };
  const chunk = (t, d) => { const l = Buffer.alloc(4); l.writeUInt32BE(d.length); const td = Buffer.concat([Buffer.from(t), d]); const c = Buffer.alloc(4); c.writeUInt32BE(crc(td)); return Buffer.concat([l, td, c]); };
  const stride = w * ch, raw = Buffer.alloc(h * (stride + 1));
  for (let y = 0; y < h; y++) {
    const ft = y % 5; raw[y * (stride + 1)] = ft;
    for (let x = 0; x < stride; x++) {
      const at = (yy, xx) => (yy < 0 || xx < 0 ? 0 : px[yy * stride + xx]);
      const a = at(y, x - ch), b = at(y - 1, x), c = at(y - 1, x - ch);
      const q = a + b - c, pa = Math.abs(q - a), pb = Math.abs(q - b), pc = Math.abs(q - c);
      const pred = [0, a, b, (a + b) >> 1, pa <= pb && pa <= pc ? a : pb <= pc ? b : c][ft];
      raw[y * (stride + 1) + 1 + x] = (px[y * stride + x] - pred) & 255;
    }
  }
  const ih = Buffer.alloc(13); ih.writeUInt32BE(w, 0); ih.writeUInt32BE(h, 4); ih[8] = 8; ih[9] = ch === 4 ? 6 : 2;
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), chunk('IHDR', ih), chunk('IDAT', zlib.deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}

test('decodePng undoes all five row filters (RGB and RGBA)', () => {
  for (const ch of [3, 4]) {
    const w = 7, h = 10, px = Uint8Array.from({ length: w * h * ch }, (_, i) => (i * 37 + (i >> 3) * 11) & 255);
    const img = decodePng(encodePng(w, h, ch, px));
    assert.equal(img.width, w); assert.equal(img.height, h);
    for (let i = 0; i < w * h; i++) {
      for (let k = 0; k < 3; k++) assert.equal(img.data[i * 4 + k], px[i * ch + k]);
      assert.equal(img.data[i * 4 + 3], ch === 4 ? px[i * ch + 3] : 255);
    }
  }
  assert.throws(() => decodePng(Buffer.from('nope')), /not a PNG/);
});

test('decodeFrame without sharp: PNG -> RGBA frame + 384x384 RGB copy; JPEG refused', async () => {
  const { frame, small, decoder } = await decodeFrame(path.join(frames, 'a.png'), 384, null);
  assert.equal(decoder, 'png');
  assert.equal(frame.width, 20); assert.equal(frame.height, 28); assert.equal(frame.data.length, 20 * 28 * 4);
  assert.equal(small.length, 384 * 384 * 3);
  await assert.rejects(decodeFrame('x.jpg', 384, null), /need sharp/);
});

test('CLI on the committed fixture matches the committed baseline (exit 0)', () => {
  for (const extra of [[], ['--two-phase'], ['--stream', '--auto']]) {
    const r = run(frames, '--no-sharp', '--baseline', baseline, ...extra);
    assert.equal(r.code, 0, r.out);
    assert.match(r.out, /4 frames compared; lost 0, changed 0, new wrong 0, gained 0/);
    assert.match(r.out, /BASELINE GATE: PASS/);
  }
});

test('CLI reports lost / changed / new wrong vs the baseline and exits 1', () => {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'csr-'));
  const out = path.join(tmp, 'cand.json');
  const r = run(frames, '--no-sharp', '--flags', '{"variant":"regressed"}', '--baseline', baseline, '--json', out);
  assert.equal(r.code, 1, r.out);
  assert.match(r.out, /lost 1, changed 2, new wrong 2, gained 1/);
  assert.match(r.out, /^LOST a\.png: Alpha Card\[aaa 1\]/m);
  assert.match(r.out, /^CHANGED b\.png: Beta Card\[bbb 2\] via stub -> Zeta Card\[zzz 9\]/m);
  assert.match(r.out, /^NEW-WRONG b\.png/m);
  assert.match(r.out, /^NEW-WRONG d\.png: Delta Card\[ddd 4\] via stub -> Echo Card\[eee 5\]/m);
  assert.match(r.out, /^gained c\.png/m);
  assert.match(r.out, /BASELINE GATE: FAIL/);
  const saved = JSON.parse(fs.readFileSync(out, 'utf8'));
  assert.deepEqual(saved.rows.map(x => [x.frame, x.verdict]), [['a.png', 'serverOnly'], ['b.png', 'wrong'], ['c.png', 'clientOnly'], ['d.png', 'titleConflict']]);
  // --compare re-scores saved runs without replaying.
  const c = spawnSync(process.execPath, [script, '--compare', baseline, out], { encoding: 'utf8' });
  assert.equal(c.status, 1); assert.match(c.stdout, /lost 1, changed 2, new wrong 2, gained 1/);
  fs.rmSync(tmp, { recursive: true, force: true });
});

test('CLI without a baseline fails on any wrong row; a subset run fails the frame-set check', () => {
  assert.equal(run(frames, '--no-sharp').code, 0);
  const wrong = run(frames, '--no-sharp', '--flags', '{"variant":"regressed"}');
  assert.equal(wrong.code, 1, wrong.out);
  assert.match(wrong.out, /^WRONG b\.png Zeta Card\[zzz 9\] via stub server: Beta Card\[bbb 2\]/m);
  const sub = run(frames, '--no-sharp', '--limit', '2', '--baseline', baseline);
  assert.equal(sub.code, 1, sub.out);
  assert.match(sub.out, /2 only in baseline/);
});
