// Test double for scripts/client-scan-replay.mjs --reader-module: answers by
// frame width so the committed fixture frames (a=20 .. e=24 px wide) map to
// fixed results without ORT, models or the card index. `variant` (from
// --flags) picks the answer table; 'regressed' produces one lost, two changed
// (one wrong printing, one title conflict) and one gained frame against the
// baseline table. Frame e (24 px) has no card: probe() finds no quad, and
// read() for it must never be called in --two-phase mode.
//
// Every read records how the CLI drove the reader in `timings.stub`, so the
// tests can check the mode flags actually reach the pipeline API.
const card = (title, set, num) => ({ ok: true, title, set, num, scryfallId: `id-${set === 'zzz' ? 'z' : title[0].toLowerCase()}`, via: 'stub' });
const miss = { ok: false, error: 'no confident card title' };
const NO_CARD = 24;

const TABLES = {
  baseline: { 20: card('Alpha Card', 'aaa', '1'), 21: card('Beta Card', 'bbb', '2'), 22: miss, 23: card('Delta Card', 'ddd', '4') },
  regressed: { 20: miss, 21: card('Zeta Card', 'zzz', '9'), 22: card('Gamma Card', 'ggg', '3'), 23: card('Echo Card', 'eee', '5') },
};

export function createReplayReader({ flags = {} } = {}) {
  const table = TABLES[flags.variant || 'baseline'];
  if (!table) throw new Error(`unknown stub variant ${flags.variant}`);
  const stats = { recCalls: 0, recStrips: 0 };
  let lastReset = null, probed = null;
  return {
    stats,
    reset() { lastReset = 'reset'; },
    resetCache() { lastReset = 'resetCache'; },
    async probe(small, channels, w, h) {
      if (small.length !== 384 * 384 * channels) throw new Error('stub: probe needs the 384x384 copy');
      probed = w === NO_CARD ? null : [{ x: 1, y: 1 }, { x: w - 1, y: 1 }, { x: w - 1, y: h - 1 }, { x: 1, y: h - 1 }];
      return probed;
    },
    async read(frame, small, opts = {}) {
      if (small ? small.length !== 384 * 384 * 3 : !opts.quad) throw new Error('stub: 384x384 RGB copy or a probed quad expected');
      if (opts.quad && opts.quad !== probed) throw new Error('stub: read(quad) must get the quad probe() returned');
      if (opts.quad && frame.width === NO_CARD) throw new Error('stub: read() called for a frame probe() found empty');
      const stub = { reset: lastReset, quad: !!opts.quad, requireStill: !!opts.requireStill, frameId: opts.frameId ?? null, guessSets: opts.guess?.sets ?? null };
      lastReset = null; probed = null;
      if (frame.width === NO_CARD) return { candidates: [], results: [], timings: { stub } };
      stats.recCalls++;
      const r = table[frame.width];
      return { candidates: [{ status: 'ready', box: [0, 0, frame.width, frame.height] }], results: r ? [r] : [], timings: { stub } };
    },
  };
}
