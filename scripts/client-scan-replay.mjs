// Offline client-scan replay: run saved camera frames through the on-device
// card reader under Node and score it (issue #187; replaces the Node-backend
// era backend/scripts/client-scan-replay.mjs removed in PR #170).
//
// It runs shared/clientScan/pipeline.mjs, the exact module the scan worker
// (frontend/src/utils/clientScanWorker.js) imports, with onnxruntime-node (or
// onnxruntime-web's wasm build) standing in for the browser runtime, and
// scores each frame against the cardscan sidecar's saved answer
// (CARDSCAN_DEBUG_DIR writes <stamp>.jpg + <stamp>.json). Frames without a
// .json (e.g. server/crates/scrybox-server/tests/fixtures/scan_engine) are
// replayed, counted (clientOnly/bothMiss, timings) and diffed against a
// baseline too, but cannot be scored wrong.
//
//   node scripts/client-scan-replay.mjs <assets dir> <frames dir>... [options]
//   node scripts/client-scan-replay.mjs --compare <baseline.json> <candidate.json>
//
// Options:
//   --json out.json        write { summary, rows } (use as a later --baseline)
//   --baseline base.json   per-frame diff; exit 1 on any lost / changed / new
//                          wrong frame (or a frame set that differs)
//   --cornelius <file>     corner model (default <assets>/cornelius.onnx, then
//                          $CV_MODEL_DIR/cornelius.onnx)
//   --ort node|web         runtime (default: node if installed, else web)
//   --threads N            intra-op threads (default 1)
//   --limit N --every N --match <regex>   pick frames (sorted by name)
//   --flags '{"retroFirst":true}'          extra createReader env, as the
//                          worker's FLAGS (fastSettle, titleGate, retroFirst...)
//   --two-phase            probe() then read(quad), as the browser worker does
//   --stream               keep cross-frame evidence (identity cache cleared)
//   --auto                 requireStill + distinct frame ids (Auto mode)
//   --guess                printing guess on, last 3 client adds as context
//   --modules <dir>        extra node_modules to resolve onnxruntime-node /
//                          sharp from (frontend/node_modules is always tried)
//   --no-sharp             force the built-in PNG decoder (PNG frames only)
//   --reader-module <file> test hook: module exporting createReplayReader()
//                          used instead of loading ORT/assets
//
// Without --baseline the exit code is 1 on any wrong / title-conflict row.
// <assets dir> holds manifest.json + the files it names (cardscan
// tools/build_client_index.py; live copy in bindarr:/app/database/models/client-scan).
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';
import { createRequire } from 'node:module';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createReader, CORN_SIZE } from '../shared/clientScan/pipeline.mjs';
import { buildCharset, loadIndex } from '../shared/clientScan/text.mjs';
import { decodeFrame } from './client-scan-replay/image.mjs';
import { FRAME_EXT, serverAnswer, verdict, summarize, diffRuns, formatDiff, validateRun } from './client-scan-replay/score.mjs';

const here = path.dirname(fileURLToPath(import.meta.url));
// Dependencies: --modules <dir> first (e.g. a node_modules holding
// onnxruntime-node + a working sharp), then frontend/node_modules.

const VALUE_OPTS = new Set(['--modules', '--json', '--baseline', '--cornelius', '--ort', '--threads', '--limit', '--every', '--match', '--flags', '--reader-module', '--compare']);
const BOOL_OPTS = new Set(['--two-phase', '--stream', '--auto', '--guess', '--no-sharp']);
const args = process.argv.slice(2);
const die = (msg) => { console.error(msg); process.exit(2); };
// A value option must have a value: a trailing `--baseline` must not turn the
// gate off silently.
const opt = (k, d) => {
  const i = args.indexOf(k);
  if (i < 0) return d;
  const v = args[i + 1];
  if (v === undefined || v === '' || (v.startsWith('--') && !/^--?\d/.test(v))) die(`${k} needs a value`);
  return v;
};
// Strict parsing: an unknown or `--opt=value` spelling must not be ignored
// (a silently dropped --baseline would turn the gate off).
for (const [i, a] of args.entries()) {
  if (!a.startsWith('--') || VALUE_OPTS.has(args[i - 1])) continue;
  if (!VALUE_OPTS.has(a) && !BOOL_OPTS.has(a)) die(`unknown option ${a} (use "--opt value", not "--opt=value")`);
  if (args.indexOf(a) !== i) die(`${a} given twice`);
  if (VALUE_OPTS.has(a)) opt(a);
}
const flag = (k) => args.includes(k);
const positional = args.filter((a, i) => !a.startsWith('--') && !VALUE_OPTS.has(args[i - 1]));
const readJson = (f) => JSON.parse(fs.readFileSync(f, 'utf8'));
// Anything unexpected (asset read, ORT session, decoder bug) is a load/usage
// error: exit 2, never a pass or an ordinary gate failure.
const crash = (e) => { console.error(e?.stack || String(e)); process.exit(2); };
process.on('uncaughtException', crash);
process.on('unhandledRejection', crash);
function readRun(f) {
  let run;
  try { run = readJson(f); } catch (e) { die(`cannot read run ${f}: ${e.message}`); }
  try { validateRun(run); } catch (e) { die(`${f}: ${e.message}`); }
  return run;
}

// --json must not overwrite the baseline, also through a symlink or hard link.
const sameFile = (a, b) => {
  if (path.resolve(a) === path.resolve(b)) return true;
  try { const x = fs.statSync(a), y = fs.statSync(b); return x.dev === y.dev && x.ino === y.ino; } catch { return false; }
};
if (opt('--json') && opt('--baseline') && sameFile(opt('--json'), opt('--baseline'))) die('--json must not overwrite the --baseline file');
if (flag('--compare')) {
  const [base, cand] = [opt('--compare'), positional[0]];
  if (!base || !cand || positional.length !== 1 || args.length !== 3) die('usage: client-scan-replay.mjs --compare <baseline.json> <candidate.json> (exactly two runs, no other options)');
  const d = diffRuns(readRun(base), readRun(cand));
  console.log(formatDiff(d));
  process.exit(d.pass ? 0 : 1);
}

const readerModule = opt('--reader-module');
const [assets, ...frameDirs] = readerModule ? [null, ...positional] : positional;
if ((!readerModule && !assets) || !frameDirs.length) die('usage: client-scan-replay.mjs <assets dir> <frames dir>... [--json out] [--baseline base.json] (see header)');
const intOpt = (k, d, min) => {
  const v = opt(k);
  if (v === undefined) return d;
  if (!/^\d+$/.test(v) || !Number.isSafeInteger(Number(v)) || Number(v) < min) die(`${k} needs an integer >= ${min}, got ${v}`);
  return Number(v);
};
const limit = intOpt('--limit', 0, 0) || Infinity;   // 0 = unlimited, as before
const every = intOpt('--every', 1, 1);
const threadsOpt = intOpt('--threads', 1, 1);
const match = opt('--match') ? new RegExp(opt('--match')) : null;
const flags = opt('--flags') ? JSON.parse(opt('--flags')) : {};
const baseline = opt('--baseline') ? readRun(opt('--baseline')) : null;
const requirers = [opt('--modules') && createRequire(path.join(path.resolve(opt('--modules')), 'x.js')), createRequire(path.join(here, '..', 'frontend', 'package.json'))].filter(Boolean);
function optionalRequire(name) {
  for (const req of requirers) { try { return req(name); } catch { /* not installed / native build missing */ } }
  return null;
}
// sharp decodes any format with Lanczos resizing; without it only PNG frames
// replay (built-in decoder + the pipeline's resizeLanczos3).
const sharp = flag('--no-sharp') ? null : optionalRequire('sharp');

async function loadReader() {
  if (readerModule) {
    const mod = await import(pathToFileURL(path.resolve(readerModule)).href);
    return { reader: await mod.createReplayReader({ flags }), info: { readerModule: path.basename(readerModule) } };
  }
  const want = opt('--ort');
  let ort, kind;
  for (const k of want ? [want] : ['node', 'web']) {
    ort = optionalRequire(`onnxruntime-${k}`);
    if (ort) { kind = k; break; }
  }
  if (!ort) die(`cannot load onnxruntime-${want || 'node or onnxruntime-web'} (try --modules <node_modules dir>)`);
  const threads = threadsOpt;
  if (kind === 'web') ort.env.wasm.numThreads = threads;
  const sessOpts = kind === 'node'
    ? { executionProviders: ['cpu'], intraOpNumThreads: threads, interOpNumThreads: 1, graphOptimizationLevel: 'all' }
    : { executionProviders: ['wasm'], graphOptimizationLevel: 'all' };
  const manifest = readJson(path.join(assets, 'manifest.json'));
  if (opt('--cornelius') && !fs.existsSync(opt('--cornelius'))) die(`--cornelius ${opt('--cornelius')} not found`);
  const cornPath = [opt('--cornelius'), path.join(assets, 'cornelius.onnx'), process.env.CV_MODEL_DIR && path.join(process.env.CV_MODEL_DIR, 'cornelius.onnx')]
    .find(p => p && fs.existsSync(p));
  if (!cornPath) die('cornelius.onnx not found: pass --cornelius, put it in <assets>, or set CV_MODEL_DIR');
  const t0 = Date.now();
  const index = loadIndex(JSON.parse(zlib.gunzipSync(fs.readFileSync(path.join(assets, manifest.index))).toString('utf8')));
  const chars = buildCharset(fs.readFileSync(path.join(assets, manifest.dict), 'utf8'));
  const session = (f) => ort.InferenceSession.create(kind === 'node' ? f : fs.readFileSync(f), sessOpts);
  const [rec, cornelius] = await Promise.all([session(path.join(assets, manifest.rec)), session(cornPath)]);
  console.log(`loaded onnxruntime-${kind} in ${Date.now() - t0} ms; ${index.names.length} names, ${index.printings.length} printings`);
  // Same reader config as clientScanWorker.js: retroFirst defaults on at >= 4 threads.
  // The effective config is recorded in the run JSON so an ablation can be
  // reproduced from it (STAGES env overrides flags.footerStages).
  const config = { ...flags, retroFirst: flags.retroFirst ?? threads >= 4, footerStages: process.env.STAGES ? JSON.parse(process.env.STAGES) : flags.footerStages };
  const reader = createReader({ ort, cornelius, rec, chars, index, ...config });
  return { reader, info: { ort: kind, threads, flags: config, index: manifest.index, rec: manifest.rec, cornelius: path.basename(cornPath) } };
}

function listFrames() {
  const all = [];
  const tags = frameDirs.map(d => path.basename(path.resolve(d)));
  if (new Set(tags).size !== tags.length) die(`frame dirs must have distinct basenames (frame keys are <dir name>/<file>): ${tags.join(', ')}`);
  for (const dir of frameDirs) {
    const tag = frameDirs.length > 1 ? `${path.basename(path.resolve(dir))}/` : '';
    for (const f of fs.readdirSync(dir).filter(f => FRAME_EXT.test(f)).sort()) all.push({ key: tag + f, file: path.join(dir, f) });
  }
  return all.filter(f => !match || match.test(f.key)).filter((_, i) => i % every === 0).slice(0, limit);
}

const { reader, info } = await loadReader();
const rows = [];
const recent = [];   // --guess: sets of the last adds, newest first
let lastAdded = null, frameNo = 0;
const skipped = [], decoders = new Set();
for (const { key, file } of listFrames()) {
  const jsonPath = file.replace(FRAME_EXT, '.json');
  let srv = null;
  // An absent sidecar json means an unlabelled frame; an unreadable one is
  // an error (scoring it as unlabelled would turn a wrong into clientOnly).
  // lstat, not existsSync: a dangling symlink is an entry whose read fails.
  if (fs.lstatSync(jsonPath, { throwIfNoEntry: false })) {
    try { srv = serverAnswer(readJson(jsonPath)); } catch (e) { die(`bad server json ${jsonPath}: ${e.message}`); }
  }
  let frame, small, decoder;
  try { ({ frame, small, decoder } = await decodeFrame(file, CORN_SIZE, sharp)); }
  catch (e) {
    // Setup and filesystem errors (ENOENT, EACCES...) are not bad frames.
    if (e.code === 'NO_DECODER' || e.syscall) die(`${key}: ${e.message}`);
    console.error(`\nskip ${key}: ${e.message}`); skipped.push({ frame: key, error: e.message }); continue;   // truncated debug jpg
  }
  // Every frame is a cold read by default: the saved stream has gaps, and the
  // identity cache would turn later frames into free hits. --stream keeps
  // cross-frame evidence (consecutive frames of one card) but still clears the
  // identity cache so every frame is a real read.
  if (flag('--stream')) reader.resetCache(); else reader.reset();
  frameNo++;
  decoders.add(decoder);
  const readOpts = {
    smallChannels: 3,
    ...(flag('--auto') ? { requireStill: true, frameId: frameNo } : {}),
    ...(flag('--guess') ? { guess: { sets: recent.slice(0, 3) } } : {}),
  };
  const before = reader.stats.recCalls;
  const t0 = performance.now();
  let out;
  if (flag('--two-phase')) {
    const quad = await reader.probe(new Uint8ClampedArray(small), 3, frame.width, frame.height);
    out = quad ? await reader.read(frame, null, { ...readOpts, quad })
      : { candidates: [], results: [], timings: {} };
  } else {
    out = await reader.read(frame, small, readOpts);
  }
  const ms = performance.now() - t0;
  const r = out.results[0];
  const cand = out.candidates[0];
  // Context advances on simulated ADDS only (a new title; the tray de-dupes a
  // card that stays in view), as FastScanner's recentSets sees it. A later
  // proof of the same card corrects that add's set (the tray row).
  if (r?.ok && r.set && r.title !== lastAdded) { recent.unshift(r.set); lastAdded = r.title; }
  else if (r?.ok && r.set && !r.guess && r.title === lastAdded) recent[0] = r.set;
  const row = {
    frame: key, ms: Math.round(ms), recCalls: reader.stats.recCalls - before,
    status: cand ? cand.status : 'no card', sharp: cand?.sharpness, stage: r?.footer_stage, err: r?.error, ok: !!r?.ok, id: r?.scryfallId || null,
    title: r?.title || null, title_raw: r?.title_raw, box: cand?.box, footer: r?.footer_ocr, guess: r?.guess,
    got: r?.ok ? `${r.title}[${r.set} ${r.num}] via ${r.via}` : (r ? `${r.error}${r.title ? ` (${r.title})` : ''}` : ''),
    server: srv, timings: out.timings,
  };
  row.verdict = verdict(row);
  rows.push(row);
  process.stdout.write(row.verdict === 'wrong' || row.verdict === 'titleConflict' ? 'W' : row.ok ? '+' : '.');
}
process.stdout.write('\n');
if (!rows.length) die(`no frames replayed (${skipped.length} skipped): check the frame dirs and --match/--limit`);

const summary = summarize(rows);
info.decoder = [...decoders].join('+');
console.log(JSON.stringify({ ...summary, run: info }, null, 1));
for (const r of rows.filter(x => x.verdict === 'wrong' || x.verdict === 'titleConflict' || x.verdict === 'guessDiff')) {
  console.log(r.verdict === 'guessDiff' ? 'GUESS' : 'WRONG', r.frame, r.got, 'server:', r.server?.label || r.server?.titles.join('; '));
}
for (const r of rows.filter(x => x.verdict === 'serverOnly').slice(0, 25)) console.log('miss', r.frame, r.status, r.got, 'server:', r.server.label);
const byCard = {};
for (const r of rows.filter(x => x.ok)) { const k = r.got.replace(/ via .*/, ''); byCard[k] = (byCard[k] || 0) + 1; }
console.log('client printings:', JSON.stringify(byCard));
if (skipped.length) console.log(`skipped ${skipped.length} undecodable frame(s)`);
const result = { summary, run: info, args: process.argv.slice(2), skipped, rows };
if (opt('--json')) fs.writeFileSync(opt('--json'), JSON.stringify(result, null, 1));

let failed = summary.wrong + summary.titleConflict > 0;
if (baseline) {
  const d = diffRuns(baseline, result);
  console.log(formatDiff(d));
  // vs a baseline only regressions fail: pre-existing wrong rows are known.
  failed = !d.pass;
}
process.exitCode = failed ? 1 : 0;
