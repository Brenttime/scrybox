// Pure scoring for scripts/client-scan-replay.mjs (no ORT, no sharp), so the
// rules are unit-tested in frontend/src/utils/clientScanReplay.test.js.
//
// Vocabulary (docs/on-device-scan.md, "Validating"):
// - server answer: the cardscan sidecar's saved <stem>.json next to a frame.
// - wrong: the client proved a printing the server did not prove for that
//   frame (a guessed printing of the same title is `guessDiff`, not wrong), or
//   the client's title disagrees with every title the server read.
// - vs a baseline run: lost = baseline proved a printing, candidate did not;
//   changed = both proved, different printing; newWrong = wrong now, not wrong
//   in the baseline; gained = candidate proved a printing the baseline did not.

export const FRAME_EXT = /\.(jpe?g|png)$/i;

export const normTitle = (t) => String(t ?? '').toLowerCase().replace(/[^a-z0-9]+/g, ' ').trim();

export function serverAnswer(j) {
  if (!j || typeof j !== 'object') return null;
  const results = Array.isArray(j.results) ? j.results : [];
  const ok = results.filter(r => r && r.ok && r.card);
  return {
    cards: Array.isArray(j.candidates) ? j.candidates.length : 0,
    ids: ok.map(r => r.card.id).filter(Boolean),
    label: ok.map(r => `${r.card.name}[${r.card.set} ${r.card.num}]`).join('; '),
    // Titles the server read even when it could not prove the printing.
    titles: results.map(r => r?.title || r?.card?.name).filter(Boolean),
  };
}

/** Classify one replay row against its frame's server answer. */
export function verdict(row) {
  const s = row.server;
  if (row.ok && s && s.ids.length) {
    if (s.ids.includes(row.id)) return 'agree';
    if (row.guess && s.titles.some(t => normTitle(t) === normTitle(row.title))) return 'guessDiff';
    return 'wrong';
  }
  if (row.ok) {
    // No server printing: the title must still agree with any title it read.
    if (s?.titles?.length && !s.titles.some(t => normTitle(t) === normTitle(row.title))) return 'titleConflict';
    return 'clientOnly';
  }
  if (s && s.ids.length) return 'serverOnly';
  return 'bothMiss';
}

export const isWrong = (v) => v === 'wrong' || v === 'titleConflict';

const pct = (a, p) => { const s = [...a].sort((x, y) => x - y); return s.length ? s[Math.min(s.length - 1, Math.floor(p * s.length))] : 0; };

export function summarize(rows) {
  const counts = { agree: 0, wrong: 0, titleConflict: 0, guessDiff: 0, clientOnly: 0, serverOnly: 0, bothMiss: 0 };
  for (const r of rows) counts[r.verdict ?? verdict(r)]++;
  const read = rows.filter(r => r.status === 'ready' && !r.timings?.cached);
  const okMs = read.filter(r => r.ok).map(r => r.ms);
  const failMs = read.filter(r => !r.ok).map(r => r.ms);
  const gateMs = rows.filter(r => r.status !== 'ready').map(r => r.ms);
  return {
    frames: rows.length,
    multiCardFrames: rows.filter(r => r.server && r.server.cards > 1).length,
    clientMatched: rows.filter(r => r.ok).length,
    serverMatched: rows.filter(r => r.server?.ids.length).length,
    guessed: rows.filter(r => r.guess).length,
    ...counts,
    gated: rows.reduce((a, r) => { a[r.status] = (a[r.status] || 0) + 1; return a; }, {}),
    ms: {
      matched: { n: okMs.length, p50: pct(okMs, 0.5), p90: pct(okMs, 0.9), max: pct(okMs, 1) },
      failedRead: { n: failMs.length, p50: pct(failMs, 0.5), p90: pct(failMs, 0.9), max: pct(failMs, 1) },
      gatedOrEmpty: { n: gateMs.length, p50: pct(gateMs, 0.5), max: pct(gateMs, 1) },
    },
    recCallsPerMatch: okMs.length ? +(read.filter(r => r.ok).reduce((s, r) => s + r.recCalls, 0) / okMs.length).toFixed(2) : 0,
  };
}

/**
 * Per-frame diff of a candidate run against a baseline run (both are the
 * `--json` output). Frames present in only one run are listed, never scored,
 * so a baseline made on another corpus cannot pass silently.
 */
export function diffRuns(baseline, candidate) {
  const bRows = new Map((baseline?.rows || []).map(r => [r.frame, r]));
  const cRows = new Map((candidate?.rows || []).map(r => [r.frame, r]));
  const out = { compared: 0, lost: [], changed: [], newWrong: [], gained: [], fixedWrong: [], onlyBaseline: [], onlyCandidate: [] };
  for (const [frame, c] of cRows) {
    const b = bRows.get(frame);
    if (!b) { out.onlyCandidate.push(frame); continue; }
    out.compared++;
    const item = { frame, baseline: b.got, candidate: c.got, server: c.server?.label || '' };
    if (b.ok && !c.ok) out.lost.push(item);
    else if (!b.ok && c.ok) out.gained.push(item);
    else if (b.ok && c.ok && b.id !== c.id) out.changed.push(item);
    const bw = isWrong(b.verdict ?? verdict(b)), cw = isWrong(c.verdict ?? verdict(c));
    if (cw && !bw) out.newWrong.push(item);
    else if (bw && !cw) out.fixedWrong.push(item);
  }
  for (const frame of bRows.keys()) if (!cRows.has(frame)) out.onlyBaseline.push(frame);
  out.pass = !out.lost.length && !out.changed.length && !out.newWrong.length && !out.onlyBaseline.length && !out.onlyCandidate.length;
  return out;
}

export function formatDiff(d) {
  const lines = [`baseline diff: ${d.compared} frames compared; lost ${d.lost.length}, changed ${d.changed.length}, new wrong ${d.newWrong.length}, gained ${d.gained.length}, fixed wrong ${d.fixedWrong.length}`];
  if (d.onlyBaseline.length || d.onlyCandidate.length) lines.push(`frame sets differ: ${d.onlyBaseline.length} only in baseline, ${d.onlyCandidate.length} only in candidate (same corpus and --every/--limit/--match?)`);
  for (const [k, tag] of [['lost', 'LOST'], ['changed', 'CHANGED'], ['newWrong', 'NEW-WRONG'], ['gained', 'gained'], ['fixedWrong', 'fixed-wrong']]) {
    for (const i of d[k]) lines.push(`${tag} ${i.frame}: ${i.baseline || '-'} -> ${i.candidate || '-'}${i.server ? `  server: ${i.server}` : ''}`);
  }
  lines.push(d.pass ? 'BASELINE GATE: PASS (0 lost / 0 changed / 0 new wrong)' : 'BASELINE GATE: FAIL');
  return lines.join('\n');
}
