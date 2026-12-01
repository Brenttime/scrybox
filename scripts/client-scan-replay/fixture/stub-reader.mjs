// Test double for scripts/client-scan-replay.mjs --reader-module: answers by
// frame width so the committed fixture frames (a=20 .. d=23 px wide) map to
// fixed results without ORT, models or the card index. `variant` (from
// --flags) picks the answer table; 'regressed' produces one lost, one changed
// + new wrong, one gained and one title conflict against the baseline table.
const card = (title, set, num) => ({ ok: true, title, set, num, scryfallId: `id-${set === 'zzz' ? 'z' : title[0].toLowerCase()}`, via: 'stub' });
const miss = { ok: false, error: 'no confident card title' };

const TABLES = {
  baseline: { 20: card('Alpha Card', 'aaa', '1'), 21: card('Beta Card', 'bbb', '2'), 22: miss, 23: card('Delta Card', 'ddd', '4') },
  regressed: { 20: miss, 21: card('Zeta Card', 'zzz', '9'), 22: card('Gamma Card', 'ggg', '3'), 23: card('Echo Card', 'eee', '5') },
};

export function createReplayReader({ flags = {} } = {}) {
  const table = TABLES[flags.variant || 'baseline'];
  if (!table) throw new Error(`unknown stub variant ${flags.variant}`);
  const stats = { recCalls: 0, recStrips: 0, resets: 0 };
  return {
    stats,
    reset() { stats.resets++; },
    resetCache() {},
    async probe() { return [{ x: 0, y: 0 }, { x: 1, y: 0 }, { x: 1, y: 1 }, { x: 0, y: 1 }]; },
    async read(frame, small, opts = {}) {
      if (small ? small.length !== 384 * 384 * 3 : !opts.quad) throw new Error('stub: 384x384 RGB copy or a probed quad expected');
      stats.recCalls++;
      const r = table[frame.width];
      return { candidates: [{ status: 'ready', box: [0, 0, frame.width, frame.height] }], results: r ? [r] : [], timings: {} };
    },
  };
}
