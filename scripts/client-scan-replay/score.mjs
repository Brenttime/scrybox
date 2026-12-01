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

/** Parse a sidecar debug json; throws on a shape it cannot score. */
export function serverAnswer(j) {
  if (!j || typeof j !== 'object' || Array.isArray(j)) throw new Error('server json is not an object');
  if (j.results !== undefined && !Array.isArray(j.results)) throw new Error('server json results is not an array');
  if (j.candidates !== undefined && !Array.isArray(j.candidates)) throw new Error('server json candidates is not an array');
  const results = j.results || [];
  if (results.some(r => !r || typeof r !== 'object' || Array.isArray(r))) throw new Error('server json result is not an object');
  // A successful result must name its printing; error results (ok false) may
  // carry anything.
  if (results.some(r => r.ok && !(r.card && typeof r.card === 'object' && typeof r.card.id === 'string' && r.card.id))) throw new Error('server json ok result without card.id');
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
  for (const r of rows) {
    const v = verdict(r);
    counts[v]++;
    // As the original script: clientOnly counts every client answer the
    // server did not prove, title conflicts included.
    if (v === 'titleConflict') counts.clientOnly++;
  }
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

/** Order-insensitive identity of a frame's server evidence (null = no sidecar). */
export function evidenceKey(s) {
  if (!s) return 'none';
  return JSON.stringify([[...s.ids].sort(), s.titles.map(normTitle).sort()]);
}

/** Throws unless `run` looks like a `--json` replay output. */
export function validateRun(run) {
  if (!run || typeof run !== 'object' || !Array.isArray(run.rows)) throw new Error('not a replay run (no rows array)');
  const keys = [...run.rows.map(r => r?.frame), ...(run.skipped || []).map(r => r?.frame)];
  if (keys.some(k => typeof k !== 'string' || !k)) throw new Error('row without a frame key');
  // The fields scoring reads must be there: a bare frame list is not a run.
  const strs = (a) => Array.isArray(a) && a.every(x => typeof x === 'string');
  for (const r of run.rows) {
    if (typeof r.ok !== 'boolean') throw new Error(`row ${r.frame}: ok is not a boolean`);
    if (r.ok && (typeof r.id !== 'string' || !r.id)) throw new Error(`row ${r.frame}: ok without a printing id`);
    if (r.server !== null && !(r.server && typeof r.server === 'object' && strs(r.server.ids) && strs(r.server.titles))) throw new Error(`row ${r.frame}: server is neither null nor an answer`);
  }
  const dup = keys.find((k, i) => keys.indexOf(k) !== i);
  if (dup) throw new Error(`duplicate frame key ${dup}`);
}

/**
 * Per-frame diff of a candidate run against a baseline run (both are the
 * `--json` output). Verdicts are recomputed from the stored answers, never
 * read from saved labels. Frames present in only one run, or replayed in one
 * and skipped (undecodable) in the other, fail the gate, so a baseline made on
 * another corpus or selection cannot pass silently; so does a diff that
 * compared nothing.
 */
export function diffRuns(baseline, candidate) {
  validateRun(baseline); validateRun(candidate);
  const bRows = new Map(baseline.rows.map(r => [r.frame, r]));
  const cRows = new Map(candidate.rows.map(r => [r.frame, r]));
  const bSkip = new Set((baseline.skipped || []).map(r => r.frame));
  const cSkip = new Set((candidate.skipped || []).map(r => r.frame));
  const out = { compared: 0, lost: [], changed: [], newWrong: [], gained: [], fixedWrong: [], onlyBaseline: [], onlyCandidate: [], skipChanged: [], evidenceChanged: [] };
  for (const [frame, c] of cRows) {
    const b = bRows.get(frame);
    if (!b) { (bSkip.has(frame) ? out.skipChanged : out.onlyCandidate).push(frame); continue; }
    out.compared++;
    // Same corpus means same server evidence: a lost or edited sidecar would
    // otherwise turn a new wrong printing into an unlabelled gain.
    if (evidenceKey(b.server) !== evidenceKey(c.server)) out.evidenceChanged.push(frame);
    const item = { frame, baseline: b.got, candidate: c.got, server: c.server?.label || '' };
    if (b.ok && !c.ok) out.lost.push(item);
    else if (!b.ok && c.ok) out.gained.push(item);
    else if (b.ok && c.ok && b.id !== c.id) out.changed.push(item);
    const bw = isWrong(verdict(b)), cw = isWrong(verdict(c));
    if (cw && !bw) out.newWrong.push(item);
    else if (bw && !cw) out.fixedWrong.push(item);
  }
  for (const frame of bRows.keys()) if (!cRows.has(frame)) (cSkip.has(frame) ? out.skipChanged : out.onlyBaseline).push(frame);
  for (const frame of cSkip) if (!bRows.has(frame) && !bSkip.has(frame)) out.onlyCandidate.push(frame);
  for (const frame of bSkip) if (!cRows.has(frame) && !cSkip.has(frame)) out.onlyBaseline.push(frame);
  out.pass = out.compared > 0 && !out.lost.length && !out.changed.length && !out.newWrong.length
    && !out.onlyBaseline.length && !out.onlyCandidate.length && !out.skipChanged.length && !out.evidenceChanged.length;
  return out;
}

export function formatDiff(d) {
  const lines = [`baseline diff: ${d.compared} frames compared; lost ${d.lost.length}, changed ${d.changed.length}, new wrong ${d.newWrong.length}, gained ${d.gained.length}, fixed wrong ${d.fixedWrong.length}`];
  if (d.onlyBaseline.length || d.onlyCandidate.length) lines.push(`frame sets differ: ${d.onlyBaseline.length} only in baseline, ${d.onlyCandidate.length} only in candidate (same corpus and --every/--limit/--match?)`);
  if (d.evidenceChanged.length) lines.push(`server evidence (sidecar json) differs between the runs: ${d.evidenceChanged.join(', ')}`);
  if (d.skipChanged.length) lines.push(`replayed in one run, skipped (undecodable) in the other: ${d.skipChanged.join(', ')}`);
  if (!d.compared) lines.push('no frames compared');
  for (const [k, tag] of [['lost', 'LOST'], ['changed', 'CHANGED'], ['newWrong', 'NEW-WRONG'], ['gained', 'gained'], ['fixedWrong', 'fixed-wrong']]) {
    for (const i of d[k]) lines.push(`${tag} ${i.frame}: ${i.baseline || '-'} -> ${i.candidate || '-'}${i.server ? `  server: ${i.server}` : ''}`);
  }
  lines.push(d.pass ? 'BASELINE GATE: PASS (0 lost / 0 changed / 0 new wrong)' : 'BASELINE GATE: FAIL');
  return lines.join('\n');
}
