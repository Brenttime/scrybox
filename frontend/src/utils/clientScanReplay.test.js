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
import { verdict, diffRuns, serverAnswer, summarize, validateRun } from '../../../scripts/client-scan-replay/score.mjs';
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
const tmpDir = () => fs.mkdtempSync(path.join(os.tmpdir(), 'csr-'));
function runJson(...args) {
  const dir = tmpDir(), out = path.join(dir, 'run.json');
  const r = run(...args, '--json', out);
  const json = fs.existsSync(out) ? JSON.parse(fs.readFileSync(out, 'utf8')) : null;
  fs.rmSync(dir, { recursive: true, force: true });
  return { ...r, json };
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
  assert.deepEqual(serverAnswer({ results: [] }), { cards: 0, ids: [], label: '', titles: [] });
  assert.deepEqual(serverAnswer({ results: [{ ok: false, error: 'x' }] }).ids, []);
  for (const bad of [null, [], { results: {} }, { results: [null] }, { results: [[]] }, { results: [{ ok: true, card: {} }] }, { results: [{ ok: true }] }, { candidates: 3 }]) assert.throws(() => serverAnswer(bad), /server json/);
});

test('diffRuns: lost / changed / new wrong / gained / fixed and frame-set mismatch', () => {
  // Server truth per frame; verdicts are recomputed from it.
  const truth = { a: srv(['A']), b: srv(['B']), c: null, d: srv(['A']), e: srv(['E']), f: srv(['F']) };
  const row = (frame, ok, id) => ({ frame, ok, id, title: id, got: id || 'miss', server: truth[frame] });
  const base = { rows: [row('a', true, 'A'), row('b', true, 'B'), row('c', false, null), row('d', true, 'D'), row('e', true, 'E')] };
  const cand = { rows: [row('a', false, null), row('b', true, 'Z'), row('c', true, 'C'), row('d', true, 'A'), row('f', true, 'F')] };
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
  assert.equal(diffRuns({ rows: [row('c', false, null)] }, { rows: [row('c', true, 'C')] }).pass, true);
  // A wrong row that stays the same wrong printing (pre-existing) passes; a
  // different wrong printing fails as CHANGED.
  assert.equal(diffRuns({ rows: [row('b', true, 'W')] }, { rows: [row('b', true, 'W')] }).pass, true);
  const w2 = diffRuns({ rows: [row('b', true, 'W')] }, { rows: [row('b', true, 'X')] });
  assert.equal(w2.pass, false); assert.deepEqual(w2.changed.map(i => i.frame), ['b']); assert.equal(w2.newWrong.length, 0);
  // Saved labels are ignored: a stale 'agree' on a wrong row still counts.
  const stale = diffRuns({ rows: [row('b', true, 'B')] }, { rows: [{ ...row('b', true, 'B'), id: 'Z', verdict: 'agree' }] });
  assert.deepEqual(stale.newWrong.map(i => i.frame), ['b']);
});

test('diffRuns: empty, duplicate keys and skipped-frame changes never pass', () => {
  const row = (frame) => ({ frame, ok: false, id: null, server: null });
  assert.equal(diffRuns({ rows: [] }, { rows: [] }).pass, false);
  assert.throws(() => diffRuns({ rows: [row('a'), row('a')] }, { rows: [row('a')] }), /duplicate frame key a/);
  assert.throws(() => validateRun({ name: 'x' }), /no rows array/);
  // A bare frame list is not a run: scoring fields must be present.
  assert.throws(() => validateRun({ rows: [{ frame: 'a.png' }] }), /ok is not a boolean/);
  assert.throws(() => validateRun({ rows: [{ frame: 'a', ok: true, id: '', server: null }] }), /without a printing id/);
  assert.throws(() => validateRun({ rows: [{ frame: 'a', ok: false, id: null }] }), /server is neither/);
  assert.throws(() => validateRun({ rows: [{ frame: 'a', ok: false, id: null, server: { ids: 'x', titles: [] } }] }), /server is neither/);
  assert.throws(() => validateRun({ rows: [row('a')], skipped: [{ frame: 'a' }] }), /duplicate/);
  // Replayed in the baseline, skipped (undecodable) now: fails.
  const d = diffRuns({ rows: [row('a'), row('b')] }, { rows: [row('a')], skipped: [{ frame: 'b', error: 'x' }] });
  assert.equal(d.pass, false); assert.deepEqual(d.skipChanged, ['b']);
  // Skipped in both: fine. Newly undecodable extra frame: fails.
  assert.equal(diffRuns({ rows: [row('a')], skipped: [{ frame: 'b' }] }, { rows: [row('a')], skipped: [{ frame: 'b' }] }).pass, true);
  assert.deepEqual(diffRuns({ rows: [row('a')] }, { rows: [row('a')], skipped: [{ frame: 'z' }] }).onlyCandidate, ['z']);
  // A lost sidecar must not turn a new wrong printing into an unlabelled gain.
  const lostSidecar = diffRuns({ rows: [{ frame: 'a', ok: false, id: null, server: srv(['A'], ['T']) }] }, { rows: [{ frame: 'a', ok: true, id: 'B', title: 'U', server: null }] });
  assert.equal(lostSidecar.pass, false); assert.deepEqual(lostSidecar.evidenceChanged, ['a']);
  // Edited evidence fails too; the same evidence in another order does not.
  assert.equal(diffRuns({ rows: [{ ...row('a'), server: srv(['A']) }] }, { rows: [{ ...row('a'), server: srv(['B']) }] }).pass, false);
  assert.equal(diffRuns({ rows: [{ ...row('a'), server: srv(['A', 'B'], ['X', 'y']) }] }, { rows: [{ ...row('a'), server: srv(['B', 'A'], ['Y', 'x']) }] }).pass, true);
});

test('summarize counts verdicts', () => {
  const s = summarize([{ ok: true, id: 'a', server: srv(['a']), status: 'ready', ms: 5, recCalls: 2, timings: {} }, { ok: false, server: null, status: 'no card', ms: 1, recCalls: 0 }]);
  assert.equal(s.agree, 1); assert.equal(s.bothMiss, 1);
  // Old-script parity: a title conflict is also a clientOnly answer.
  const t = summarize([{ ok: true, id: 'b', title: 'Y', server: srv([], ['X']), status: 'ready', ms: 1, recCalls: 1, timings: {} }]);
  assert.equal(t.titleConflict, 1); assert.equal(t.clientOnly, 1); assert.equal(s.recCallsPerMatch, 2); assert.deepEqual(s.gated, { ready: 1, 'no card': 1 });
});

// Encode an RGB(A) image as PNG using every row filter type (0-4), so the
// decoder's unfiltering is checked against known pixels.
function encodePng(w, h, ch, px) {
  const colorType = { 1: 0, 2: 4, 3: 2, 4: 6 }[ch];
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
  const ih = Buffer.alloc(13); ih.writeUInt32BE(w, 0); ih.writeUInt32BE(h, 4); ih[8] = 8; ih[9] = colorType;
  return Buffer.concat([Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]), chunk('IHDR', ih), chunk('IDAT', zlib.deflateSync(raw)), chunk('IEND', Buffer.alloc(0))]);
}

test('decodePng undoes all five row filters (gray, gray+alpha, RGB, RGBA)', () => {
  for (const ch of [1, 2, 3, 4]) {
    const w = 7, h = 10, px = Uint8Array.from({ length: w * h * ch }, (_, i) => (i * 37 + (i >> 3) * 11) & 255);
    const img = decodePng(encodePng(w, h, ch, px));
    assert.equal(img.width, w); assert.equal(img.height, h);
    for (let i = 0; i < w * h; i++) {
      for (let k = 0; k < 3; k++) assert.equal(img.data[i * 4 + k], px[i * ch + (ch <= 2 ? 0 : k)]);
      assert.equal(img.data[i * 4 + 3], ch === 4 || ch === 2 ? px[i * ch + ch - 1] : 255);
    }
  }
  assert.throws(() => decodePng(Buffer.from('nope')), /not a PNG/);
  const good = encodePng(2, 2, 3, new Uint8Array(12));
  assert.throws(() => decodePng(good.subarray(0, good.length - 12)), /no IEND/);
  assert.throws(() => decodePng(good.subarray(0, good.length - 4)), /truncated PNG/);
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
    assert.match(r.out, /5 frames compared; lost 0, changed 0, new wrong 0, gained 0/);
    assert.match(r.out, /BASELINE GATE: PASS/);
  }
});

test('CLI reports lost / changed / new wrong vs the baseline and exits 1', () => {
  const tmp = tmpDir();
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
  assert.deepEqual(saved.rows.map(x => [x.frame, x.verdict]), [['a.png', 'serverOnly'], ['b.png', 'wrong'], ['c.png', 'clientOnly'], ['d.png', 'titleConflict'], ['e.png', 'bothMiss']]);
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
  assert.match(sub.out, /3 only in baseline/);
});

test('CLI drives the reader API per mode (reset, requireStill, frame ids, probe -> read(quad), guess context)', () => {
  const trace = (...a) => { const r = runJson(frames, '--no-sharp', ...a); assert.equal(r.code, 0, r.out); return r.json.rows.map(x => [x.frame, x.status, x.timings.stub]); };
  const cold = trace();
  assert.ok(cold.every(([, , s]) => s.reset === 'reset' && !s.quad && !s.requireStill && s.frameId === null && s.guessSets === null));
  const auto = trace('--stream', '--auto');
  assert.deepEqual(auto.map(([, , s]) => [s.reset, s.requireStill, s.frameId]), [1, 2, 3, 4, 5].map(i => ['resetCache', true, i]));
  // Two-phase: e.png has no quad, so read() is never called (the stub throws
  // if it is) and the row is 'no card' without reader timings.
  const two = trace('--two-phase');
  assert.deepEqual(two.map(([f, st, s]) => [f, st, s?.quad ?? null]), [['a.png', 'ready', true], ['b.png', 'ready', true], ['c.png', 'ready', true], ['d.png', 'ready', true], ['e.png', 'no card', null]]);
  // Guess context: sets of the previous adds, newest first.
  const guess = trace('--guess');
  assert.deepEqual(guess.map(([, , s]) => s.guessSets), [[], ['aaa'], ['bbb', 'aaa'], ['bbb', 'aaa'], ['ddd', 'bbb', 'aaa']]);
});

test('decodeFrame with sharp: a missing file keeps its fs error, a sharp error stays skippable', async () => {
  // Stub sharp that only sees buffers: if decodeFrame handed it a path, a
  // missing file would surface as sharp's code-less "Input file is missing".
  const calls = [];
  const fakeSharp = (input) => {
    calls.push(input);
    if (!Buffer.isBuffer(input)) throw new Error('Input file is missing');
    throw new Error('VipsJpeg: Premature end of input file');
  };
  const tmp = tmpDir();
  try {
    await assert.rejects(decodeFrame(path.join(tmp, 'gone.jpg'), 8, fakeSharp), e => e.code === 'ENOENT' && !!e.syscall);
    assert.equal(calls.length, 0, 'fs read must fail before sharp is called');
    const damaged = path.join(tmp, 'damaged.jpg'); fs.writeFileSync(damaged, Buffer.from([0xff, 0xd8, 0xff]));
    await assert.rejects(decodeFrame(damaged, 8, fakeSharp), e => /Premature end/.test(e.message) && !e.syscall && !e.code);
    assert.ok(Buffer.isBuffer(calls[0]), 'sharp receives the file bytes');
  } finally { fs.rmSync(tmp, { recursive: true, force: true }); }
});

test('CLI setup errors exit 2 instead of passing', () => {
  const tmp = tmpDir();
  try {
    // No decoder for a JPEG corpus: setup error, not a skipped frame.
    const jpgDir = path.join(tmp, 'jpg'); fs.mkdirSync(jpgDir);
    fs.writeFileSync(path.join(jpgDir, 'x.jpg'), 'not really');
    const nod = run(jpgDir, '--no-sharp');
    assert.equal(nod.code, 2, nod.out); assert.match(nod.out, /need sharp/);
    // A frame that cannot be read (dangling symlink -> ENOENT) is an I/O
    // error, not a skipped frame, even when other frames replay.
    const io = path.join(tmp, 'io'); fs.mkdirSync(io);
    fs.copyFileSync(path.join(frames, 'a.png'), path.join(io, 'a.png'));
    fs.symlinkSync(path.join(tmp, 'missing.png'), path.join(io, 'b.png'));
    const ioRun = run(io, '--no-sharp');
    assert.equal(ioRun.code, 2, ioRun.out); assert.match(ioRun.out, /ENOENT/);
    // Only undecodable PNGs: nothing replayed.
    const bad = path.join(tmp, 'bad'); fs.mkdirSync(bad);
    fs.writeFileSync(path.join(bad, 'x.png'), 'garbage');
    const none = run(bad, '--no-sharp');
    assert.equal(none.code, 2, none.out); assert.match(none.out, /no frames replayed/);
    // A malformed sidecar json is not an unlabelled frame.
    const mal = path.join(tmp, 'mal'); fs.mkdirSync(mal);
    fs.copyFileSync(path.join(frames, 'a.png'), path.join(mal, 'a.png'));
    fs.writeFileSync(path.join(mal, 'a.json'), '{"results": [');
    const m = run(mal, '--no-sharp');
    assert.equal(m.code, 2, m.out); assert.match(m.out, /bad server json/);
    // A dangling sidecar symlink is an unreadable label, not an unlabelled
    // frame; a genuinely absent sidecar stays a valid unlabelled frame.
    const dang = path.join(tmp, 'dang'); fs.mkdirSync(dang);
    fs.copyFileSync(path.join(frames, 'a.png'), path.join(dang, 'a.png'));
    fs.symlinkSync(path.join(tmp, 'missing.json'), path.join(dang, 'a.json'));
    const dr = run(dang, '--no-sharp');
    assert.equal(dr.code, 2, dr.out); assert.match(dr.out, /bad server json .*ENOENT/);
    fs.rmSync(path.join(dang, 'a.json'));
    const ar = run(dang, '--no-sharp');
    assert.equal(ar.code, 0, ar.out);
    // A trailing gate option without a value.
    const t = run(frames, '--no-sharp', '--baseline');
    assert.equal(t.code, 2, t.out); assert.match(t.out, /--baseline needs a value/);
    // Spellings that would silently drop the gate or the frame selection.
    for (const extra of [['--every', 'typo'], ['--every', '0'], ['--every', '-1'], ['--threads', '1.5'], ['--every', '9'.repeat(310)], [`--baseline=${baseline}`], ['--baseline', ''], ['--baseline-file', baseline], ['--two-phase', '--two-phase']]) {
      const r = run(frames, '--no-sharp', '--limit', '1', ...extra);
      assert.equal(r.code, 2, `${extra.join(' ')}: ${r.out}`);
    }
    // --json must not overwrite the baseline it is gated against (same path,
    // symlink or hard link).
    const same = path.join(tmp, 'base.json'); fs.copyFileSync(baseline, same);
    fs.symlinkSync(same, path.join(tmp, 'sym.json')); fs.linkSync(same, path.join(tmp, 'hard.json'));
    for (const out of [same, path.join(tmp, 'sym.json'), path.join(tmp, 'hard.json')]) {
      const ow = run(frames, '--no-sharp', '--baseline', same, '--json', out);
      assert.equal(ow.code, 2, ow.out); assert.match(ow.out, /must not overwrite/);
    }
    assert.equal(fs.readFileSync(same, 'utf8'), fs.readFileSync(baseline, 'utf8'));
    // --compare takes exactly two runs and nothing else.
    for (const extra of [[baseline, baseline, '/does/not/exist'], [baseline, baseline, '--two-phase']]) {
      const r = spawnSync(process.execPath, [script, '--compare', ...extra], { encoding: 'utf8' });
      assert.equal(r.status, 2, r.stdout + r.stderr);
    }
    // A sidecar json of the wrong shape is an error, not an unlabelled frame.
    for (const body of ['[]', '{"results":{}}']) {
      fs.writeFileSync(path.join(mal, 'a.json'), body);
      const r = run(mal, '--no-sharp');
      assert.equal(r.code, 2, `${body}: ${r.out}`); assert.match(r.out, /bad server json/);
    }
    // Two frame dirs with the same basename would collide on frame keys.
    const d1 = path.join(tmp, 'p', 'frames'), d2 = path.join(tmp, 'q', 'frames');
    fs.mkdirSync(d1, { recursive: true }); fs.mkdirSync(d2, { recursive: true });
    const dup = run(d1, d2, '--no-sharp');
    assert.equal(dup.code, 2, dup.out); assert.match(dup.out, /distinct basenames/);
    // --compare on something that is not a run.
    const c = spawnSync(process.execPath, [script, '--compare', path.join(root, 'package.json'), path.join(root, 'package.json')], { encoding: 'utf8' });
    assert.equal(c.status, 2, c.stdout + c.stderr); assert.match(c.stderr, /not a replay run/);
  } finally { fs.rmSync(tmp, { recursive: true, force: true }); }
});

test('CLI with two frame dirs keys frames as <dir>/<file>', () => {
  const tmp = tmpDir();
  try {
    const d2 = path.join(tmp, 'more'); fs.mkdirSync(d2);
    fs.copyFileSync(path.join(frames, 'a.png'), path.join(d2, 'a.png'));
    const r = runJson(frames, d2, '--no-sharp');
    assert.equal(r.code, 0, r.out);
    assert.deepEqual(r.json.rows.map(x => x.frame), ['frames/a.png', 'frames/b.png', 'frames/c.png', 'frames/d.png', 'frames/e.png', 'more/a.png']);
  } finally { fs.rmSync(tmp, { recursive: true, force: true }); }
});
