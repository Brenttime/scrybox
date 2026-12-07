// The in-browser card reader, end to end, for one camera frame:
//
//   cornelius corners -> portrait quad -> edge / blur / stillness gates
//   -> title strips -> recognizer -> fuzzy title -> unique printing?
//   -> staged footer strips (modern 0.90/0.92, retro copyright line,
//      then the lower and upper modern sweeps) -> exactly one printing, or fail.
//
// Environment-free: the caller injects onnxruntime (web in the worker, node in
// the replay harness), both sessions, the charset and the index, so the code
// that is validated offline is byte-for-byte the code that runs on the phone.
//
// Strip geometry, confidence floors and stage order are the cardscan sidecar's
// (_batch_scene_titles, _batch_scene_printings, _retro_footer_pass). One card
// per frame: cornelius predicts a single card. Multi-card scenes are the
// server's job; the caller falls back to it for anything this returns as
// unresolved.
import {
  REC_H, CARD_W, CARD_H, portraitQuad, padQuad, SERVER_PAD, cardToFrame, sampleStrip, artSignature, cosine, titleSharpness, resizeLanczos3,
} from './imaging.mjs';
import {
  ctcDecode, findCardByOcr, normName, uniqueTitlePrinting, titleCompatible, clippedAmbiguous,
  footerNumbers, footerNumbersPadded, footerCodes, resolveFooterGroup, blankCodes, overlapCodes, scopeDigitCodes, isDigitCode, strongNumbers, retroNumberAt, inSetCode, looksLikeCopyright, voteFooterGroup, physicalTwins, normalizeCollector,
} from './text.mjs';
import { readListStamp, STAMP_RECT, stampClearAbsent } from './stamp.mjs';
import { guessPrinting, CONTEXT_PRIMARY } from './guess.mjs';
import { planVariantFooter, confirmVariantFooter, planWordCheck, confirmWordCheck } from './variantFooter.mjs';
import { paperOutline, quadArea, pointInQuad } from './outline.mjs';

export const CORN_SIZE = 384;
const TITLE_PROVEN = new Set(['unique physical printing', 'unique printed title']);
const MEAN = [0.485, 0.456, 0.406];
const STD = [0.229, 0.224, 0.225];
const CORNER_GATE = 0.02;           // cornelius "sharpness" head: below = no card
const EDGE_FRAC = 0.01;             // server: touches frame edge within 1%
// Near-edge admission. A card whose top sits 6-8 px below a 1080-high frame
// edge is fully visible, but the 1% band (10.8 px) vetoed it indefinitely:
// 161 of 788 desktop passes, and the 8.0 s / 5.6 s / 5.2 s worst adds of the
// 63-card session. Inside the band a card is admitted only when the quad is a
// plausible, near-front-facing card (side-length aspect, opposing sides
// alike), it clears a tight margin (0.2%, >= 2 px), and every OCR strip it is
// about to read projects inside the frame (padQuad reaches past the outline,
// and sampleStrip clamps off-frame pixels into repeated edge rows). Such a
// frame gets a fresh read only: no tracked identity or pooled evidence.
const EDGE_TIGHT_FRAC = 0.002;
const NEAR_EDGE_ASPECT = [0.60, 0.85];   // short/long side, a card is 0.716
const NEAR_EDGE_SIDE_RATIO = 0.85;       // min/max of opposing sides
const NEAR_EDGE_MAX_COS = Math.cos(70 * Math.PI / 180);   // corners 70-110 deg
// Near the edge, every strip a stage would read must fit, or the frame is
// unresolved: dropping a strip can drop exactly the competing identity (or
// title) that would have made the answer ambiguous, so a partial stage is
// never allowed to prove anything. A fresh frame further in will be read.
// Laplacian variance of the sampled title band. Replay of 506 saved phone
// frames: every proven card scored >= 2161; below 500 no title was ever read,
// so reading those only burned ~370 ms before failing. Auto waits for a
// sharper frame instead.
const TITLE_SHARP_FLOOR = 500;
// Outer-paper outline (outline.mjs) acceptance: at least 4% of the frame (the
// detector's own floor), and 1.25x the corner model's quad when it replaces
// one (an art-only box is ~0.55 of the paper on Zeta frames).
const OUTLINE_MIN_AREA = 0.04, OUTLINE_GROW = 1.25;
// Outline cost on empty frames (#179): with no corners, the outline costs
// ~56-78 ms on EVERY frame, also on a webcam staring at an empty table. A
// frame that barely differs from the last empty frame the outline was run on
// (a FP_GRID x FP_GRID block-mean fingerprint of the 384 copy; at most
// OUTLINE_STATIC_BLOCKS blocks moved by more than OUTLINE_BLOCK_DIFF levels)
// is that same empty scene: the outline is skipped, at most
// OUTLINE_MAX_SKIPS times in a row, so a card that slips in unnoticed is
// still looked for within OUTLINE_MAX_SKIPS + 1 probes. A card that changes
// the block means (most do: it covers >= 4% of the frame, ~40 blocks) is
// looked for at once; one that leaves them nearly unchanged is found by the
// forced re-run, i.e. delayed, never hidden. Skipping only ever answers 'no
// card' for a frame whose near-identical predecessor already was one.
const FP_GRID = 32, OUTLINE_BLOCK_DIFF = 10, OUTLINE_STATIC_BLOCKS = 8, OUTLINE_MAX_SKIPS = 3;
export function sceneFingerprint(small, ch, size = CORN_SIZE) {
  const fp = new Float32Array(FP_GRID * FP_GRID);
  const cell = size / FP_GRID;
  for (let gy = 0; gy < FP_GRID; gy++) {
    const y0 = Math.floor(gy * cell), y1 = Math.floor((gy + 1) * cell);
    for (let gx = 0; gx < FP_GRID; gx++) {
      const x0 = Math.floor(gx * cell), x1 = Math.floor((gx + 1) * cell);
      let sum = 0, n = 0;
      for (let y = y0; y < y1; y++) {
        for (let x = x0, o = (y * size + x0) * ch; x < x1; x++, o += ch) { sum += small[o] + small[o + 1] + small[o + 2]; n += 3; }
      }
      fp[gy * FP_GRID + gx] = n ? sum / n : 0;
    }
  }
  return fp;
}
export function sameScene(a, b) {
  if (!a || !b || a.length !== b.length) return false;
  let moved = 0;
  for (let i = 0; i < a.length; i++) if (Math.abs(a[i] - b[i]) > OUTLINE_BLOCK_DIFF && ++moved > OUTLINE_STATIC_BLOCKS) return false;
  return true;
}
const STILL_DRIFT = 0.012;          // mean corner move / frame diagonal
// Auto admits a card for OCR only after a short stable WINDOW, not one pair of
// frames: Windows telemetry (23 cards) showed the first frame that passed a
// single-pair check was usually still smeared (title OCR garbage, ~0.5 s
// local + ~0.35 s server wasted per card). STILL_OBS consecutive
// observations, each within STILL_DRIFT of the previous and no more than
// STILL_GAP_MS apart, so a sample taken before a long read cannot vouch for
// the frame after it.
const STILL_OBS = 3;
const STILL_GAP_MS = 400;
// A settle window spans real time, not loop iterations: an observation less
// than STILL_MIN_SEP_MS after the last counted one (a fast desktop loop, or
// the same decoded video frame twice) does not advance it. At the old 60 ms
// loop every pass was >= ~100 ms apart, so this keeps the window measured on
// the 63-card session unchanged when the loop runs faster.
const STILL_MIN_SEP_MS = 90;
// Admission is an ELAPSED window: STILL_OBS observations spanning at least
// STILL_WINDOW_MS of real time, instead of counting only observations
// >= 90 ms apart. The counting rule aliased with the loop cadence: at 65 ms
// passes, every other observation fell short and admission took 260 ms, vs
// 210 ms at 105 ms passes. This removes that observation-spacing aliasing
// (65 ms now admits at 195 ms); admission is still quantised to the loop
// cadence, so it is not monotonic across every cadence, and it is never
// sooner than 2 x 90 ms after the first still observation.
const STILL_WINDOW_MS = (STILL_OBS - 1) * STILL_MIN_SEP_MS;
// Adaptive settle (R2-#1), EXPERIMENTAL, off unless env.fastSettle: a window
// of FAST_SETTLE_MS instead of STILL_WINDOW_MS, but only when every counted
// observation of it was a distinct decoded frame (frameId), drifted at most
// half the normal tolerance, and was well above the blur floor. Anything
// else keeps the conservative window; it can only admit sooner, never later.
// Off by default: still images cannot validate earlier admission (Astra R2:
// needs recorded video with decoded-frame timestamps).
const FAST_SETTLE_MS = 120;
const FAST_SETTLE_DRIFT = STILL_DRIFT / 2;
const FAST_SETTLE_SHARP = 4 * 500;
// Crop-level text contrast gate for the title rescue (R2-#3), EXPERIMENTAL,
// off unless env.titleGate: skip the second title batch when EVERY first
// title crop is nearly flat before autocontrast (max channel range below
// this). Always measured (timings.title_range) for shadow calibration.
const TITLE_MIN_RANGE = 24;
// Do not classify unknown words, low-confidence letters, or even a short name
// fragment as junk. Limit the experiment to blanks, border marks and single
// digits seen in failed reads. Use the recognizer output, not capped title_raw.
const titleNoiseOnly = reads => reads.every(r => /^(?:[0-9一]|[\s_.—–-]*)$/u.test(r.text.trim()));
// Pure: no confident title from batch one AND every batch-one crop is flat.
export function flatTitleCrops(cands, ranges) {
  return !cands.length && ranges.length > 0 && ranges.every(r => Number.isFinite(r) && r < TITLE_MIN_RANGE);
}
const REC_BATCH = 6;                // RapidOCR rec_batch_num
// Margin above stamp.mjs's 'present' thresholds, required for every use of a
// present stamp. Every stamped webcam frame of 2026-10-07 scored >= 0.69 /
// 1.19; the only non-List 'present' in 670 saved frames (a blurred,
// hand-covered quad) scored 0.65 / 0.98.
const STAMP_SOLO = Object.freeze({ ncc: 0.66, contrast: 1.10 });
// Sets whose cards may carry a planeswalker stamp under their OWN collector
// numbers (not '<SET>-<N>'): Mystery Booster playtest cards, The List
// (Unfinity foil), MB2 and Mystery Booster Commander. The footer-free stamp
// exit never fires when a title has a printing here.
const STAMP_OWN_NUMBERING = new Set(['cmb1', 'cmb2', 'ulst', 'mb2', 'mbc']);
// A title line read at least this sure must agree with the matched name.
const TITLE_PROOF_CONF = 0.90;
const TYPE_LINE_START = /^(instant|sorcery|creature|summon|legendary|land|artifact|enchantment|planeswalker|tribal|kindred|battle|basic|snow|world|token)/;
const TITLE_CONF = 0.60, FOOTER_CONF = 0.45, RETRO_CONF = 0.60;
const TITLE_EXACT_CONF = 0.90;
// A same-frame correction, never more than the stillness tolerance: a
// refined quad further than a still card may drift is not the same region.
const REFINE_MAX_MOVE = STILL_DRIFT;
// Near the edge, the server-style padding (3.6% above, 7.9% below the true
// outline) can push a stage's strips past the frame while the card itself is
// fully visible (Roiling Canopy: title strip at y=-1.6; Solarium Sentry:
// footer rows at y=1079-1100 in a 1080 frame), and the whole stage then
// abstained on every frame. Such a stage is re-projected with that side's
// padding shrunk toward the true outline, whole: every strip of the stage is
// read from the same homography, none is dropped. Only near-edge frames that
// would otherwise abstain use it; everywhere else the padding is unchanged
// (removing it globally lost Winter, Team Player's footer).
// Fitting in the frame is not enough: shrinking a side's padding moves every
// strip of the stage in TRUE-card coordinates, and could slide the footer
// rows up off the collector line onto the text box (Astra review R1-B1: a
// synthetic card read unrelated text box digits and proved the wrong
// printing). A re-projection is used only if the stage still covers,
// on the real card (outline = [0,1]), everything the padded stage covered,
// within COVER_TOL (0.6% of the card): at most that sliver of on-card rows
// is lost, otherwise only reads of the mat beyond the outline. Otherwise the stage abstains, as before.
const PAD_SHRINK = [0.75, 0.5, 0.25, 0];
const COVER_TOL = 0.006;
// Padded-card fraction -> true-card fraction along one axis.
const toTrue = (f, lo, hi) => f * (1 + lo + hi) - lo;
function coversStage(rs, pad) {
  const P = SERVER_PAD;
  for (const [a, b, lo, hi] of [[2, 3, 't', 'b'], [0, 1, 'l', 'r']]) {
    // Union of the new strips, on the true card.
    const got = rs.map(r => [toTrue(r[a], pad[lo], pad[hi]), toTrue(r[b], pad[lo], pad[hi])]).sort((x, y) => x[0] - y[0]);
    const union = [];
    for (const [x0, x1] of got) {
      const last = union[union.length - 1];
      if (last && x0 <= last[1] + COVER_TOL) last[1] = Math.max(last[1], x1); else union.push([x0, x1]);
    }
    // Every on-card part of every original strip must lie inside it.
    for (const r of rs) {
      const oa = Math.max(0, toTrue(r[a], P[lo], P[hi])), ob = Math.min(1, toTrue(r[b], P[lo], P[hi]));
      if (ob <= oa) continue;
      if (!union.some(([u0, u1]) => u0 <= oa + COVER_TOL && u1 >= ob - COVER_TOL)) return false;
    }
  }
  return true;
}

const TITLE_FIRST = [[0.030, 0.82, 0.025, 0.100], [0.040, 0.80, 0.055, 0.120]];
const TITLE_TIGHT = [[0.045, 0.80, 0.045, 0.140], [0.050, 0.80, 0.090, 0.170], [0.010, 0.95, 0.000, 0.090]];
// Two-line titles (server scan_ocr TWO_LINE_TITLE_BANDS). Frames that print
// the name in a large font with no title bar (Secret Lair "The Zeta Set":
// "Oboro, Palace in / the Clouds") wrap a long name, so every single-line
// strip reads a fragment that matches no name ("no confident card title" on
// every pass, 2026-11-20 telemetry). Only a card still unnamed pays for it:
// the two line bands are read in one recognizer call and their JOINED text is
// matched like any other read (same NAME_MATCH_MIN, both lines >= TITLE_CONF).
export const TWO_LINE_TITLE_BANDS = [[0.040, 0.80, 0.030, 0.100], [0.040, 0.80, 0.095, 0.160], [0.040, 0.80, 0.155, 0.215]];
// The third band: a tight paper outline (outline.mjs, synthetic Zeta frames)
// puts the two lines at ~.08-.13 / .135-.19 of the padded card, one band lower
// than on a loose quad. Consecutive bands are joined in order (1+2, 2+3);
// 3 bands + the 3 tight-title strips are still one recognizer call.
export function joinTitleLines(reads) {
  const [a, b] = reads || [];
  if (!a?.text?.trim() || !b?.text?.trim() || a.conf < TITLE_CONF || b.conf < TITLE_CONF) return null;
  return { text: `${a.text.trim()} ${b.text.trim()}`, conf: Math.min(a.conf, b.conf) };
}
// Mana cost / letter-pip glyphs at the right end of a title line read as a
// short trailing token ('OBEKA, BRUTE 1UE', 'CHRONOLOGIST 10') or glued
// digits ('Mulldrifter4T'). Only a DIGIT-LED token of at most 4 characters
// after a real word, or a digit-led tail (<= 3) glued to a word of 4+
// letters, is removed: it never touches letters inside a word, and the
// result still has to match an index name by the usual rules.
export function stripTrailingSymbols(text) {
  const t = String(text || '').trim();
  const sep = /^(.*[a-z]{2,}[^a-z0-9]*)\s+(\d[0-9a-z]{0,3})$/i.exec(t);
  if (sep) return sep[1].trim();
  const glued = /^(.*[a-z]{4,})(\d[0-9a-z]{0,2})$/i.exec(t);
  return glued ? glued[1] : t;
}
// Ordered two-line candidates: the stripped join first, then the raw join.
export function joinTitleVariants(reads) {
  const raw = joinTitleLines(reads);
  if (!raw) return [];
  const [a, b] = reads;
  const st = { text: `${stripTrailingSymbols(a.text)} ${stripTrailingSymbols(b.text)}`, conf: raw.conf };
  return st.text === raw.text ? [raw] : [st, raw];
}
// One modern batch first: 6 strips cost about the same as 2 on the recognizer
// (one ONNX run either way), and 0.86-0.94 is where modern footers resolve.
// Replay: same matches, p50 matched read -29%, 2.3 vs 3.3 recognizer calls.
// The upper modern sweep (0.76-0.84) proved 2 of 353 cards on-device while
// costing ~200 ms on every miss; an unproven card goes to the server, whose
// own sweeps cover it.
// 'wide': the same rows read out to x=0.30 for a card the narrow sweep did not
// prove. FRA-era 4-digit numbers ("U 0298") put the last digit past 0.22, so
// the narrow strip reads "U 029". Only unresolved cards pay for it.
// 0.84 rides in the first batch: on FRA-era frames with a loose (padded)
// outline the collector line sits there ("U 0138"), and neither the narrow
// nor the wide sweep read it, so Konstrari Charm-style cards burned two
// failed server fallbacks each. Replay of 71 saved fallback frames: client
// matches 3 -> 16, 0 printing or title conflicts, 0 baseline hits lost.
// Still one recognizer call (6 strips = REC_BATCH).
// 'rescue' (R2-#2): one batch of the rows the first stage clipped. The wide
// 0.84 row (WIDE_ROWS has no 0.84, so "R.006" never became "R 0064", Oath of
// Eorl) and the modern rows 0.035 tall instead of 0.025 (Helm "R.0209" ->
// "R 0200", H.E.R.B.I.E. "2196" -> "R 0106": the digits' lower edge was
// cut). Its reads are ADDED to the earlier ones, never substituted, so any
// conflicting number still makes the footer ambiguous; nothing is ever
// snapped to the nearest indexed number. One recognizer call (6 strips), only
// for a card the first batch did not prove. Replay: 71 old fallback frames
// 49 -> 55, 5 new 0 -> 5, every baseline hit kept, 0 conflicts.
const RESCUE_RECTS = [[0, 0.30, 0.84, 0.865], ...[0.86, 0.88, 0.90, 0.92, 0.94].map(y => [0, 0.22, y, y + 0.035])];
// Rescue runs LAST, after every other stage (review R1-S2, R2-S2); it only
// sees cards no earlier stage proved. A card the first batch proves costs the
// same calls as before; 'tall' (below) runs before wide/retro, so later-stage
// successes may now resolve at tall or pay one extra call.
// 'tall' right after the first batch: replay of every 4th saved frame (322)
// +12 printings, 0 lost, 0 changed, no new wrong (vs 0.035 everywhere: +16
// but 6 lost). Taller-only-everywhere was rejected for those losses.
const FOOTER_STAGES = [[0.88, 0.90, 0.92, 0.94, 0.86, 0.84], 'tall', 'wide', 'retro', 'rescue'];
// Set-code digits (#179 B1). The footer cascade itself is unchanged: it
// still reads 'M21·EN' as #21 wherever that VETOES (ambiguity, strong
// conflicts, the stamp exits) and keeps all of main's state. Only its ANSWER
// is checked (codeDigitFilter): a printing settled from a footer group is
// emitted only if the same group is proved with every number token that lies
// inside a set code left out (text.mjs setCodeSpans). Otherwise the frame is
// reported unresolved (code_digits). So on identical reads the reader emits
// main's answer or nothing, never a different printing.
const CASCADE_DONE = Symbol('cascadeDone');
const PROOF = Symbol('footerProof');
const OWN_CLEAN = Symbol('ownClean');
const hidden = (r, k, v) => { if (r && typeof r === 'object') Object.defineProperty(r, k, { value: v, enumerable: false, configurable: true }); return r; };
// readCard marks a result whose footer cascade ran to its end.
const markDone = (r) => hidden(r, CASCADE_DONE, true);
const cascadeDone = (r) => !!r?.[CASCADE_DONE];
const tagProof = (r, proof) => (proof ? hidden(r, PROOF, proof) : r);
const sameGroup = (a, b) => !!a && !!b && a.length === b.length && a.every(o => b.includes(o));
// A fuzzy alias can also be the canonical title printed on all its variants.
// Require a distinguishing printed name both on first sight and on cache hits.
function printedWitness(ix, raw, title) {
  const name = normName(raw);
  if (name === title || ix.prefixOfLonger?.has(name)) return null;
  const matches = ix.uniqueAlias[title]?.filter(([alias]) => alias === name);
  return matches?.length === 1 ? matches[0][1] : null;
}

// Apply after the ordinary proof and conflict checks, before output or carry.
// Expanding an existing picker is as important as withholding a singleton:
// original/List choices are incomplete if the original also has stamp twins.
function guardFooterTwins(ix, result) {
  const twins = ix.footerTwins;
  if (!twins?.size || result.guess) return result;
  const family = result.ok && twins.get(result.scryfallId);
  if (result.ok && !family) return result;
  const expand = rows => {
    const choices = new Map();
    for (const row of rows) {
      if (choices.has(row.scryfallId)) continue; // each family expanded at most once
      choices.set(row.scryfallId, row);
      for (const [scryfallId, set, num] of twins.get(row.scryfallId) || []) choices.set(scryfallId, { scryfallId, set, num });
    }
    return [...choices.values()];
  };
  if (family) {
    const { number, title, title_score, title_raw, footer_ocr, footer_stage, via } = result;
    const choices = family.length > 1 ? family.map(([scryfallId, set, num]) => ({ scryfallId, set, num })) : undefined;
    return { number, ok: false, retry: !choices, error: choices ? 'printing needs a choice' : 'exact printing not resolved',
      title, title_score, title_raw, footer_ocr, footer_stage, via, choices };
  }
  for (const key of ['choices', 'title_choices']) {
    if (result[key]?.some(r => twins.has(r.scryfallId))) result[key] = expand(result[key]);
  }
  return result;
}

// A complete code or code/language field independently names a set. Do not
// mistake a loose substring of an artist credit or rarity/number for one.
function observedSets(ix, raws) {
  const sets = new Set();
  for (const raw of raws) {
    const line = raw.trim().toLowerCase();
    // A crop can join the rarity, collector and set in either order. Match
    // whole tokens only: 'u 0518 m21' names M21; 'control' does not name CON.
    for (const token of line.match(/[a-z0-9]+/g) || []) if (ix.setLookup.has(token)) sets.add(token);
    const field = /^(.+?)[^a-z0-9]*(?:en|de|fr|it|es|pt|ja|ko|ru|zhs|zht)$/i.exec(line);
    const code = field?.[1].replace(/[^a-z0-9]/g, '');
    if (ix.setLookup.has(code)) sets.add(code);
    for (const m of line.matchAll(/\b([a-z0-9]{2,6})[^a-z0-9]*(?:en|de|fr|it|es|pt|ja|ko|ru|zhs|zht)\b/g)) {
      if (ix.setLookup.has(m[1])) sets.add(m[1]);
    }
  }
  return [...sets];
}

// Only independent collector fields can contradict an exact pair. Preserve
// strip boundaries for the two-strip rule. In particular two interpretations
// of 'c oosi' are not two different observations, no matter how often it repeats.
function observedCollectors(ix, raws) {
  const fields = raws.map(raw => {
    const parts = [];
    for (const m of raw.toLowerCase().matchAll(/(?<![a-z0-9/])(?:[cumrslt]\s*)?(\d{1,4})(?:\s*\/\s*(\d{2,4})[cumrs]?)?(?![a-z0-9/])/dg)) {
      if (!inSetCode(ix, raw, ...m.indices[1]) && (!m[2] || !inSetCode(ix, raw, ...m.indices[2]))) {
        parts.push(m[2] ? `${m[1]}/${m[2]}` : m[1]);
      }
    }
    return parts.join(' ');
  });
  return [...strongNumbers(fields).keys()];
}

// History can corroborate weak OCR; it cannot tell which of two same-art
// printings is in view now. Compare this frame against the entire title, not
// just the candidates that survived an earlier frame's set/number filter.
function currentWitness(ix, title, group, kind, frames) {
  const now = frames.at(-1), cix = scopeDigitCodes(ix, title);
  const blanks = proofCodes(cix, frames.flat(), group);
  const clean = raws => raws.map(r => blanks.length ? blankCodes(r, blanks) : r);
  if (kind === 'vote') {
    // Both voters must actually vote, and only the CURRENT frame may narrow
    // by set. The caller already checked conflicts across the whole window.
    return frames.slice(0, -1).some(prev => sameGroup(group,
      voteFooterGroup(cix, title, [clean(prev), clean(now)], true, [[], now])));
  }
  const numbers = footerNumbersPadded(clean(now), cix);
  const codes = numbers.length ? footerCodes(ix, now) : observedSets(ix, now);
  const matches = ix.byTitle[title].filter(pi => {
    const p = ix.phys[pi];
    return (!codes.length || codes.includes(p.set)) && (!numbers.length || numbers.includes(p.raw));
  });
  return (codes.length || numbers.length) && sameGroup(matches, group);
}
// The group `raws` prove with set-code digits left out, if it is the group
// the plain parse proves too; else null.
export function footerGroup(ix, title, raws) {
  const codes = footerCodes(ix, raws);
  const old = resolveFooterGroup(ix, title, codes, footerNumbersPadded(raws), strongNumbers(raws));
  const g = old && resolveFooterGroup(ix, title, codes, footerNumbersPadded(raws, ix), strongNumbers(raws, ix));
  return sameGroup(old, g) ? g : null;
}
// The answer filter. `res` is readCard's result; returns it, or the
// unresolved result that replaces an answer only set-code digits proved.
// Guesses are left as they are (labelled, changeable, and guess hints keep
// main's parse).
// The digit-bearing codes whose digits are no proof for `group` on `raws`:
// codes the evidence names (footerCodes), the group's own sets, and any code
// that overlaps a bare token of the group's own number (overlapCodes,
// review R14-B1). Shared by the answer filter and the two-frame
// clear-absent check (R14-S2), so both judge the same evidence alike.
export function proofCodes(ix, raws, group) {
  const ph = ix.phys || [];
  const nums = [...new Set((group || []).flatMap(pi => [ph[pi]?.num, ix.printings[pi]?.[2]]).filter(Boolean))];
  return [...new Set([...footerCodes(ix, raws), ...(group || []).flatMap(pi => [ph[pi]?.set, ix.printings[pi]?.[1]]), ...raws.flatMap(r => overlapCodes(ix, r, nums))])]
    .filter(c => c && isDigitCode(ix, c));
}
export function codeDigitFilter(ix, res) {
  const pf = res?.[PROOF];
  if (!pf || res.guess || !(res.ok || res.choices)) return res;
  const t = res.title;
  // Title-scoped view (text.mjs scopeDigitCodes, #179 R15): codes found
  // inside other tokens count only if the read title is printed under them;
  // a standalone code field ('c19 en') counts for every title.
  ix = scopeDigitCodes(ix, t);
  const proofRaws = pf.kind === 'vote' ? pf.frames.flat() : pf.kind === 'footer' ? pf.raws : (pf.texts || []).map(x => x.text);
  const codes = proofCodes(ix, proofRaws, pf.group);
  const bl = (raw) => (codes.length ? blankCodes(raw, codes) : raw);
  let g = null;
  if (pf.kind === 'footer') {
    const raws = pf.raws.map(bl);
    g = resolveFooterGroup(ix, t, footerCodes(ix, pf.raws), footerNumbersPadded(raws, ix), strongNumbers(raws, ix));
  } else if (pf.kind === 'vote') g = voteFooterGroup(ix, t, pf.frames.map(f => f.map(bl)), true, pf.frames);
  else if (pf.kind === 'retro') {
    const totals = new Map();
    for (const { text, n, total } of pf.texts || []) {
      const b = bl(text), m = retroLineNumber(b);
      if (m && normalizeCollector(m) === n && retroProvable(ix, b)) totals.set(n, Math.max(totals.get(n) || 0, total));
    }
    g = totals.size ? resolveFooterGroup(ix, t, [], [...totals.keys()], totals) : null;
  }
  if (sameGroup(g, pf.group) && (res[OWN_CLEAN] ?? true)) return res;
  return { number: 1, ok: false, retry: true, error: 'exact printing not resolved', code_digits: true, title: t, title_score: res.title_score,
    footer_ocr: res.footer_ocr, title_raw: res.title_raw, footer_stage: res.footer_stage, blocked_via: res.via };
}

// A copyright-line number counts as proof only when the token the parser
// selected lies outside every set-code span of that line ('2020 Wizards M21',
// 'm21/274', 'wizards m21/21' select a code's digits). Either way it still
// vetoes. A different token with the same value is not independent proof.
export function retroProvable(ix, text) {
  // Main's selection on the original text, mapped into the lowercase
  // coordinates of the set-code spans.
  const t = String(text), at = retroLineNumberAt(t);
  if (!at) return false;
  const lo = (i) => t.slice(0, i).toLowerCase().length;
  return !inSetCode(ix, t, lo(at.start), lo(at.end));
}

// Pure: once rescue reads are in the evidence, a printing is proved only if
// NO other printing of the title is named by it: not by a strong number (N/T
// or read in 2 strips; set totals ignored), and not by an exact set code +
// number pair (review R1-B3: "lea 161 117" then a retro "117").
// Compared on PHYSICAL footers (text.physicalKey): pi's footer twins are the
// same evidence, never a conflict.
// `held`: collector numbers validated on the old-frame copyright line
// (retroLineNumber). They count as strong evidence everywhere, so a number
// they name always vetoes a different footer (review R2-NEW-B1).
export function strongConflict(ix, title, pi, raws, held = []) {
  const pool = ix.byTitle[title] || [];
  const ph = ix.phys;
  const twins = new Set(physicalTwins(ix, title, pi));
  const mine = ph[pi].num;
  const strong = [...strongNumbers(raws).keys(), ...held];
  const codes = new Set(footerCodes(ix, raws)), nums = new Set(footerNumbersPadded(raws));
  for (const o of pool) {
    if (twins.has(o)) continue;
    const n = ph[o].num;
    if (n === mine && ph[o].set !== ph[pi].set) continue;   // same number elsewhere: set evidence decided
    if (strong.includes(n)) return true;
    if (codes.has(ph[o].set) && nums.has(ph[o].raw)) return true;
  }
  return false;
}

// Old-frame copyright line. 2003-2010 frames end it with 'N/T' at the far
// right ('TM & (c) 1993-2010 Wizards of the Coast LLC 50/249'); on a padded
// webcam outline that line sits lower (0.865-0.88) than the retro-border row
// (0.845-0.855) the stage read before. All four rows ride in one recognizer
// call. A trailing number counts only on a line that looks like the
// copyright line, or as a clean 'N/T' with a plausible set total (T >= 40,
// N <= T): never a P/T box ('4/3') and never a (c) year.
const RETRO_ALL_ROWS = [0.855, 0.845, 0.865, 0.875];
// Rows read before the old-frame rows were added: only their text joins the
// general footer evidence, exactly as before. The added rows' text is kept
// for diagnostics only and counts solely through retroLineNumber (review
// R1-B3: two '7/5' P/T reads from the new rows proved Grief H2R #7).
const RETRO_LEGACY_ROWS = 2;
// A left crop of “™ & © 1993–2009 …” can read just “&019” or “& 0 19”.
// Repeating that crop is not independent collector evidence. Match the whole
// fragment: a real number/total or the tail after “Wizards …” is not one.
const COPYRIGHT_FRAGMENT = /^\s*(?:tm\s*)?(?:&\s*(?:©|\(c\)|c)?|©|\(c\))\s*(?:\d\s*){1,4}$/i;
export function retroLineNumber(text) {
  return retroLineNumberAt(text)?.n ?? null;
}
// The same, with the source span of the selected token in `text`.
export function retroLineNumberAt(text) {
  const s0 = String(text), off = s0.length - s0.trimStart().length;
  if (looksLikeCopyright(text)) {
    // Old copyright lines end in the collector number, which OCR sometimes
    // reads twice with no gap ('Inc.143143', 2026-10-09 Terrain Generator,
    // 6 frames). An exact doubled 3-digit run is that number once.
    const dup = /(?<!\d)(\d{3})\1\s*$/d.exec(s0.trim());
    if (dup) return { n: dup[1], start: off + dup.indices[0][0], end: off + dup.indices[0][1] };
    return retroNumberAt(text);
  }
  const nt = /(?<![\d/])(\d{1,3})\s*\/\s*(\d{2,3})\s*$/d.exec(s0.trim());
  if (nt && Number(nt[2]) >= 40 && Number(nt[1]) >= 1 && Number(nt[1]) <= Number(nt[2])) return { n: String(Number(nt[1])), start: off + nt.indices[1][0], end: off + nt.indices[1][1] };
  return null;
}
// The printed set total of a trailing 'N/T', or 0 (review R1-B5: '89/303'
// must not prove DRC #89 when DRC stops at 184).
export function retroLineTotal(text) {
  const nt = /(?<![\d/])\d{1,4}[a-z]?\s*\/\s*(\d{2,4})\s*$/i.exec(String(text).trim());
  return nt ? Number(nt[1]) : 0;
}
const WIDE_ROWS = [0.88, 0.90, 0.86, 0.92];
// First batch height FIRST_H = 0.030 (was 0.025): the 0.025 strip clipped
// the digits' lower edge on many iPhone frames (telemetry: "8281" for SOS
// 0281, " U 0128N", "6.0139" for C 0129), costing a ~400 ms second call.
// 'tall' is now the complementary crop: the same rows at the old 0.025, so a
// card the taller strip misreads still gets the v1 read. The two heights
// MUST differ: strongNumbers counts a number read in 2 strips as
// corroborated, and identical crops would count ONE read twice (Astra
// review: 0.030/0.030 gained 4 stage-1 "proofs" from exact duplicate reads;
// rejected). Reads are added to the first batch's, so a conflicting number
// still means ambiguity.
// Full-corpus replay (1288 frames) vs first 0.025 / tall 0.030: hits
// 652 -> 654, stage-0 proofs 321 -> 357, 0 lost, 0 changed printings, 0 new
// wrong, recognizer calls 3987 -> 3945.
const TALL_ROWS = [0.88, 0.90, 0.92, 0.94, 0.86, 0.84];
const TALL_H = 0.025;
const FIRST_H = 0.030;
// Secret Lair "The Zeta Set" prints 'C 0055' over 'SLZ · EN' at the far left,
// the number ending near x=.23 of the padded card (just past the narrow
// strips' .22) and the code line running to ~.35. Rarity/number band and
// code/language band, read in the FIRST footer batch for titles with a
// printing in these sets (Mother of Runes slz 6/127/248, Hornet Queen slz
// 78/199/320 took a ~1.03 s cascade, Hornet first guessed 78 for 320).
const ZETA_FOOTER_SETS = new Set(['slz']);
const ZETA_RECTS = [[0, 0.32, 0.860, 0.895], [0, 0.42, 0.878, 0.912]];
export const FOOTER_HEIGHTS = Object.freeze({ first: FIRST_H, tall: TALL_H });
const WIDE_X1 = 0.30;
const RETRO_ROWS = RETRO_ALL_ROWS;

// Cornelius input: the frame squashed to 384x384 (fit: fill, like the server's
// cvScan), ImageNet-normalised, NCHW.
// One buffer and per-channel lookup tables, reused every frame: detection runs
// several times a second and a fresh 1.7 MB Float32Array plus two divides per
// channel per pixel is pure garbage-collector and ALU churn. Safe to reuse
// because the reader awaits each run before building the next tensor.
const PLANE = CORN_SIZE * CORN_SIZE;
let tensorBuf = null;
const LUT = [0, 1, 2].map(ch => Float32Array.from({ length: 256 }, (_, v) => (v / 255 - MEAN[ch]) / STD[ch]));
export function corneliusTensor(ort, rgb, channels = 3) {
  const t = tensorBuf || (tensorBuf = new Float32Array(3 * PLANE));
  const [l0, l1, l2] = LUT;
  for (let i = 0, j = 0; i < PLANE; i++, j += channels) {
    t[i] = l0[rgb[j]];
    t[PLANE + i] = l1[rgb[j + 1]];
    t[2 * PLANE + i] = l2[rgb[j + 2]];
  }
  return new ort.Tensor('float32', t, [1, 3, CORN_SIZE, CORN_SIZE]);
}

// A near-front-facing card outline: side-length aspect near 0.716 and
// opposing sides alike. Anything else keeps the conservative 1% edge band.
function plausibleCard(q) {
  if (!q.every(p => Number.isFinite(p.x) && Number.isFinite(p.y))) return false;
  const d = (a, b) => Math.hypot(a.x - b.x, a.y - b.y);
  // Convex, consistently wound, every interior angle 70-110 degrees: rules out
  // collapsed, crossed and strongly skewed outlines (whose homography would
  // stretch the OCR strips), not just mismatched side lengths.
  let sign = 0;
  for (let i = 0; i < 4; i++) {
    const a = q[(i + 3) % 4], b = q[i], c = q[(i + 1) % 4];
    const ux = a.x - b.x, uy = a.y - b.y, vx = c.x - b.x, vy = c.y - b.y;
    const cross = ux * vy - uy * vx, nu = Math.hypot(ux, uy), nv = Math.hypot(vx, vy);
    if (!(nu > 0 && nv > 0) || cross === 0) return false;
    const s = Math.sign(cross);
    if (sign && s !== sign) return false;
    sign = s;
    const cos = (ux * vx + uy * vy) / (nu * nv);
    if (Math.abs(cos) > NEAR_EDGE_MAX_COS) return false;
  }
  const top = d(q[0], q[1]), bot = d(q[3], q[2]), lef = d(q[0], q[3]), rig = d(q[1], q[2]);
  if (!(top > 0 && bot > 0 && lef > 0 && rig > 0)) return false;
  if (Math.min(top, bot) / Math.max(top, bot) < NEAR_EDGE_SIDE_RATIO) return false;
  if (Math.min(lef, rig) / Math.max(lef, rig) < NEAR_EDGE_SIDE_RATIO) return false;
  const a = Math.min(top + bot, lef + rig) / Math.max(top + bot, lef + rig);
  return a >= NEAR_EDGE_ASPECT[0] && a <= NEAR_EDGE_ASPECT[1];
}

// Every corner of card-space strip r ([x0,x1,y0,y1] fractions) projects at
// least 1 px inside the frame, so no sample is a clamped edge pixel.
function stripInFrame(m, r, w, h) {
  const y1 = Math.min(0.99, r[3]);
  for (const [fx, fy] of [[r[0], r[2]], [r[1], r[2]], [r[1], y1], [r[0], y1]]) {
    const x = fx * CARD_W, y = fy * CARD_H, den = m[6] * x + m[7] * y + 1;
    const px = (m[0] * x + m[1] * y + m[2]) / den, py = (m[3] * x + m[4] * y + m[5]) / den;
    if (!(px >= 1 && px <= w - 2 && py >= 1 && py <= h - 2)) return false;
  }
  return true;
}

// Recognizer input: a per-length reusable Float32Array (the batch shapes repeat
// frame after frame: 2x3x48x401, 6x3x48x320, ...), zeroed before reuse so the
// right padding stays exactly 0, and a 256-entry normalisation table. Safe to
// reuse: each run is awaited before the next batch is packed. Bounded.
const REC_LUT = Float32Array.from({ length: 256 }, (_, v) => v / 127.5 - 1);
const recBufs = new Map();
function recBuffer(len) {
  let b = recBufs.get(len);
  if (b) { b.fill(0); return b; }
  if (recBufs.size >= 8) recBufs.delete(recBufs.keys().next().value);
  b = new Float32Array(len);
  recBufs.set(len, b);
  return b;
}

// Pack strips idx (RGB, height REC_H) into one NCHW BGR batch of width W.
export function packRecBatch(strips, idx, W) {
  const plane = REC_H * W;
  const data = recBuffer(idx.length * 3 * plane);
  idx.forEach((si, n) => {
    const s = strips[si];
    const rw = Math.min(W, s.w);
    // RapidOCR feeds BGR (the sidecar converts RGB->BGR before text_rec).
    // REC_LUT[v] is the same float32 as v / 127.5 - 1 (R2-#5).
    const src = s.data, b0 = n * 3 * plane;
    for (let y = 0; y < REC_H; y++) {
      let p = y * s.w * 3, o = b0 + y * W;
      for (let x = 0; x < rw; x++, p += 3, o++) {
        data[o] = REC_LUT[src[p + 2]];
        data[o + plane] = REC_LUT[src[p + 1]];
        data[o + 2 * plane] = REC_LUT[src[p]];
      }
    }
  });
  return data;
}

// RapidOCR TextRecognizer: sort by aspect, batches of 6, each padded (zeros,
// i.e. mid-grey after normalisation) to the batch's widest ratio, min 320/48.
async function recognize(env, strips) {
  const out = new Array(strips.length);
  if (!strips.length) return out;
  const order = strips.map((s, i) => i).sort((a, b) => strips[a].w / strips[a].h - strips[b].w / strips[b].h);
  for (let b = 0; b < order.length; b += REC_BATCH) {
    const idx = order.slice(b, b + REC_BATCH);
    let maxRatio = 320 / REC_H;
    for (const i of idx) maxRatio = Math.max(maxRatio, strips[i].w / strips[i].h);
    const W = Math.trunc(REC_H * maxRatio);
    const data = packRecBatch(strips, idx, W);
    const res = await env.rec.run({ [env.rec.inputNames[0]]: new env.ort.Tensor('float32', data, [idx.length, 3, REC_H, W]) });
    const pred = res[env.rec.outputNames[0]];
    const [, steps, classes] = pred.dims;
    idx.forEach((si, n) => { out[si] = ctcDecode(pred.data, steps, classes, env.chars, n); });
    env.stats.recCalls++; env.stats.recStrips += idx.length;
  }
  return out;
}

export function createReader(env) {
  // env: { ort, cornelius, rec, chars, index }
  env.stats = { recCalls: 0, recStrips: 0, outlineRuns: 0 };
  let lastQuad = null;
  let stillRun = 0, lastAt = 0;   // consecutive low-drift observations
  let stillSince = 0;             // real time the current still window began
  let readSince = false;          // OCR ran since the last observation
  let lastDeferred = false;       // previous read deferred its deep footer stages
  // A scheduling debt, not card identity. Even a jump, blur, duplicate or
  // outline probe between eligible reads must not keep postponing rescue.
  let freshTitleDebt = null;      // decoded frame id whose last batch could be deferred
  let lastFrameId = null;         // decoded-frame id of the last counted observation
  let fastRun = true;             // every observation of this window qualifies for fast settle
  // Identity is carried only for the card being CONTINUOUSLY tracked. Artwork
  // alone does not prove a printing — reprints share art and differ only in
  // the footer — so a signature match is trusted only while the same physical
  // card has stayed in view since it was proven. Any frame without a card
  // drops it, and the next card is re-proven from its own title + footer.
  let tracked = null;   // {sig, result}
  // A printing GUESSED on a first look (before the deeper footer stages) is
  // added at once; the next frame of the same card in continuous view runs
  // the full cascade ONCE (verify) so a deeper footer proof still wins.
  // After that the guess is never carried (#179 B3): each frame is read
  // fresh, without repeating the full verify cascade while it re-guesses the
  // same printing. Dropped wherever tracking is. {sig, coarse, result, verified}
  let guessed = null;
  // Cross-frame footer evidence. A still card is read on consecutive frames;
  // each frame's footer OCR is noisy in different places, so an unresolved
  // card's footer reads are kept and pooled with the next frame's IF it is the
  // same card (same title, same art). Pooled reads then count as independent
  // strips for the "two strips agree" rule. Exactness is unchanged: an answer
  // is still one printing for title + number (+ set), or nothing.
  let evidence = null;  // {sig, name, frames: [raws per frame], age}
  const EVIDENCE_SIM = 0.92, EVIDENCE_FRAMES = 8, EVIDENCE_KEEP = 6;
  // List-stamp state of the current PRESENTATION (review R2): cleared only
  // where tracking and pooled evidence are explicitly dropped (no card,
  // blurred / clipped / moving / jumping / near-edge frame, reset), never by
  // a successful read or evidence ageing. veto: some frame of it read a
  // stamp verdict other than 'clear absent'. confirm: the first clear-absent
  // frame {name, pick, frameId, src}; cleared when the frame-id source changes
  // or an id is missing, so two DISTINCT decoded frames are always provable.
  let stampPres = null;
  let curFrameId = null;
  // Printing guess (opts.guess = {sets: recent added sets}); absent = the
  // old abstain/picker behaviour.
  let curGuess = null;
  // The outline probe() returned in place of corners (outline.mjs), if any.
  let probeOutline = null;
  let probeSmall = null;
  // The last no-corner frame the outline was run on and found nothing in
  // ({fp, skips}); see sceneFingerprint. Cleared by any corner quad or card.
  let emptyScene = null;
  function outlineOnEmpty(small, ch, w, h) {
    const fp = sceneFingerprint(small, ch);
    if (emptyScene && emptyScene.skips < OUTLINE_MAX_SKIPS && sameScene(fp, emptyScene.fp)) { emptyScene.skips++; return null; }
    const o = outlineCandidate(small, ch, w, h, null);
    emptyScene = o ? null : { fp, skips: 0 };
    return o;
  }

  // An outer-paper outline worth reading: card-shaped by the near-edge rule
  // (plausibleCard), wholly inside the 1% edge band (the near-edge whole-stage
  // rule is never exercised by an outline), at least MIN of the frame, and,
  // when the corner model did give a quad, clearly larger than it and
  // containing its centre (the art box inside the paper).
  function outlineCandidate(small, ch, w, h, primary) {
    env.stats.outlineRuns++;
    const o = paperOutline(small, CORN_SIZE, CORN_SIZE, ch, w, h);
    if (!o) return null;
    const q = o.quad;
    const ex = Math.max(2, EDGE_FRAC * w), ey = Math.max(2, EDGE_FRAC * h);
    if (!q.every(p => p.x > ex && p.x < w - ex && p.y > ey && p.y < h - ey)) return null;
    if (!plausibleCard(q)) return null;
    // Every strip of every stage is projected through the PADDED outline, so
    // that whole footprint must lie in the frame (no partial stages, ever).
    if (!padQuad(q).every(p => p.x >= 0 && p.x <= w - 1 && p.y >= 0 && p.y <= h - 1)) return null;
    const area = quadArea(q);
    if (area < OUTLINE_MIN_AREA * w * h) return null;
    if (primary) {
      const pa = quadArea(primary);
      if (area < OUTLINE_GROW * pa) return null;
      const cx = primary.reduce((s, p) => s + p.x, 0) / 4, cy = primary.reduce((s, p) => s + p.y, 0) / 4;
      if (!pointInQuad(q, cx, cy)) return null;
    }
    return q;
  }

  async function detect(small, channels, frameW, frameH) {
    const out = await env.cornelius.run({ image: corneliusTensor(env.ort, small, channels) });
    const c = out.corners.data;
    const conf = out.sharpness ? out.sharpness.data[0] : 1;
    if (!(conf > CORNER_GATE)) return null;
    const pts = [0, 1, 2, 3].map(i => ({ x: c[2 * i] * frameW, y: c[2 * i + 1] * frameH }));
    return portraitQuad(pts);
  }

  // One frame. `frame` = {data: RGBA, width, height}; `small` = 384x384 pixels
  // of the same frame (RGBA or RGB, `smallChannels`). Options:
  //   requireStill: auto mode — only read once the card has stopped moving.
  //   quad: corners already found by probe() for this same frame, so the
  //         caller can skip reading back the full frame when there is no card.
  async function read(frame, small, opts = {}) {
    const { requireStill = false, quad: known, frameId = null, guess = null } = opts;
    let smallChannels = opts.smallChannels ?? 4;
    // The browser worker passes no small copy to read(): use probe()'s.
    if (!small && known && probeSmall) { small = probeSmall.data; smallChannels = probeSmall.ch; }
    probeSmall = null;
    curFrameId = frameId;
    curGuess = guess && typeof guess === 'object' ? { sets: Array.isArray(guess.sets) ? guess.sets.slice(0, CONTEXT_PRIMARY) : [] } : null;
    if (stampPres?.confirm && (frameId == null || typeof frameId !== stampPres.confirm.src)) stampPres.confirm = null;
    const t0 = now();
    const { data: rgba, width: w, height: h } = frame;
    const timings = {};
    let quad = known !== undefined ? known : await detect(small, smallChannels, w, h);
    // Outline-only card: probe() supplied it, or (replay, no probe) the
    // corner model found nothing here and the outline did.
    let outlineOnly = !!(known && probeOutline && known.length === 4 && known.every((p, i) => p.x === probeOutline[i].x && p.y === probeOutline[i].y));
    if (known === undefined && quad) emptyScene = null;
    if (known === undefined && !quad && env.paperOutline !== false && small) {
      quad = outlineOnEmpty(small, smallChannels, w, h);
      outlineOnly = !!quad;
    }
    probeOutline = null;
    timings.detect_ms = Math.round(now() - t0);
    const base = { ok: true, engine: 'client', frame: { width: w, height: h }, candidates: [], results: [], timings };
    if (!quad) { lastQuad = null; stillRun = 0; lastDeferred = false; lastFrameId = null; tracked = null; guessed = null; evidence = null; stampPres = null; return base; }
    const xs = quad.map(p => p.x), ys = quad.map(p => p.y);
    const box = [Math.round(Math.min(...xs)), Math.round(Math.min(...ys)),
      Math.round(Math.max(...xs) - Math.min(...xs)), Math.round(Math.max(...ys) - Math.min(...ys))];
    const cand = { number: 1, box, quad: quad.map(p => [p.x, p.y]), eligible: false, status: 'ready' };
    base.candidates.push(cand);

    const ex = Math.max(2, EDGE_FRAC * w), ey = Math.max(2, EDGE_FRAC * h);
    const tx = Math.max(2, EDGE_TIGHT_FRAC * w), ty = Math.max(2, EDGE_TIGHT_FRAC * h);
    const inside = (q, mx, my) => q.every(p => p.x > mx && p.x < w - mx && p.y > my && p.y < h - my);
    const nearEdge = !inside(quad, ex, ey) && inside(quad, tx, ty) && plausibleCard(quad);
    const clipped = !inside(quad, ex, ey) && !nearEdge;
    if (nearEdge) cand.near_edge = true;
    // Which frame sides the outline is at (R2-#9), for a directional hint.
    // Guidance only: admission is unchanged.
    if (clipped || nearEdge) {
      const sides = [];
      if (ys.some(y => y <= ey)) sides.push('top');
      if (ys.some(y => y >= h - ey)) sides.push('bottom');
      if (xs.some(x => x <= ex)) sides.push('left');
      if (xs.some(x => x >= w - ex)) sides.push('right');
      if (sides.length) cand.edge_sides = sides;
    }
    const diag = Math.hypot(w, h);
    // The same decoded video frame seen again (R2-#6): it is not new evidence
    // of stillness, and re-reading its pixels cannot change the answer. In
    // auto it never advances the settle window and is never read.
    if (requireStill && frameId != null && frameId === lastFrameId && lastQuad) {
      cand.duplicate = true; cand.status = 'settling'; cand.still = stillRun;
      return outlineOnly ? { ...base, candidates: [] } : base;
    }
    const drift = lastQuad ? quad.reduce((s, p, i) => s + Math.hypot(p.x - lastQuad[i].x, p.y - lastQuad[i].y), 0) / 4 / diag : Infinity;
    lastQuad = quad;
    // A change of frame-identity source (decoded-frame number <-> pixel
    // fingerprint, when rVFC stops or resumes) is not comparable evidence:
    // the window restarts (review R2-B2).
    const sourceSwitch = lastFrameId != null && frameId != null && typeof lastFrameId !== typeof frameId;
    lastFrameId = frameId;
    const tNow = env.clock ? env.clock() : now();
    // A long gap right after an OCR read may not vouch for the frame after it
    // (the card could have moved and come back), so it counts at most as the
    // start of a new window; a gap with no read in it (slow camera or device)
    // is plain slow sampling and counts normally, so a slow cadence can never
    // wedge Auto.
    // Only a read that actually ran the recognizer counts as a gap "after an
    // OCR read": a geometric abstention (zero rec calls) is as quick as a gate
    // pass and must not force a fresh settle cycle.
    if (drift > STILL_DRIFT || stillRun === 0 || sourceSwitch) { stillRun = 1; stillSince = tNow; fastRun = true; }
    else if (tNow - lastAt > STILL_GAP_MS && readSince) {
      // The window continues but needs one more observation, and at least
      // STILL_MIN_SEP_MS more of it, after this gap.
      stillRun = Math.min(stillRun + 1, STILL_OBS - 1);
      stillSince = Math.max(stillSince, tNow - STILL_WINDOW_MS + STILL_MIN_SEP_MS);
      fastRun = false;
    } else { stillRun++; if (drift > FAST_SETTLE_DRIFT) fastRun = false; }
    lastAt = tNow;
    readSince = false;
    let m = cardToFrame(padQuad(quad));
    let sharp = titleSharpness(rgba, w, h, m);
    // A 'too blurry' corner quad that is really a sharp card's art box (the
    // CMYK Cathartic Reunion fixture: [787,429,356,195], on the illustration):
    // the outer-paper outline, when it is sharp, is read instead.
    if (!outlineOnly && sharp < TITLE_SHARP_FLOOR && !clipped && !nearEdge && env.paperOutline !== false && small) {
      const to = now();
      const o = outlineCandidate(small, smallChannels, w, h, quad);
      if (o) {
        const mo = cardToFrame(padQuad(o));
        const so = titleSharpness(rgba, w, h, mo);
        if (so >= TITLE_SHARP_FLOOR) { quad = o; m = mo; sharp = so; cand.quad = o.map(p => [p.x, p.y]); cand.outline = 1; outlineOnly = 'blur'; timings.outline = 'sharp'; }
      }
      timings.outline_ms = Math.round(now() - to);
    }
    cand.sharpness = Math.round(sharp * 10) / 10;
    // Fast settle needs real decoded-frame numbers (rVFC), not fingerprints.
    if (sharp < FAST_SETTLE_SHARP || typeof frameId !== 'number') fastRun = false;
    const window = env.fastSettle && fastRun ? FAST_SETTLE_MS : STILL_WINDOW_MS;
    const settled = stillRun >= STILL_OBS && tNow - stillSince >= window;
    if (settled && window < STILL_WINDOW_MS && tNow - stillSince < STILL_WINDOW_MS) cand.fast_settle = true;
    cand.still = stillRun;
    // Blurred or clipped observations are not part of a settled window.
    if (clipped || sharp < TITLE_SHARP_FLOOR) stillRun = 0;
    cand.still = stillRun;
    if (clipped) cand.status = 'touches frame edge';
    else if (sharp < TITLE_SHARP_FLOOR) cand.status = 'too blurry';
    // No settling by default (Brent, 2026-09-28): a sharp, unclipped card is
    // read on the first frame it is seen. Exact-printing proof (name + number)
    // and the sharpness floor, not a stillness window, guard correctness.
    // env.settle === true restores the old multi-observation window.
    else if (env.settle === true && requireStill && drift > STILL_DRIFT) cand.status = 'moving';
    else if (env.settle === true && requireStill && (stillRun === 0 || !settled)) cand.status = 'settling';
    cand.eligible = cand.status === 'ready';
    // Tracking ends the moment the card is not plainly in view: a blurred,
    // clipped or moving frame is exactly when one card gets swapped for another
    // with the same art, so nothing proven before it may carry across.
    // Pooled footer reads go with it: votes may only combine across frames of
    // one uninterrupted presentation.
    // 'settling' is a still card waiting out its window: nothing about it
    // suggests a swap, so tracking and pooled evidence survive it.
    if ((!cand.eligible && cand.status !== 'settling') || drift > STILL_DRIFT * 4 || nearEdge) { tracked = null; guessed = null; evidence = null; stampPres = null; }
    if (!cand.eligible) return outlineOnly ? { ...base, candidates: [] } : base;

    // Refine the corners on a Lanczos-resized copy of THIS frame (the corner
    // model's validated input): the caller's 384px copy comes from a cheap
    // canvas downscale, whose corners are a few px off. Saved Windows frames
    // through a canvas-equivalent downscale: 4 of 11 printings proven without
    // this, 11 of 11 with it (identical to the Node/sharp replay).
    // The refined quad is only a small correction of the gated one: it must
    // stay close (REFINE_MAX_MOVE), off the frame edge and sharp, or the
    // gated quad is used unchanged. The art signature is taken AFTER, so
    // tracking and pooled evidence always refer to the region OCR reads.
    // ~140-170 ms in the browser; only frames about to be OCR'd pay for it.
    // A tracked, title-proven card still in view skips refinement and the
    // footer: it is matched on the signature of the gated quad, as it was
    // stored, and re-confirmed by its title on this frame (below).
    const coarseSig = artSignature(rgba, w, h, m);
    if (tracked && cosine(tracked.coarse, coarseSig) < 0.97) tracked = null;
    if (guessed && cosine(guessed.coarse, coarseSig) < 0.97) guessed = null;
    // A carried identity (a title-proven card) is emitted again only after
    // THIS frame re-establishes it (#179 B3): the art signature alone is a
    // 12x8 grey grid, and another card laid at the same spot can match it.
    // confirmCarried reads the first title batch (one call); no refinement,
    // no footer. Anything else drops it and the frame is read from scratch.
    // A guess is never carried (review R2-B4): a frame can always hold a
    // printing-specific proof (any footer stage, the List stamp) that a
    // carried guess would hide, so each frame is read fresh (title + first
    // footer batch; the first-look rules decide), and only the full verify
    // cascade is not repeated for the same guessed card (prevGuess below).
    const recBefore = env.stats.recCalls;
    const carried = tracked;
    if (carried) {
      const same = await confirmCarried(rgba, w, h, m, carried);
      timings.cache_confirm = same ? 1 : 0;
      if (same) {
        base.results.push({ ...carried.result, number: 1, cached: true });
        timings.rec_calls = env.stats.recCalls - recBefore;
        readSince = timings.rec_calls > 0;
        timings.total_ms = Math.round(now() - t0);
        return base;
      }
      tracked = null; guessed = null; evidence = null; stampPres = null;
    }
    if (env.refineCorners !== false && !outlineOnly) {
      const tr = now();
      const fine = await detect(resizeLanczos3(rgba, w, h, 4, CORN_SIZE, CORN_SIZE), 3, w, h);
      const move = fine ? fine.reduce((s, p, i) => s + Math.hypot(p.x - quad[i].x, p.y - quad[i].y), 0) / 4 / diag : Infinity;
      // A near-edge card's refinement must pass the same geometry check as
      // its coarse outline wherever it lands, inward included.
      const fineClipped = fine && (nearEdge ? !(inside(fine, tx, ty) && plausibleCard(fine)) : !inside(fine, ex, ey));
      if (fine && move <= REFINE_MAX_MOVE && !fineClipped) {
        const mf = cardToFrame(padQuad(fine));
        if (titleSharpness(rgba, w, h, mf) >= TITLE_SHARP_FLOOR) { m = mf; cand.quad = fine.map(p => [p.x, p.y]); timings.refined = 1; }
      }
      timings.refine_ms = Math.round(now() - tr);
    }
    const sig = timings.refined ? artSignature(rgba, w, h, m) : coarseSig;
    if (evidence && ++evidence.age > EVIDENCE_FRAMES) evidence = null;
    const prior = evidence && cosine(evidence.sig, sig) >= EVIDENCE_SIM ? evidence : null;
    const readQuad = timings.refined ? cand.quad.map(([x, y]) => ({ x, y })) : quad;
    const prevGuess = guessed;
    const verifying = !!guessed && !guessed.verified && !nearEdge;
    if (verifying) timings.guess_verify = 1;
    // Only a regular portrait, primary, decoded Auto frame can propose a
    // deferral. Protect potential art-box quads, outline retries, and all
    // carried/pending evidence. No settle window, no cross-frame OCR votes.
    const freshTitle = requireStill && Number.isSafeInteger(frameId) && !sourceSwitch && box[3] > box[2] &&
      !outlineOnly && !nearEdge && !carried && !guessed && !evidence && !lastDeferred && !env.titleGate;
    let result = await readCard(rgba, w, h, m, timings, prior, requireStill && !lastDeferred && !verifying, nearEdge, readQuad, requireStill && frameId != null, verifying, freshTitle);
    // The corner model's quad gave no title: try the outer-paper outline of
    // the same frame once (outline.mjs). Never on a near-edge card, never
    // over a read that named a card, and only an outline clearly larger than
    // the quad and around it (an art-only box). The outline read is a whole
    // new read of this frame by the same rules; if it names no card either,
    // the first result stands.
    if (!outlineOnly && !result.ok && !result.title && !result.fresh_title_retry && !result.near_edge_partial && !nearEdge && env.paperOutline !== false && small) {
      const to = now();
      const o = outlineCandidate(small, smallChannels, w, h, readQuad);
      if (o) {
        const mo = cardToFrame(padQuad(o));
        if (titleSharpness(rgba, w, h, mo) >= TITLE_SHARP_FLOOR) {
          const t2 = {};
          const r2 = await readCard(rgba, w, h, mo, t2, prior, requireStill && !lastDeferred && !verifying, false, o, requireStill && frameId != null, verifying);
          if (r2.ok || r2.title) {
            result = r2; Object.assign(timings, t2); cand.quad = o.map(p => [p.x, p.y]); cand.outline = 1; timings.outline = 'used';
          } else timings.outline = 'tried';
        } else timings.outline = 'blurry';
      }
      timings.outline_ms = Math.round(now() - to);
    }
    // An outline-only card that names nothing was never a card: same answer
    // as before the outline existed ('no card').
    if (outlineOnly === true && !result.ok && !result.title) {
      lastQuad = null; stillRun = 0; lastDeferred = false; lastFrameId = null; tracked = null; guessed = null; evidence = null; stampPres = null;
      return { ...base, candidates: [], timings: { detect_ms: timings.detect_ms, outline: 'none', outline_ms: Math.round(now() - t0) } };
    }
    if (outlineOnly === true) { cand.outline = 1; timings.outline = "only"; }
    lastDeferred = !!result.deferred;
    timings.total_ms = Math.round(now() - t0);
    timings.rec_calls = env.stats.recCalls - recBefore;
    readSince = timings.rec_calls > 0;
    if (prior) timings.pooled_frames = prior.frames.length;
    // The answer filter (#179 B1): state below follows readCard's own result
    // exactly as main's does; only the emitted answer may be withheld.
    let emitted = codeDigitFilter(env.index, result);
    // Store only this observation. A pooled picker contains earlier frames
    // in its diagnostic footer; recycling it would manufacture extra votes.
    const pf = result[PROOF];
    const frameRaws = pf?.frames?.at(-1) ?? pf?.current ?? result.footer_ocr ?? [];
    const sets = observedSets(env.index, [...frameRaws, ...(timings.retro_raw || []), ...(timings.variant_raw ? [timings.variant_raw] : [])]);
    const history = prior && prior.name === result.title ? prior : null;
    const priorSets = history?.setFrames || [];
    // A rejected proof is negative evidence, not a successful read. Keep the
    // contradictory fields for this presentation even as weak votes rotate out.
    let vetoSets = history?.vetoSets || [], vetoNums = history?.vetoNums || [];
    const pi = result._pi ?? pf?.group[0];
    let proofConflict = false;
    if (pi != null && !result.guess && !TITLE_PROVEN.has(result.via)) {
      const ix = env.index, { set, num } = ix.phys[pi];
      const seenSets = [...sets, ...priorSets.flat(), ...vetoSets];
      const foreign = seenSets.some(code => code !== set);
      // An exact pair can win the resolver's first pass before it examines
      // N/T or repeated-number evidence. Check that evidence on every exit,
      // including pooled votes, stamped rows and narrowed footer pickers.
      const numbers = new Set([...observedCollectors(scopeDigitCodes(ix, result.title), pf?.frames?.flat() || pf?.raws || frameRaws),
        ...(history?.heldFrames || []).flat(), ...(history?.numFrames || []).flat(), ...vetoNums]);
      const seenNums = ix.byTitle[result.title].map(o => ix.phys[o].num).filter(n => numbers.has(n));
      const opposed = seenNums.some(n => n !== num);
      if (foreign || opposed) {
        proofConflict = true;
        if (foreign) vetoSets = [...new Set(seenSets)];
        if (opposed) vetoNums = [...new Set(seenNums)];
        emitted = { number: 1, ok: false, retry: true, error: 'exact printing not resolved', title: result.title,
          footer_ocr: result.footer_ocr, title_raw: result.title_raw, footer_stage: result.footer_stage, blocked_via: result.via || 'stamp wait',
          set_conflict: foreign || undefined, collector_conflict: opposed || undefined,
          stamp_wait: result.stamp_wait, code_digits: emitted.code_digits };
        if (stampPres) stampPres.confirm = null;
      }
    }
    emitted = guardFooterTwins(env.index, emitted);
    base.results.push(emitted);
    // Only a title-proven answer is carried: a card swapped for a same-art
    // reprint between two frames at the same spot is invisible to tracking,
    // so a printing that needed its footer is re-read every time.
    if (nearEdge) { evidence = null; tracked = null; guessed = null; stampPres = null; }
    else if (result.ok && !proofConflict) {
      evidence = !emitted.ok && (vetoSets.length || vetoNums.length) ? history : null;
      tracked = emitted.ok && TITLE_PROVEN.has(result.via) ? { sig, coarse: coarseSig, result, pi: result._pi } : null;
      // A guess: verify once with every stage unless this read already ran
      // them (a verify pass, or a guess made after the full cascade).
      // A verified guess stays verified while the same card is re-guessed
      // the same way on fresh first looks (no second full cascade).
      const again = !!prevGuess?.verified && prevGuess.result.title === result.title && prevGuess.result.scryfallId === result.scryfallId;
      // A verify pass whose proof was withheld (code digits) proved nothing
      // the user saw: the guess stays pending and is verified again.
      if (emitted !== result && verifying) guessed = prevGuess;
      else guessed = result.guess ? { sig, coarse: coarseSig, result, verified: verifying || !result.guess_first || again } : null;
    }
    // A verify read with a title is consumed here exactly as on main (its
    // reads are never pooled). It counts as verified only when readCard
    // reports the cascade ran to its end (cascadeDone: every stage, a
    // picker, or main's stamp wait) AND its answer was emitted: a skipped
    // off-frame stage (#179 review R1-B4) or a withheld code-digit answer
    // (R3-B4) keeps the guess pending.
    else if (verifying && result.title && !proofConflict) { if (cascadeDone(result) && emitted === result) guessed = { ...guessed, verified: true }; }
    else if (result.title && (result.footer_ocr?.length || result.deferred || result.held?.length || sets.length || vetoSets.length || vetoNums.length)) {
      // Validated old-frame numbers are stored per frame, aligned with the
      // frames window, so they expire with their own frame (review R3-S1)
      // and are kept even when the frame read no other footer text (R3-B1).
      const keep = history?.frames || [];
      const keepHeld = history?.heldFrames || [];
      // Vetoed reads may contradict; they must never supply positive votes.
      const numbers = observedCollectors(scopeDigitCodes(env.index, result.title), frameRaws);
      evidence = { sig, name: result.title, frames: [...keep, proofConflict ? [] : frameRaws].slice(-EVIDENCE_KEEP), vetoSets, vetoNums,
        numFrames: [...(history?.numFrames || []), numbers].slice(-EVIDENCE_KEEP),
        heldFrames: [...keepHeld, result.held || []].slice(-EVIDENCE_KEEP), setFrames: [...priorSets, sets].slice(-EVIDENCE_KEEP), age: 0,
        deferred: !!result.deferred || !!history?.deferred,
        rescued: !!result.rescued || !!history?.rescued };
    }
    return base;
  }

  // Does THIS frame re-establish the carried identity? Never a partial
  // batch: every strip must lie in the frame.
  //  - Title batch (TITLE_FIRST, one call): at least one confident read names
  //    exactly the carried title (a clipped fragment another title's tail
  //    matches as well does not count), no read names another card, and no
  //    confident non-type line naming nothing contradicts it (readCard's
  //    title proof).
  //  - A printing proven by its printed alias ('unique printed title') needs
  //    that alias again: every read naming the title must resolve, through
  //    printedWitness, to the same printing (the ordinary title of another
  //    printing at the same spot is not it; review R1-B3).
  async function confirmCarried(rgba, w, h, m, carried) {
    const title = carried.result.title, pi = carried.pi;
    if (!title || !(pi >= 0) || !TITLE_FIRST.every(r => stripInFrame(m, r, w, h))) return false;
    const reads = await recognize(env, TITLE_FIRST.map(r => sampleStrip(rgba, w, h, m, r[0], r[1], r[2], r[3])));
    const ix = env.index;
    const alias = carried.result.via === 'unique printed title';
    let named = false;
    for (const r of reads) {
      if (!r?.text || r.conf < TITLE_CONF) continue;
      const found = findCardByOcr(ix, r.text);
      if (found.name) {
        if (found.name !== title) return false;
        if (found.score < 1 && clippedAmbiguous(ix, r.text, found.name)) continue;
        if (alias && printedWitness(ix, r.text, title) !== pi) return false;
        named = true;
        continue;
      }
      const flat = normName(r.text).replace(/ /g, '');
      if (r.conf >= TITLE_PROOF_CONF && flat.length >= 6 && !TYPE_LINE_START.test(flat) && !titleCompatible(ix, title, r.text)) return false;
    }
    return named;
  }

  async function readCard(rgba, w, h, m, timings, prior = null, auto = false, nearEdge = false, quad = null, autoMode = auto, verify = false, freshTitle = false) {
    const tA = now();
    // A strip that reaches off-frame would be read from clamped, repeated
    // edge pixels. The stage is re-projected with the offending side's
    // padding shrunk (PAD_SHRINK, guarded by coversStage) until every strip
    // fits; if none does, the whole stage is skipped (never a partial stage)
    // and the card fails this frame. The FIRST skipped stage is reported.
    // Near-edge cards only: this restores main's behaviour (#179 B4, the
    // all-quads check, was reverted in R15). A quad inside the 1% band still
    // samples clamped (repeated edge-row) pixels where its padding margin
    // leaves the frame; that can in principle change a read (review R15 built
    // a pixel-sensitive counterexample), exactly as on main. The all-quads
    // check is not the fix for it: on the saved frames it cost 35 correct
    // cold reads (Hamletback Goliath JMP 332, Command Tower CMR 479, ...:
    // cards filling a small frame, title stage skipped whole) and changed no
    // identity anywhere. Outline quads still require the padded footprint in
    // frame (outlineCandidate).
    let truncated = false;
    const fitted = [];
    const stripsIn = (mm, rs) => rs.every(r => stripInFrame(mm, r, w, h));
    const strips = (rs, stage) => {
      let mm = m;
      if (nearEdge && !stripsIn(mm, rs)) {
        const off = rs.map((r, i) => (stripInFrame(m, r, w, h) ? -1 : i)).filter(i => i >= 0);
        mm = null;
        if (quad) {
          // One side first (the one at the edge), then both; mildest first.
          const P = SERVER_PAD;
          outer: for (const k of env.padShrink || PAD_SHRINK) {
            for (const [pad, side] of [[{ ...P, t: P.t * k }, 't'], [{ ...P, b: P.b * k }, 'b'], [{ ...P, t: P.t * k, b: P.b * k }, 'tb'],
              [{ ...P, l: P.l * k, r: P.r * k }, 'lr'], [{ l: P.l * k, r: P.r * k, t: P.t * k, b: P.b * k }, 'all']]) {
              if (!coversStage(rs, pad)) continue;
              const c = cardToFrame(padQuad(quad, pad));
              if (stripsIn(c, rs)) { mm = c; fitted.push([stage, side, k]); timings.pad_fit = fitted; break outer; }
            }
          }
        }
        if (!mm) {
          if (!truncated) truncated = { stage, off };
          else (truncated.also ||= []).push(stage);
          return [];
        }
      }
      return rs.map(r => sampleStrip(rgba, w, h, mm, r[0], r[1], r[2], r[3]));
    };
    const cands = [];
    // Every title read, accepted or not, for scan telemetry: a failed title
    // otherwise leaves no trace of what the recognizer actually saw.
    const titleRaw = [];
    // `joined` reads (two-line joins) are candidates only: a join of the
    // wrong band pair ('the Clouds' + 'Legendary Land') proves nothing.
    const consider = (reads, batch, joined = false) => {
      for (const r of reads) {
        if (!r) continue;
        if (r?.text && titleRaw.length < 8) titleRaw.push([r.text.slice(0, 60), Math.round(r.conf * 100) / 100, batch]);
        if (!r.text || r.conf < TITLE_CONF) continue;
        // A type line caught by a title strip ('Summon Elemental4' under
        // Mulldrifter, 'instantClaim' on a Zeta Nature's Claim, telemetry
        // sc3zv9p4-1196/1105) is not a title line and proves nothing either way.
        // Only a confident line that names NO card vetoes: a line naming
        // another card is that card's own title (a pile: 'Digsite Conservator'
        // peeking above Gishath) and competes as a candidate, as before.
        const flatText = normName(r.text).replace(/ /g, '');
        const found = findCardByOcr(env.index, r.text);
        if (!found.name && !joined && r.conf >= TITLE_PROOF_CONF && flatText.length >= 6 && !TYPE_LINE_START.test(flatText)) strongTitle.push(r.text);
        if (!found.name) continue;
        // A clipped fragment ('ulldriter') never unlocks a nearest name that
        // another title's tail matches as well (Hulldrifter / Mulldrifter).
        if (found.score < 1 && clippedAmbiguous(env.index, r.text, found.name)) { timings.title_clipped = 1; continue; }
        cands.push({ score: found.score, conf: r.conf, name: found.name, raw: r.text });
      }
    };
    // Title proof: every confident line read on this frame must be compatible
    // with the name. 'the Cloudse in' matched the alias The Cloudsea Djinn
    // (Nyxbloom Ancient) while the same frame read 'Oboro, Palace in' at 1.0:
    // such a name is dropped before ANY exit (unique title, printed alias,
    // footer, guess); the ordered two-line read of this frame may still name
    // the card, otherwise the frame abstains.
    const strongTitle = [];
    const proveTitles = () => {
      const keep = cands.filter(c => strongTitle.every(t => titleCompatible(env.index, c.name, t)));
      if (keep.length < cands.length) { timings.title_conflict = 1; cands.length = 0; cands.push(...keep); }
    };
    const t1 = strips(TITLE_FIRST, 'title1');
    const titleRange = t1.map(s => s.range);
    if (titleRange.length) timings.title_range = titleRange;
    const firstReads = await recognize(env, t1);
    consider(firstReads, 1);
    // The tighter crops rescue weak or partial reads. An exact, high-confidence
    // match of a full index name needs no rescue: skip the second recognizer
    // call. This only selects the TITLE; printings still need their proof.
    const exact = cands.length > 0 && cands.every(c => c.score === 1 && c.conf >= TITLE_EXACT_CONF && c.name === cands[0].name);
    const flat = flatTitleCrops(cands, titleRange);
    if (flat) timings.title_flat = 1;
    // Full title on the first read: a frame the one-line strips did not name
    // reads three ordered line bands in the same pass (one more recognizer
    // call). They are NOT merged into the tight batch: a different batch
    // changes the recognizer's padding and so its reads of the tight strips
    // (full-corpus replay: Yuriko lost its title that way).
    let tightReads = null;
    if (flat && env.titleGate) timings.title_gated = 1;
    else if (!exact && (!cands.length || Math.max(...cands.map(c => c.name.length)) < 12)) {
      tightReads = await recognize(env, strips(TITLE_TIGHT, 'title2'));
      consider(tightReads, 2);
    }
    proveTitles();
    // A blank first batch alone is NOT evidence that the crop is useless:
    // real cards often first read cleanly on the tight batch. Only propose
    // skipping the final wrapped-title batch after *both* were pure noise.
    const followup = freshTitle && freshTitleDebt !== null;
    if (followup) {
      timings.title_fresh = { decision: 'followup', from: freshTitleDebt };
      freshTitleDebt = null;
    }
    if (!cands.length && !truncated) {
      if (freshTitle && !followup && tightReads && titleNoiseOnly(firstReads) && titleNoiseOnly(tightReads)) {
        freshTitleDebt = curFrameId;
        timings.title_fresh = { decision: 'shadow' };
        // Replay injection ONLY. Production does not set this: a single
        // image/log cannot tell us what the next decoded frame would read.
        if (env.replayFreshTitle === true) {
          timings.title_fresh.decision = 'deferred';
          timings.title_ms = Math.round(now() - tA);
          return { number: 1, ok: false, retry: true, fresh_title_retry: true, error: 'no confident card title', title: null, ocr: [], title_raw: titleRaw };
        }
      }
      const start = now();
      const lines = strips(TWO_LINE_TITLE_BANDS, 'title3');
      const lineReads = lines.length === TWO_LINE_TITLE_BANDS.length && await recognize(env, lines);
      if (lineReads) {
        for (const r of lineReads) if (r?.text && titleRaw.length < 10) titleRaw.push([r.text.slice(0, 60), Math.round(r.conf * 100) / 100, 3]);
        const joined = [];
        for (let i = 0; i + 1 < lineReads.length; i++) joined.push(...joinTitleVariants(lineReads.slice(i, i + 2)));
        if (joined.length) { timings.title_two_line = 1; for (const j of joined) consider([j], 3, true); proveTitles(); }
        if (timings.title_fresh) Object.assign(timings.title_fresh, { rescue_ms: Math.round(now() - start), named: cands.length > 0 });
      }
    }
    timings.title_ms = Math.round(now() - tA);
    const titleReads = cands.map(c => c.raw);
    const partial = (extra = {}) => ({ number: 1, ok: false, retry: true, error: 'card too close to the frame edge', near_edge_partial: truncated, title: null, ocr: titleReads, title_raw: titleRaw, ...extra });
    if (truncated) return partial();
    if (!cands.length) {
      return { number: 1, ok: false, retry: true, error: 'no confident card title', title: null, ocr: titleReads, title_raw: titleRaw };
    }
    cands.sort((a, b) => b.score - a.score || b.conf - a.conf || (a.name < b.name ? 1 : -1));
    const { name, raw, score } = cands[0];
    const ix = env.index;
    const done = (pi, via, footer, stage = -1) => {
      const p = ix.printings[pi];
      timings.footer_ms = Math.round(now() - tA) - timings.title_ms;
      const r = { number: 1, ok: true, scryfallId: p[0], set: p[1], num: p[2], title: name, title_score: score, via, footer_stage: stage, footer_ocr: footer, title_raw: titleRaw, alts: (ix.byTitle[name] || []).length };
      // The printing index, for confirmCarried; not enumerable, so it never
      // reaches telemetry or the worker message.
      Object.defineProperty(r, '_pi', { value: pi, enumerable: false });
      return r;
    };
    // Title proven, printing not split by the footer: guess it (guess.mjs)
    // instead of a picker. Only with opts.guess; `first` = the cheap first
    // look, where only a guess with a basis (footer hint, scan context, or a
    // single regular original) is made and anything weaker keeps the cascade.
    const guessed = (cands, via, footer, stage, first = false) => {
      if (!curGuess || !cands?.length) return null;
      const g = guessPrinting(ix, cands, { footer, sets: curGuess.sets });
      if (!g || (first && !g.sure)) return null;
      const r = done(g.pi, `${via} + guess`, footer, stage);
      timings.guess = g.guess;
      return { ...r, guess: g.guess, guess_of: cands.length, guess_first: first || undefined };
    };
    // A proven PHYSICAL footer: one printing -> done. Several printings with
    // that footer (a reprint sheet such as The List / MB2 next to its
    // original) -> the footer cannot decide, and no later footer stage can
    // either. The cascade stops; with opts.guess the printing is guessed from
    // the scan context (guess.mjs), else the user picks.
    // The List / MB2 stamp (stamp.mjs), read at most once per frame and only
    // for a title with a reprint-sheet printing. A PRESENT stamp is evidence
    // on one frame. A stamp that is not seen may be covered, glared or outside
    // the crop (review R1-B1), so plain 'absent' never selects anything; only
    // the guarded two-frame 'clear absent' rule in settle() may pick the original.
    let stamp, stampObs;
    const listStamp = () => {
      if (stamp !== undefined) return stamp;
      stamp = null;
      if (env.listStamp === false || !quad) return stamp;
      const mq = cardToFrame(quad);
      if (!stripInFrame(mq, STAMP_RECT, w, h)) return stamp;
      const ts = now();
      const st = (env.stampReader || readListStamp)(rgba, w, h, mq, { wide: env.stampAbsentPick === true });
      const strong = st.verdict === 'present' && st.ncc >= STAMP_SOLO.ncc && st.contrast >= STAMP_SOLO.contrast;
      const clearAbsent = !strong && stampClearAbsent(st);
      stamp = { ...st, present: strong, clearAbsent };
      stampObs = clearAbsent ? 'ca' : 'x';
      if (!clearAbsent) (stampPres ||= {}).veto = true;
      timings.stamp = { v: st.verdict, strong, ca: clearAbsent || undefined, w: st.wide ? [Math.round(st.wide.ncc * 100) / 100, Math.round(st.wide.contrast * 100) / 100] : undefined, o: st.occl ? [st.occl.skin, st.occl.glare] : undefined, ncc: Math.round(st.ncc * 100) / 100, c: Math.round(st.contrast * 100) / 100, s: st.sharp, ms: Math.round(now() - ts) };
      return stamp;
    };
    const ph = ix.phys;
    const sheetOf = (g) => g.filter(o => ph[o].sheet);
    // Footer twins (an original and its reprint-sheet copy) with a strong
    // present stamp: the sheet printing, if the group has exactly one.
    // Every answer settled from a footer group carries how that group was
    // proved (`proof`), for codeDigitFilter in read().
    const settle = (group, via, footer, stage = -1, own = false, proof = null) => tagProof(settleGroup(group, via, footer, stage, own), proof);
    const settleGroup = (group, via, footer, stage, own) => {
      if (group.length === 1) return done(group[0], via, footer, stage);
      const sheet = sheetOf(group);
      if (sheet.length === 1 && sheet.length < group.length && listStamp()?.present) return done(sheet[0], `${via} + list stamp`, footer, stage);
      // OFF by default (env.stampAbsentPick === true enables it; shadow
      // telemetry records ca / wide / occluder scores either way). 2026-10-23
      // calibration: a quad fitted 4% off (cards in a pile) puts a REAL stamp
      // outside the search window, so a List card scores 'clear absent'
      // (Predatory Nightstalker plst VMA-134: 0.29 / 0.29, sharp 94), while the
      // wide +-30 px search that catches it also rejects every unstamped SOS
      // original (collector glyphs score 0.47 / 0.64). No threshold separates
      // them yet; the picker stays until stamp registration is verified.
      // A CLEARLY absent stamp (stamp.mjs stampClearAbsent) may pick the
      // original, never on one frame: a finger or glare over the corner also
      // hides the stamp. Only when the footer has already narrowed the card to
      // exactly {original, its one plst twin}, the title has no printing from
      // a set that stamps under its own numbering, the card is not near the
      // frame edge, and two DISTINCT auto frames of this same card in
      // continuous view (pooled evidence, same reset rules) both read clear
      // absent with no other stamp verdict in between. The first such frame
      // defers (no server, no picker); anything else is the picker.
      const orig = group.filter(o => !ph[o].sheet);
      const titleOwn = (ix.byTitle[name] || []).some(o => STAMP_OWN_NUMBERING.has(ix.printings[o][1]));
      const same = prior && prior.name === name;
      const conf = stampPres?.confirm;
      // Copyright-line (retro) proofs carry no set code and stay with the picker.
      // Main's parse (the cascade is main's); `clean` = the same proof with
      // set-code tokens left out, recorded for codeDigitFilter (#179 B1).
      const ownProof = (clean = false) => {
        if (!own || orig.length !== 1) return false;
        const p = ix.printings[orig[0]];
        // clean: the answer filter's own evidence check (proofCodes +
        // blankCodes, review R14-S2), so frame one's flag is as strict as
        // the check that governs emission.
        const cix = clean ? scopeDigitCodes(ix, name) : null;
        const codes = clean ? proofCodes(cix, footer, group) : [];
        const fr = codes.length ? footer.map(r => blankCodes(r, codes)) : footer;
        const nums = new Set([...footerNumbers(fr, cix), ...strongNumbers(fr, cix).keys()].map(normalizeCollector));
        return footerCodes(ix, footer).includes(p[1]) && nums.has(ph[orig[0]].num);
      };
      if (env.stampAbsentPick === true && autoMode && curFrameId != null && !nearEdge && group.length === 2 && sheet.length === 1 && orig.length === 1 && !titleOwn
        && !stampPres?.veto && (!conf || (conf.name === name && conf.pick === orig[0]))
        && ownProof() && listStamp()?.clearAbsent && !stampPres?.veto) {
        if (conf && same && conf.frameId !== curFrameId) {
          timings.stamp_absent_frames = 2;
          // Both confirming frames must prove the original without set-code
          // digits for the pick to be emitted.
          return hidden(done(orig[0], `${via} + no list stamp`, footer, stage), OWN_CLEAN, !!conf.clean && ownProof(true));
        }
        (stampPres ||= {}).confirm = { name, pick: orig[0], frameId: curFrameId, src: typeof curFrameId, clean: ownProof(true) };
        // First clear-absent frame: wait for a second distinct frame. Not
        // 'deferred' (that flag skips deep footer stages on the next frame,
        // review S1); stamp_wait only keeps the server out. The escape picker
        // (FastScanner SHEET_ESCAPE) offers this pair, not the whole title.
        timings.footer_ms = Math.round(now() - tA) - timings.title_ms;
        const pair = group.map(g => { const p = ix.printings[g]; return { scryfallId: p[0], set: p[1], num: p[2] }; });
        // As on main, a verify pass that ends in this wait counts (markDone).
        return markDone({ number: 1, ok: false, retry: true, error: 'exact printing not resolved', stamp_wait: true, sheet_like: true, title_choices: pair,
          title: name, title_score: score, footer_ocr: footer, title_raw: titleRaw, stamp_obs: stampObs, absent_pick: orig[0],
          held: held.length ? held : undefined, rescued: rescued || undefined });
      }
      const gp = guessed(group, via, footer, stage);
      if (gp) return gp;
      timings.footer_ms = Math.round(now() - tA) - timings.title_ms;
      return markDone({ number: 1, ok: false, retry: false, error: 'printing needs a choice', via, footer_stage: stage, stamp_obs: stampObs,
        choices: group.map(g => { const p = ix.printings[g]; return { scryfallId: p[0], set: p[1], num: p[2] }; }),
        title: name, title_score: score, footer_ocr: footer, title_raw: titleRaw });
    };
    let pi = uniqueTitlePrinting(ix, name);
    if (pi != null) return done(pi, 'unique physical printing', []);
    pi = printedWitness(ix, raw, name);
    // A printed alias unique to one printing still shares that printing's
    // physical footer with any reprint-sheet twin (R1-B2: 'Leotau Grizalho'
    // ARB 69 / plst ARB-69): only the footer cascade (and the user) decide.
    if (pi != null && physicalTwins(ix, name, pi).length === 1 && cands.every(c => c.name === name && printedWitness(ix, c.raw, name) === pi)) return done(pi, 'unique printed title', []);

    const raws = [];
    const held = [];   // validated old-frame collector numbers read THIS frame
    let rescued = false;
    const pooled = prior && prior.name === name ? prior.frames : null;
    // Earlier frames of this same tracked card (inside the evidence window)
    // keep vetoing: a number validated on its copyright line a moment ago
    // still contradicts any other footer read now (review R3).
    const priorHeld = pooled ? [...new Set((prior.heldFrames || []).flat())] : [];
    const veto = () => [...new Set([...held, ...priorHeld])];
    // Evidence pooled from a deferred frame only saw the first footer batch.
    // Pooling it must not settle the printing before this frame has run the
    // stages that frame skipped (wide can disambiguate what narrow misread).
    // v1's last stage (retro): a deferred frame's pooled evidence may settle
    // the printing there exactly as in v1, before the added rescue stage
    // (review R3-S2). Rescue is appended after it and never moves this line.
    const stageList = env.footerStages || FOOTER_STAGES;
    const lastStage = stageList.includes('rescue') ? stageList.indexOf('rescue') - 1 : stageList.length - 1;
    const tryPooled = (si) => {
      if (!pooled || !raws.length) return null;
      if (prior.deferred && si < lastStage) return null;
      const frames = [...pooled, raws];
      const all = frames.flat();
      let g = resolveFooterGroup(ix, name, footerCodes(ix, all), footerNumbersPadded(all), strongNumbers(all));
      let kind = 'footer';
      if (g == null) { g = voteFooterGroup(ix, name, frames); kind = 'vote'; }
      // Rescue reads (this frame or a pooled one) never prove a printing that
      // another strong number on these frames contradicts.
      const hold = veto();
      if (g != null && (rescued || prior.rescued || hold.length) && strongConflict(ix, name, g[0], all, hold)) { timings.rescue_conflict = 1; g = null; }
      if (!g) return null;
      const proof = { kind, raws: all, frames, group: g };
      if (!currentWitness(ix, name, g, kind, frames)) {
        // Keep an existing code-digit veto terminal: it must not unlock a
        // different printing at a later stage just because it is stale too.
        const check = codeDigitFilter(ix, tagProof({ ok: true, title: name }, proof));
        if (!check.code_digits) return null;
        return { ...check, footer_ocr: raws, title_raw: titleRaw, footer_stage: si, blocked_via: 'title+collector (multi-frame)' };
      }
      return settle(g, 'title+collector (multi-frame)', all, si, false, proof);
    };
    // The copyright-line (retro) stage, callable early for reprint-sheet
    // titles on the first look (see below) and in its normal place.
    let retroDone = false;
    const retroStage = async (si) => {
      retroDone = true;
      const reads = await recognize(env, strips(RETRO_ROWS.map(y => [0.35, 0.95, y, y + 0.025]), 'retro'));
      if (truncated) return null;
      const totals = new Map(), provTotals = new Map(), provTexts = [];
      const retroRaw = [];
      reads.forEach((r, ri) => {
        if (!r.text || r.conf < RETRO_CONF || COPYRIGHT_FRAGMENT.test(r.text)) return;
        const n0 = retroLineNumber(r.text);
        const n = n0 && normalizeCollector(n0);   // '050/249' -> 50 (R2-NEW-S1)
        if (n) { totals.set(n, Math.max(totals.get(n) || 0, retroLineTotal(r.text))); if (!held.includes(n)) held.push(n); }
        // The numbers whose own token is not a set code's digits (#179 B1),
        // for the answer filter (codeDigitFilter); the cascade is unchanged.
        if (n && retroProvable(scopeDigitCodes(ix, name), r.text)) { provTotals.set(n, Math.max(provTotals.get(n) || 0, retroLineTotal(r.text))); provTexts.push({ text: r.text, n, total: retroLineTotal(r.text) }); }
        if (ri < RETRO_LEGACY_ROWS) raws.push(r.text); else retroRaw.push(r.text);
      });
      if (retroRaw.length) timings.retro_raw = retroRaw;
      const nums = [...totals.keys()];
      if (nums.length) {
        // Two different trailing numbers is ambiguity (resolveFooterGroup
        // returns null for two physical footers). N/T carries its total.
        let g = resolveFooterGroup(ix, name, [], nums, totals);
        // Always guarded: retro reads join everything earlier stages read,
        // and every validated retro number (also one its total filtered
        // out) vetoes any other footer.
        if (g != null && strongConflict(ix, name, g[0], raws, veto())) { timings.rescue_conflict = 1; g = null; }
        if (g != null) return settle(g, 'title+collector (retro frame)', raws, si, false, { kind: 'retro', totals: provTotals, texts: provTexts, group: g });
      }
      return null;
    };
    // A title with a reprint-sheet or Mystery Booster printing (plst '<SET>-N',
    // or a set that stamps under its own numbering such as mb2).
    const zetaTitle = (ix.byTitle[name] || []).some(o => ZETA_FOOTER_SETS.has(ix.printings[o][1]));
    const sheetLike = (ix.byTitle[name] || []).some(o => ph[o].sheet || STAMP_OWN_NUMBERING.has(ix.printings[o][1]));
    // A printing under its own Mystery Booster numbering (mb2 232): its only
    // number is on the copyright line, so that line is the useful read. A
    // List-only title ('<SET>-N') is split by the stamp, not by the number
    // (its copyright number names the original/List twin pair either way).
    const ownNumbered = (ix.byTitle[name] || []).some(o => STAMP_OWN_NUMBERING.has(ix.printings[o][1]));
    // Reprint-sheet titles with a short printing list: hand the caller the
    // full list so it can offer a one-tap picker instead of stalling (the
    // title is proven; only the printing is not). Without opts.guess this is
    // never auto-picked.
    const titleChoices = sheetLike && (ix.byTitle[name] || []).length <= 10
      ? ix.byTitle[name].map(g => { const p = ix.printings[g]; return { scryfallId: p[0], set: p[1], num: p[2] }; }) : undefined;
    for (const [si, stage] of (env.footerStages || FOOTER_STAGES).entries()) {
      // Second look at a reprint-sheet title whose footer rows have shown no
      // digit on any frame: its number can only be on the copyright line
      // (MB2 / 1997-2008 frames). Read that line before tall/wide. Same retro
      // rules and vetoes; on a miss the normal order continues. 2026-10-09
      // CDP bench: Smokestack spent ~0.45 s in tall+wide that never read a
      // digit. Modern footers print digits in these rows, so they keep the
      // v1 order (review R1-B4: Damn drc 89 vs mh2 80). Own-numbered (mb2)
      // titles take it also without a pooled frame: a card that follows a
      // deferred read is read with every stage at once (Smokestack 1.03 s,
      // 5 calls, hand-held 2026-10-09).
      if (si === 1 && !retroDone && (ownNumbered || (sheetLike && pooled && ![...pooled.flat(), ...raws].some(t => /\d/.test(t))))) {
        const ri = stageList.indexOf('retro');
        if (ri > 0) {
          timings.retro_early = 1;
          const hit = await retroStage(ri);
          if (truncated) return partial({ title: name, footer_ocr: raws });
          if (hit) return hit;
        }
      }
      if (stage === 'retro') {
        if (retroDone) continue;
        const hit = await retroStage(si);
        if (truncated) return partial({ title: name, footer_ocr: raws });
        if (hit) return hit;
        const pooledHit = tryPooled(si);
        if (pooledHit) return pooledHit;
        continue;
      }
      const rows = stage === 'wide' ? WIDE_ROWS : stage === 'tall' ? TALL_ROWS : stage;
      const x1 = stage === 'wide' ? WIDE_X1 : 0.22;
      const hgt = stage === 'tall' ? TALL_H : si === 0 ? FIRST_H : 0.025;
      const rects = stage === 'rescue' ? RESCUE_RECTS : rows.map(y => [0, x1, y, y + hgt]);
      // Zeta-style footer (title has a printing in a ZETA_FOOTER_SETS set):
      // the first batch also reads a wider number band and a separate
      // code/language band, so 'U 0320' is not clipped to 'U Q2' / '962'.
      const zeta = si === 0 && zetaTitle;
      if (zeta) { rects.push(...ZETA_RECTS); timings.zeta_bands = 1; }
      const reads = await recognize(env, strips(rects, `footer${si}`));
      // Their reads join the same evidence: two different numbers of the
      // title on this frame leave resolveFooterGroup ambiguous (null).
      if (truncated) return partial({ title: name, footer_ocr: raws });
      for (const r of reads) if (r.text && r.conf >= FOOTER_CONF && !COPYRIGHT_FRAGMENT.test(r.text)) raws.push(r.text);
      let g = resolveFooterGroup(ix, name, footerCodes(ix, raws), footerNumbersPadded(raws), strongNumbers(raws));
      // A rescue-stage answer must not contradict ANY strong number read on
      // this frame (R2-#2 replay: rescue read "089/59%" -> DRC 89 while the
      // first batch read "080/505", the real MH2 80, dropped only by its set
      // total check). Conflicting evidence means ambiguity, not a pick.
      // Holds for every later stage too: the rescue reads stay in raws.
      if (stage === 'rescue' || stage === 'tall') rescued = true;
      if (g != null && (rescued || held.length || priorHeld.length) && strongConflict(ix, name, g[0], raws, veto())) { timings.rescue_conflict = 1; g = null; }
      if (g != null) {
        const proof = { kind: 'footer', raws: [...raws], group: g };
        if (si === 0 && !nearEdge && !pooled && !curGuess) {
          const plan = planWordCheck(ix, g, reads, rects);
          if (plan && stripsIn(m, plan.rects) && !strongConflict(ix, name, g[0], raws)) {
            const wide = await recognize(env, strips(plan.rects, 'word_check'));
            timings.word_check = wide.map(r => r.text);
            if (confirmWordCheck(ix, name, g, plan, wide)) {
              proof.current = [...raws.filter(r => r.trim().toLowerCase() !== plan.code), ...wide.map(r => r.text)];
            }
          }
        }
        return settle(g, 'title+set+collector', raws, si, true, proof);
      }
      const pooledHit = tryPooled(si);
      if (pooledHit) return pooledHit;
      // Title + strong stamp after the first footer batch did not resolve:
      // the title's single reprint-sheet printing, without the deep (old
      // frame) stages. Only when nothing read so far points elsewhere: no
      // number this frame or a pooled frame read names another printing's
      // footer, and no validated copyright-line number (review R1-B3). A
      // printing that carries the stamp under its own numbering (cmb1 97 vs
      // plst MKM-170, R1-B2) prints a different number, which the first
      // batch reads on those modern frames; then this exit stays closed.
      if (si === 0) {
        const pool = ix.byTitle[name] || [];
        const sheet = sheetOf(pool);
        // Every OTHER printing of the title must be one that cannot carry the
        // stamp: products that stamp cards under their own numbering
        // (playtest cmb1/cmb2, ulst, mb2, mbc; review R1-B2) close the exit.
        const stampable = pool.some(o => o !== sheet[0] && STAMP_OWN_NUMBERING.has(ix.printings[o][1]));
        if (sheet.length === 1 && !stampable && listStamp()?.present) {
          const all = pooled ? [...pooled.flat(), ...raws] : raws;
          const mine = ph[sheet[0]];
          const nums = new Set([...footerNumbers(all), ...strongNumbers(all).keys()].map(normalizeCollector));
          const other = pool.some(o => o !== sheet[0] && nums.has(ph[o].num) && ph[o].num !== mine.num);
          const held2 = veto();
          if (!other && !held2.some(n => n !== mine.num) && !strongConflict(ix, name, sheet[0], all, held2)) return done(sheet[0], 'title + list stamp', all, si);
          timings.stamp_blocked = 1;
        }
      }
      // Auto, first look at this card: the deep stages (wide, retro) cost
      // ~0.9 s and on a frame this fresh usually fail too (Windows telemetry:
      // Refute Destiny, Marwyn). Stop here; this frame's footer reads are
      // pooled, and the next still frame of the same card continues with them
      // and runs every stage.
      // First look with a guess allowed: the footer could not split the
      // title's printings, so guess now instead of looping (Brent,
      // 2026-10-24: < 1 s per card). Not over a strong List stamp (that
      // card's own stamp exit above decides), and only a guess with a basis.
      // The title must clear the bar a unique-printing title clears: a title
      // that starts a longer one ('flicker' / 'flickering hound') is never
      // proven by its OCR alone, so it gets no title-only guess either.
      // Not near the frame edge: that read is never cached or verified, so
      // a first-look guess there would never meet the deeper stages (R7).
      if (curGuess && si === 0 && !verify && !nearEdge && !ix.prefixOfLonger?.has(name) && !(sheetLike && listStamp()?.present)) {
        const hold = veto();
        const cands = (ix.byTitle[name] || []).filter(o => !hold.length || hold.includes(ph[o].num));
        const gp = guessed(cands, 'title', pooled ? [...pooled.flat(), ...raws] : raws, si, true);
        if (gp) return gp;
      }
      if (auto && !pooled && si === 0) {
        // env.retroFirst (default on at >= 4 ORT threads, see the worker): a
        // title with an own-numbered (mb2) printing reads its copyright line on
        // the first look. Not List-only titles: 2026-10-09 hand-held runs, it
        // cost Fire Servant / Woodland Changeling ~0.25 s per first frame and
        // never proved them (the stamp does).
        // 2026-10-09 CDP bench, 4 threads: Smokestack 1.35 s -> 0.63-0.83 s.
        if (env.retroFirst && ownNumbered && !retroDone) {
          const ri = stageList.indexOf('retro');
          if (ri > 0) {
            timings.retro_first = 1;
            const hit = await retroStage(ri);
            if (truncated) return partial({ title: name, footer_ocr: raws });
            if (hit) return hit;
          }
        }
        timings.footer_ms = Math.round(now() - tA) - timings.title_ms;
        return { number: 1, ok: false, retry: true, error: 'exact printing not resolved', deferred: true, sheet_like: sheetLike || undefined, title_choices: titleChoices, title: name, title_score: score, footer_ocr: raws, title_raw: titleRaw, held: held.length ? held : undefined, stamp_obs: stampObs };
      }
    }
    // After the entire normal cascade, confirm one missing modern footer field.
    const variant = !nearEdge && !curGuess && planVariantFooter(ix, name, raw, raws);
    if (variant) {
      timings.variant_field = variant.field;
      const [read] = await recognize(env, strips([variant.rect], 'variant'));
      if (read?.text && read.conf >= FOOTER_CONF) timings.variant_raw = read.text;
      const all = [...(pooled || []).flat(), ...raws], heldNumbers = veto();
      const group = confirmVariantFooter(ix, name, variant, read, all, heldNumbers);
      if (group) {
        const evidence = [...all, read.text];
        if (!strongConflict(ix, name, group[0], evidence, heldNumbers)) {
          return settle(group, 'title+set+collector (confirmed field)', evidence, stageList.length, false,
            { kind: 'footer', raws: evidence, current: [...raws, read.text], group });
        }
      }
    }
    // Every stage ran and nothing split the printings: guess (fallback
    // allowed), unless a validated copyright-line number contradicts it.
    if (curGuess && !ix.prefixOfLonger?.has(name) && !(sheetLike && listStamp()?.present)) {
      const all = pooled ? [...pooled.flat(), ...raws] : raws;
      const hold = veto();
      const cands = (ix.byTitle[name] || []).filter(o => !hold.length || hold.includes(ph[o].num));
      const gp = guessed(cands, 'title', all, -1);
      if (gp) return gp;
    }
    timings.footer_ms = Math.round(now() - tA) - timings.title_ms;
    return markDone({ number: 1, ok: false, retry: true, error: 'exact printing not resolved', sheet_like: sheetLike || undefined, title_choices: titleChoices, title: name, title_score: score, footer_ocr: raws, title_raw: titleRaw, rescued: rescued || undefined, held: held.length ? held : undefined, stamp_obs: stampObs });
  }

  // Corners only, from the 384px copy. A null here is a definite "no card" and
  // ends tracking exactly as a full read would.
  async function probe(small, smallChannels, w, h, { ownsSmall = false, timings } = {}) {
    const start = timings && now();
    let quad;
    try { quad = await detect(small, smallChannels, w, h); }
    finally { if (timings) timings.probe_detect_ms = Math.round(now() - start); }
    probeOutline = null;
    if (quad) emptyScene = null;
    // No corners: the outer-paper outline of the same 384px copy may still
    // find a card (borderless cream paper the corner model misses). Only a
    // read that then names the card counts; otherwise it stays 'no card'.
    // An unchanged empty scene skips it (outlineOnEmpty, #179).
    if (!quad && env.paperOutline !== false) {
      const t = timings && now(), runs = env.stats.outlineRuns;
      const o = outlineOnEmpty(small, smallChannels, w, h);
      if (timings) {
        timings.probe_outline_ms = Math.round(now() - t); // includes the scene fingerprint
        timings.probe_outline_runs = env.stats.outlineRuns - runs;
      }
      if (o) { quad = o; probeOutline = o; }
    }
    if (!quad) { lastQuad = null; stillRun = 0; lastDeferred = false; lastFrameId = null; tracked = null; guessed = null; evidence = null; stampPres = null; }
    // The worker owns its transferred pixels through read(); other callers
    // may reuse their input, so continue to snapshot borrowed buffers.
    probeSmall = quad && env.paperOutline !== false ? { data: ownsSmall ? small : Uint8ClampedArray.from(small), ch: smallChannels } : null;
    return quad;
  }

  return { read, probe, stats: env.stats, // A new presentation / run: nothing about the last card's footer
    // deferral may make this card skip its cheap first look (review R2-#8).
    reset() { freshTitleDebt = null; lastQuad = null; stillRun = 0; lastDeferred = false; lastFrameId = null; tracked = null; guessed = null; evidence = null; stampPres = null; emptyScene = null; }, // A pending verify survives (it IS a real read); a verified guess is a
    // cached answer and goes, like tracked.
    resetCache() { tracked = null; if (guessed?.verified) guessed = null; } };
}

export { normName };

function now() {
  return typeof performance !== 'undefined' ? performance.now() : Date.now();
}
