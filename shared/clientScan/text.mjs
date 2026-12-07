// Text side of the in-browser card reader: CTC decoding, name matching and
// exact-printing resolution. A line-by-line port of the cardscan sidecar
// (server.py: norm_name, find_card_by_ocr, identify_unique_title_printing,
// identify_unique_ocr_printing, _footer_numbers, _footer_codes,
// _resolve_footer_candidates, the retro trailing-number rule). The rule that
// matters most is carried over unchanged: a result is ONE proven printing or
// nothing — never the most likely printing of a name.

export const NAME_MATCH_MIN = 0.90;

// server.norm_name: NFKD fold, lowercase, non-alphanumerics to single spaces.
export function normName(s) {
  return String(s ?? '').toLowerCase().replace(/\u2019/g, "'")
    .normalize('NFKD').replace(/[\u0300-\u036f]/g, '')
    .replace(/[^a-z0-9]+/g, ' ').trim();
}

export function normalizeCollector(value) {
  const v = String(value ?? '').trim().toLowerCase();
  const m = /^0*(\d+)([a-z]*)$/.exec(v);
  if (!m) return v;
  return (m[1].replace(/^0+/, '') || '0') + m[2];
}

// RapidOCR CTCLabelDecode: argmax per step, drop repeats and blanks (0),
// confidence = mean of the kept steps' max probabilities.
export function ctcDecode(data, steps, classes, chars, batchIndex = 0) {
  let text = '', sum = 0, n = 0, prev = -1;
  const base = batchIndex * steps * classes;
  for (let t = 0; t < steps; t++) {
    const o = base + t * classes;
    let best = 0, bv = data[o];
    for (let k = 1; k < classes; k++) { const v = data[o + k]; if (v > bv) { bv = v; best = k; } }
    if (best !== prev && best !== 0) { text += chars[best]; sum += bv; n++; }
    prev = best;
  }
  return { text, conf: n ? sum / n : 0 };
}

// The model's dictionary as RapidOCR builds it: 'blank' first, ' ' last.
export function buildCharset(dictText) {
  const lines = dictText.split('\n');
  if (lines.length && lines[lines.length - 1] === '') lines.pop();
  return ['', ...lines, ' '];
}

// --- fuzzy name matching ---------------------------------------------------
// rapidfuzz fuzz.ratio = normalized Indel similarity = 2*LCS/(|a|+|b|).
// LCS by the bit-parallel Hyyro/Allison-Dix recurrence, multi-word so long
// titles are exact too. Pattern masks are built once per query.
function patternMasks(q) {
  const words = Math.ceil(q.length / 30) || 1;
  const masks = new Map();
  for (let i = 0; i < q.length; i++) {
    let m = masks.get(q.charCodeAt(i));
    if (!m) { m = new Int32Array(words); masks.set(q.charCodeAt(i), m); }
    m[(i / 30) | 0] |= 1 << (i % 30);
  }
  return { masks, words, len: q.length, zero: new Int32Array(words) };
}

const FULL = (1 << 30) - 1;
function lcs(pm, s, V) {
  const { masks, words, len, zero } = pm;
  for (let k = 0; k < words; k++) V[k] = FULL;
  for (let j = 0; j < s.length; j++) {
    const M = masks.get(s.charCodeAt(j)) || zero;
    let carry = 0, borrow = 0;
    for (let k = 0; k < words; k++) {
      const v = V[k], u = v & M[k];
      let sum = v + u + carry; carry = sum >>> 30; sum &= FULL;
      let diff = v - u - borrow; borrow = diff < 0 ? 1 : 0; diff = (diff + (borrow << 30)) & FULL;
      V[k] = sum | diff;
    }
  }
  let zeros = 0;
  for (let i = 0; i < len; i++) if (!((V[(i / 30) | 0] >>> (i % 30)) & 1)) zeros++;
  return zeros;
}

export function ratio(a, b) {
  if (!a.length && !b.length) return 1;
  const pm = patternMasks(a);
  return (2 * lcs(pm, b, new Int32Array(pm.words))) / (a.length + b.length);
}

// rapidfuzz.process.extract(query, choices, ratio, score_cutoff, limit=2):
// the two best choices at or above the cutoff (0..1 here), ties by index.
export function extractTop2(query, choices, cutoff) {
  const pm = patternMasks(query);
  const V = new Int32Array(pm.words);
  const la = query.length;
  let b1 = -1, s1 = -1, b2 = -1, s2 = -1;
  for (let i = 0; i < choices.length; i++) {
    const c = choices[i];
    const lb = c.length;
    const bound = (2 * Math.min(la, lb)) / (la + lb);
    if (bound < cutoff || bound < s2) continue;
    const r = (2 * lcs(pm, c, V)) / (la + lb);
    if (r < cutoff) continue;
    if (r > s1) { b2 = b1; s2 = s1; b1 = i; s1 = r; } else if (r > s2) { b2 = i; s2 = r; }
  }
  const out = [];
  if (b1 >= 0) out.push([b1, s1]);
  if (b2 >= 0) out.push([b2, s2]);
  return out;
}

// --- the index ---------------------------------------------------------------
// Built by cardscan tools/build_client_index.py from the sidecar's own loaders.
// The 50 English BFZ basic-land scans (250–274 and their catalog `a` rows)
// all print the unsuffixed N/274 L, BFZ. ZEN, for example, really prints `a`.
// This is a catalog key, not an OCR repair. Never use it to choose a printing.
export function bfzBasicFooter(set, num) {
  return set === 'bfz' ? /^(25[0-9]|26[0-9]|27[0-4])a?$/.exec(num)?.[1] : undefined;
}

// Promo-pack and prerelease stamps do not replace the printed set and
// collector line. PFRA 7p / 7s carry FRA 7, not a clipped read of PFRA.
// Use that catalog convention only: e.g. MH2 and 2X2 are not related just
// because codes or digit runs overlap. Preserve face/variant designators.
function indexFooterTwins(printings, sets) {
  const groups = new Map();
  for (const row of printings) {
    const [, set, num] = row;
    const bfz = bfzBasicFooter(set, num);
    if (bfz) {
      const key = `bfz:${bfz}`;
      if (!groups.has(key)) groups.set(key, new Map());
      groups.get(key).set(row[0], row);
      continue;
    }
    if (!set.startsWith('p') || !sets.has(set.slice(1))) continue;
    const stamp = /^(\d+[a-z]?)[ps]([★†]?)$/i.exec(num);
    if (!stamp) continue;
    const key = `${set.slice(1)}:${normalizeCollector(stamp[1])}${stamp[2]}`;
    if (!groups.has(key)) groups.set(key, new Map());
    groups.get(key).set(row[0], row);
  }
  // Attach originals to their stamp families. Consult all catalog rows
  // once, not just the possibly incomplete printed-name projection of a scan.
  for (const row of printings) {
    groups.get(`${row[1]}:${normalizeCollector(row[2])}`)?.set(row[0], row);
  }
  const byId = new Map();
  for (const [key, group] of groups) {
    // A partial catalog cannot prove either member of a known BFZ pair.
    if (group.size < 2 && !bfzBasicFooter(...key.split(':'))) continue;
    const family = [...group.values()];
    for (const id of group.keys()) byId.set(id, family);
  }
  return byId;
}

export function loadIndex(raw) {
  const names = raw.names;
  const nameIx = new Map(names.map((n, i) => [n, i]));
  const canonOf = (i) => raw.canon[i] ?? names[i];
  // Highest plain collector number per set (for the "N/T" total check).
  const setMax = new Map();
  for (const p of raw.printings) {
    if (/^\d+$/.test(p[2])) setMax.set(p[1], Math.max(setMax.get(p[1]) || 0, Number(p[2])));
  }
  const setLookup = new Set(raw.sets);
  // Reprint-sheet numbers naming an original set the index does not hold
  // (digital-only originals: Vintage Masters 'VMA-134', MTGO Masters 'ME4-',
  // Tempest Remastered 'TPR-', ...). The paper List card still prints that
  // set's code and number (2026-10-23: Predatory Nightstalker plst VMA-134
  // read 'VMA·EN' + '134/325' on every frame and never resolved). Those codes
  // join the footer lookup, ranked after every real set; a footer naming one
  // can only be the List printing, since the original was never on paper.
  const sheetOnly = new Set();
  for (const p of raw.printings) {
    const m = p[1] === 'plst' && /^([a-z][a-z0-9]{1,5})-\d/i.exec(String(p[2] ?? ''));
    if (m && !setLookup.has(m[1].toLowerCase())) sheetOnly.add(m[1].toLowerCase());
  }
  const allSets = [...raw.sets, ...sheetOnly];
  for (const c of sheetOnly) setLookup.add(c);
  // Physical footer key per printing (see physicalKey). Data-driven: any
  // reprint-sheet set numbering its cards '<ORIGINAL SET>-<num>' collides
  // with that original automatically, with no per-set code.
  const phys = raw.printings.map(p => physicalKey(p[1], p[2], setLookup));
  for (const [i, p] of raw.printings.entries()) {
    const k = phys[i];
    if (k.set !== p[1] && /^\d+$/.test(k.num)) setMax.set(k.set, Math.max(setMax.get(k.set) || 0, Number(k.num)));
  }
  // Titles that are the start of a longer title ('mind' -> 'mind roots',
  // 'flicker' -> 'flickering hound'). A clipped or half-covered title reads
  // as the shorter card, so such a title never proves a printing alone.
  const sorted = [...names].sort();
  const prefixOfLonger = new Set();
  for (let i = 0; i + 1 < sorted.length; i++) {
    for (let j = i + 1; j < sorted.length && sorted[j].startsWith(sorted[i]); j++) {
      if (sorted[j].length > sorted[i].length) { prefixOfLonger.add(sorted[i]); break; }
    }
  }
  return {
    names, nameIx, canonOf, setMax, phys, prefixOfLonger,
    footerTwins: indexFooterTwins(raw.printings, setLookup),
    excluded: new Set(raw.excluded),
    sets: raw.sets,
    setRank: new Map(allSets.map((c, i) => [c, i])),
    setLookup,
    setLengths: [...new Set(allSets.map(c => c.length))].sort((a, b) => b - a),
    printings: raw.printings,          // [id, set, num]
    byTitle: raw.byTitle,              // normalized title -> printing indices
    uniqueAlias: raw.uniqueAlias,      // canonical norm -> [[alias, printing]]
  };
}

// The footer a printing physically carries. Reprint-sheet sets (The List,
// Mystery Booster 2: Scryfall 'plst', numbers like 'ODY-129') print the
// ORIGINAL card's footer ('129/350'), told apart only by a small symbol in
// the bottom-left corner. So a number '<SET>-<N>' whose prefix is another
// known set code is physically set SET, number N. Everything else is its own
// set and number. Two printings of a title with the same key are a collision
// group: footer OCR can never tell them apart.
export function physicalKey(set, num, setLookup) {
  const m = /^([a-z0-9]{2,6})-0*(\d+[a-z]?)[^a-z0-9]*$/i.exec(String(num ?? ''));
  if (m && m[1].toLowerCase() !== set && setLookup.has(m[1].toLowerCase())) {
    const n = normalizeCollector(m[2]);
    return { set: m[1].toLowerCase(), num: n, raw: n, sheet: true };
  }
  // raw: the number as the resolver always compared it (lowercase, as
  // indexed), so ordinary printings match exactly as before.
  return { set, num: normalizeCollector(num), raw: String(num ?? '').toLowerCase(), sheet: false };
}
const physKeyStr = (k) => `${k.set}:${k.num}`;
// Index objects built by hand (tests) may lack .phys: derive it lazily.
function physOf(ix) {
  if (!ix.phys) {
    const look = ix.setLookup || new Set(ix.sets || []);
    ix.phys = ix.printings.map(p => physicalKey(p[1], p[2], look));
  }
  return ix.phys;
}

// Every printing of `title` whose physical footer equals printing pi's
// (pi included, pool order). Length 1 = the footer alone proves pi.
export function physicalTwins(ix, title, pi) {
  const pool = ix.byTitle[title] || [];
  const ph = physOf(ix);
  const k = physKeyStr(ph[pi]);
  const twins = pool.filter(o => o === pi || physKeyStr(ph[o]) === k);
  return twins.includes(pi) ? twins : [pi, ...twins];
}

// server.find_card_by_ocr (the rapidfuzz branch). Returns the CANONICAL title,
// normalized, or null.
// Bounded memo (R2-#11): a still card is re-read every frame and the same
// noisy title string scans all ~35k names for each query variant again. The
// lookup is a pure function of (index, normalized text, threshold), so the
// memo lives on the index object itself (a new index = a new memo) and only
// caches TEXT -> title lookups, never a printing identity across frames.
const FIND_MEMO_MAX = 512;
export function findCardByOcr(ix, text, threshold = NAME_MATCH_MIN) {
  if (!text) return { name: null, score: 0 };
  const memo = ix.__findMemo || (ix.__findMemo = new Map());
  const key = `${threshold}\u0000${normName(text)}`;
  const hit = memo.get(key);
  if (hit) { memo.delete(key); memo.set(key, hit); return { ...hit }; }
  const res = findCardByOcrUncached(ix, text, threshold);
  memo.set(key, res);
  if (memo.size > FIND_MEMO_MAX) memo.delete(memo.keys().next().value);
  return { ...res };
}
export function findCardByOcrUncached(ix, text, threshold = NAME_MATCH_MIN) {
  if (!text) return { name: null, score: 0 };
  const q = normName(text);
  if (!q || ix.excluded.has(q)) return { name: null, score: 0 };
  const exact = ix.nameIx.get(q);
  if (exact != null) return { name: ix.canonOf(exact), score: 1 };
  const queries = [q];
  const parts = q.split(' ');
  for (const [drop, maxNoise] of [[1, 4], [2, 7]]) {
    if (parts.length > drop) {
      const dropped = parts.slice(0, drop).join('');
      const tail = parts.slice(drop).join(' ');
      if (dropped.length <= maxNoise && tail.length >= 4 && !queries.includes(tail)) queries.push(tail);
    }
  }
  let best = -1, bestR = 0, bestMargin = 0;
  queries.forEach((query, qi) => {
    const found = extractTop2(query, ix.names, 0.60);
    if (!found.length) return;
    const penalty = qi === 0 ? 1 : 0.99;
    const r = found[0][1] * penalty;
    const runner = found.length > 1 ? found[1][1] * penalty : 0;
    if (r > bestR) { bestR = r; best = found[0][0]; bestMargin = r - runner; }
  });
  const accepted = bestR >= threshold || (q.length >= 12 && bestR >= 0.86 && bestMargin >= 0.12);
  if (best >= 0 && accepted) return { name: ix.canonOf(best), score: bestR };
  const confused = confusionMatch(ix, q);
  if (confused) return { name: confused.title, score: confused.score };
  return { name: null, score: bestR };
}

// --- targeted OCR confusions (issue #177) ------------------------------------
// The recognizer reads a title-case 'I' as 'l' and a small 'c' as 'e'
// ('Icy Reception' -> 'ley Reception', telemetry c8jizyck-1568). Lowering the
// global threshold would pick Deception, so instead a read that no fuzzy rule
// accepts is retried with ONLY those glyph pairs folded (i/l -> i, c/e -> c).
// It names a title only when the folded read equals the folded form of
// exactly one title (canonical or printed alias) and no excluded name, and
// does not occur anywhere inside the folded form of ANY other title or
// excluded name (crops: 'recali' of Recalibrate must not become Recall,
// 'rcbound' of Arcbound Bruiser must not become Rebound). Any doubt
// abstains. It never runs when the ordinary match accepts, so it can only turn an abstention into an
// exact-modulo-confusion title. Mirrors Oracle::confusion_match (Rust).
export const CONFUSION_MIN_CHARS = 6;
export function foldConfusions(q) {
  return q.replace(/l/g, 'i').replace(/e/g, 'c');
}
// folded -> { title, names } or null when two titles / an excluded name share it.
function confusionIndex(ix) {
  if (ix.__foldIx) return ix.__foldIx;
  const fold = new Map();
  const folded = new Array(ix.names.length);
  for (let i = 0; i < ix.names.length; i++) {
    const n = ix.names[i];
    const k = folded[i] = foldConfusions(n);
    const title = ix.excluded.has(n) ? null : ix.canonOf(i);
    const prev = fold.get(k);
    if (prev === undefined) fold.set(k, title == null ? null : { title, names: [n] });
    else if (prev && prev.title === title) prev.names.push(n);
    else fold.set(k, null);
  }
  for (const n of ix.excluded) fold.set(foldConfusions(n), null);
  ix.__foldIx = { fold, folded };
  return ix.__foldIx;
}
export function confusionMatch(ix, q) {
  if (!q || q.length < CONFUSION_MIN_CHARS) return null;
  const { fold, folded } = confusionIndex(ix);
  const key = foldConfusions(q);
  const hit = fold.get(key);
  if (!hit) return null;
  for (let i = 0; i < folded.length; i++) {
    const f = folded[i];
    if (f.length > key.length && f.includes(key) && (ix.canonOf(i) !== hit.title || ix.excluded.has(ix.names[i]))) return null;
  }
  for (const n of ix.excluded) {
    const f = foldConfusions(n);
    if (f.length > key.length && f.includes(key)) return null;
  }
  let score = 0;
  for (const n of hit.names) score = Math.max(score, ratio(q, n));
  return { title: hit.title, score };
}
export function confusionTitle(ix, q) {
  return confusionMatch(ix, q)?.title ?? null;
}

// --- title proof (2026-11-20 Zeta round) -------------------------------------
// A fuzzy name match is only a candidate; these two checks decide whether the
// frame actually PROVES it. Real failures: the 2nd line of a wrapped title
// ('the Cloudse in' under 'Oboro, Palace in') scored .875 against the printed
// alias 'The Cloudsea Djinn' and added Nyxbloom Ancient fca 16 four times; a
// clipped 'ulldriter' scored .900 against Hulldrifter while the card was
// Mulldrifter. Neither check completes a title from anything but its own read.

// Every index name (canonical and printed aliases) that maps to `title`.
export function namesOfTitle(ix, title) {
  if (!ix.__namesOf) {
    const m = new Map();
    ix.names.forEach((n, i) => { const c = ix.canonOf(i); if (!m.has(c)) m.set(c, []); m.get(c).push(n); });
    ix.__namesOf = m;
  }
  return ix.__namesOf.get(title) || [title];
}

const compact = (s) => normName(s).replace(/ /g, '');
// Longest common subsequence of a and b as a share of the shorter one.
function cover(a, b) {
  if (!a.length || !b.length) return 0;
  return (ratio(a, b) * (a.length + b.length)) / 2 / Math.min(a.length, b.length);
}
// A read is compatible with a title when one of the title's printed names and
// the read cover each other (the read is a line, prefix or noisy copy of the
// name, or the name plus trailing mana/letter glyphs). 'Oboro, Palace in' vs
// Nyxbloom Ancient / The Cloudsea Djinn: .54 / .31; real noisy reads of the
// right card ('Instantre s Claim', 'OBEKA, BRUTE 1UE'): .92 / .77.
export const TITLE_COMPAT_MIN = 0.70;
export function titleCompatible(ix, title, text, min = TITLE_COMPAT_MIN) {
  const r = compact(text);
  if (!r) return true;
  return namesOfTitle(ix, title).some(n => cover(r, compact(n)) >= min);
}

// A fuzzy read missing the name's leading letter(s) ('ulldriter' for
// Hulldrifter) is a fragment: other names end the same way ('Mulldrifter').
// It may stand for its nearest name only when no other title matches the same
// clipped tail as well. Exact reads (score 1) are never fragments here.
export function clippedAmbiguous(ix, text, title) {
  const q = normName(text);
  if (!q) return false;
  const memo = ix.__clipMemo || (ix.__clipMemo = new Map());
  const key = `${title}\u0000${q}`;
  if (memo.has(key)) return memo.get(key);
  const res = clippedAmbiguousUncached(ix, q, title);
  memo.set(key, res);
  if (memo.size > FIND_MEMO_MAX) memo.delete(memo.keys().next().value);
  return res;
}
function clippedAmbiguousUncached(ix, q, title) {
  for (const n of namesOfTitle(ix, title)) {
    if (q.length >= n.length || q[0] === n[0]) continue;
    for (let k = 1; k <= 3; k++) {
      if (q.slice(0, 3) !== n.slice(k, k + 3)) continue;
      const clip = (ix.__clip ||= {})[k] ||= ix.names.map(x => x.slice(k));
      const found = extractTop2(q, clip, 0.60);
      if (!found.length) return true;
      const best = found[0][1];
      // Every name whose clipped tail matches about as well as the best one.
      const rivals = new Set();
      for (let i = 0; i < clip.length; i++) {
        if (Math.abs(clip[i].length - q.length) > 4) continue;
        if (ratio(q, clip[i]) >= best - 0.02) rivals.add(ix.canonOf(i));
        if (rivals.size > 1) return true;
      }
      if (!rivals.has(title)) return true;
    }
  }
  return false;
}

export function uniqueTitlePrinting(ix, title) {
  // 2026-10-09 iPhone: 'Mind Roots' read as 'Mind' -> added akh 219; the
  // 2026-09-26 frames: half-covered 'Flickering Hound' -> Flicker UDS 9.
  // A prefix title needs its footer like any multi-printing title.
  if (ix.prefixOfLonger?.has(title)) return null;
  const m = ix.byTitle[title];
  return m && m.length === 1 ? m[0] : null;
}

export function uniqueOcrPrinting(ix, text, title) {
  const aliases = ix.uniqueAlias[title];
  if (!text || !aliases?.length) return null;
  const query = normName(text);
  const found = extractTop2(query, aliases.map(a => a[0]), 0.86);
  if (!found.length) return null;
  const [bi, score] = found[0];
  const runner = found.length > 1 ? found[1][1] : 0;
  if (score < 0.90 && (query.length < 12 || (score - runner) * 100 < 8)) return null;
  return aliases[bi][1];
}

// A footer read that spells a set code with digits in it ('M21·EN',
// '2X2 • EN', 'J22') is the set code, not a collector number: the digit
// parser below reads 'M21·EN' as #21 and, with a second strip of the same
// line or the code itself, proves M21 #21 for any title printed there
// (#179 B1). With the index passed in, the number parsers skip every number
// token whose characters lie inside a SET-CODE SPAN of the same read. The
// text itself is never changed, so tokens keep their boundaries: '21/274'
// stays one N/T token (its total never becomes a number) and nothing that
// was apart is joined. A set-code span is
//   - an alphanumeric run that is a digit-bearing set code, alone or with a
//     short letter tail (language 'EN', or a clipped 'E': 'm21en', 'm21e'), or
//   - the exact characters footerCodes reads its code from (separators
//     ignored: 'M 21 EN' -> code m21, so its '21' is that code).
// The callers in pipeline.mjs use the skipped tokens only to PROVE less:
// set-code digits still count where they veto (strongConflict and friends).
function digitSetCodes(ix) {
  if (!ix) return null;
  if (!ix.__digitCodes) {
    const look = ix.setLookup || new Set(ix.sets || []);
    ix.__digitCodes = [...look].filter(c => /\d/.test(c) && /[a-z]/.test(c));
  }
  return ix.__digitCodes;
}
// Proof-only (#179 R15): the index as the answer filter sees it for one read
// TITLE. A standalone code field ('c19 en', 'm21en') is a code for EVERY
// title: setCodeSpans checks whole runs against the full index (review R15
// blocker: a clipped title 'purify' + 'c19 en' must not prove ULG #19).
// Only codes found INSIDE other tokens (separator-free occurrences, the
// leading footerCodeAt code) are limited to the codes the title is printed
// under (its printings' sets, their physical sets, and the original code of
// a reprint-sheet number such as plst 'C17-53'). Those unscoped collisions
// lost correct reads on the saved frames: rarity 'P0228' -> p02 on Herald's
// Horn FIC 228, 'uQQ06' -> q06 on Hop to It SOA 6, '(c) 2024' -> c20 on
// Smokestack MB2 232. Memoised per title on the base index.
export function scopeDigitCodes(ix, title) {
  if (!ix || !digitSetCodes(ix)) return ix;
  ix = ix.__base || ix;   // always scope the full index
  const memo = (ix.__scoped ||= new Map());
  if (memo.has(title)) return memo.get(title);
  const ph = physOf(ix);
  const own = new Set();
  for (const pi of ix.byTitle?.[title] || []) {
    const p = ix.printings[pi];
    own.add(String(p[1]).toLowerCase());
    if (ph[pi]?.set) own.add(String(ph[pi].set).toLowerCase());
    const orig = /^([a-z0-9]+)-/i.exec(String(p[2]));
    if (orig) own.add(orig[1].toLowerCase());
  }
  const scoped = Object.create(ix);
  scoped.__digitCodes = digitSetCodes(ix).filter(c => own.has(c));
  scoped.__base = ix;
  memo.set(title, scoped);
  return scoped;
}
export function isDigitCode(ix, code) {
  return !!digitSetCodes(ix)?.includes(code);
}
export function isSetCodeRun(ix, run) {
  const codes = digitSetCodes(ix);
  if (!codes?.length) return false;
  const r = String(run).toLowerCase();
  return codes.some(c => r.startsWith(c) && /^[a-z]{0,2}$/.test(r.slice(c.length)));
}
// The code footerCodes reads from one raw string, with its source span in
// that string ([start, end) of the original characters), or null.
// Spans and positions are in the coordinates of the LOWERCASED read
// (String.toLowerCase can change the length, e.g. 'İ'); every caller matches
// its number patterns on that same lowercased string.
function footerCodeAt(ix, raw) {
  const text = String(raw).toLowerCase();
  const chars = [], at = [];
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (/[a-z0-9]/.test(ch)) { chars.push(ch); at.push(i); }
  }
  const compact = chars.join('');
  let best = null, bestPos = 0, bestLen = 0;
  for (let pos = 0; pos < Math.min(3, compact.length); pos++) {
    for (const len of ix.setLengths) {
      const cand = compact.slice(pos, pos + len);
      if (cand.length === len && ix.setLookup.has(cand)
        && (best == null || ix.setRank.get(cand) < ix.setRank.get(best))) { best = cand; bestPos = pos; bestLen = len; }
    }
  }
  return best == null ? null : { code: best, start: at[bestPos], end: at[bestPos + bestLen - 1] + 1 };
}
export function setCodeSpans(ix, raw) {
  const text = String(raw).toLowerCase();
  const spans = [];
  if (!ix) return spans;
  // A whole alphanumeric run that IS a digit-bearing code (with at most a
  // language tail: 'c19', 'c19en', 'm21e') is a code field on any card, so
  // the FULL index decides it even on a title-scoped view (#179 review R15
  // blocker: a clipped title 'purify' + 'c19 en' must not prove ULG #19).
  // Only the separator-free and leading-code spans below are title-scoped.
  const full = ix.__base || ix;
  for (const m of text.matchAll(/[a-z0-9]+/gi)) if (isSetCodeRun(full, m[0])) spans.push([m.index, m.index + m[0].length]);
  if (!digitSetCodes(ix)?.length) return spans;
  // Proof-only (footerCodes is unchanged): every occurrence of a digit-bearing
  // code in the read with separators removed ('044m21', '044 m 21 en',
  // '0442x2'), mapped back to its source characters. Over-marking only
  // withholds an answer; it never creates one.
  const chars = [], at = [];
  for (let i = 0; i < text.length; i++) if (/[a-z0-9]/.test(text[i])) { chars.push(text[i]); at.push(i); }
  const compact = chars.join('');
  const look = ix.setLookup || new Set(ix.sets || []);
  for (const code of digitSetCodes(ix)) {
    for (let p = compact.indexOf(code); p >= 0; p = compact.indexOf(code, p + 1)) {
      const s = at[p], e = at[p + code.length - 1] + 1;
      // Keep set-code and number boundaries: a code never starts inside a
      // token that is itself a set code ('2xm 21' is not 'm21'; glued OCR
      // letters are not a code: 'cm21', '004lcm21') or ends inside a number
      // ('rna 250' is not 'a25').
      let i = s, j = s;
      while (i > 0 && /[a-z0-9]/.test(text[i - 1])) i--;
      while (j < text.length && /[a-z0-9]/.test(text[j])) j++;
      // A code that starts inside a number and jumps a separator into a word
      // that is itself a set code is two fields: '044 bbd' is not '4bb'
      // ('0442x2' and '0442 x 2' still are).
      let split = false;
      for (let q = p; q < p + code.length - 1; q++) {
        if (!/\d/.test(compact[q]) || !/[a-z]/.test(compact[q + 1]) || at[q + 1] === at[q] + 1 || !/\d/.test(text[at[q] - 1] || '')) continue;
        const word = /^[a-z]+/.exec(text.slice(at[q + 1]))[0];
        if (look.has(word) || isSetCodeRun(ix, word) || [...look].some(k => k.length > 1 && word.startsWith(k))) split = true;
      }
      if (split) continue;
      if (i < s && look.has(text.slice(i, j))) continue;
      let a = e - 1, b = e;
      while (a > 0 && /[a-z0-9]/.test(text[a - 1])) a--;
      while (b < text.length && /[a-z0-9]/.test(text[b])) b++;
      if (b > e && /^\d+$/.test(text.slice(a, e)) && look.has(text.slice(a, b))) continue;   // 'c 1 3ed' is not 'c13'
      if (/\d/.test(code[code.length - 1]) && /\d/.test(text[e] || '')) continue;
      spans.push([s, e]);
    }
  }
  const c = ix.setLengths && ix.setRank ? footerCodeAt(ix, text) : null;
  if (c && isDigitCode(ix, c.code)) spans.push([c.start, c.end]);
  return spans;
}
const overlaps = (spans, s, e) => spans.some(([a, b]) => s < b && e > a);

// Proof-only (#179 review R13): `raw` with every occurrence of each code in
// `codes` blanked (separators ignored, no boundary heuristics), positions
// kept. The answer filter re-runs the parser that proved a printing on these
// reads: digits that the evidence's own set codes account for ('044 cm2 1 en'
// next to 'm21 en') are then no proof, while a separate field ('0l64',
// '0021/274') is untouched.
// Proof-only (#179 review R14-B1): the digit-bearing set codes that cover,
// in `raw` with separators removed, a digit of a BARE number token (not an
// 'N/T' numerator) whose value is one of `nums`. '044 cm2 1 en' spells m21
// across 'cm2 1', so its '1' is no proof of #1 even when no strip names m21;
// 'cm1 1/280 c' (m11) and 'rna 250/259 c' (a25) keep their N/T numbers.
export function overlapCodes(ix, raw, nums) {
  const codes = digitSetCodes(ix);
  if (!codes?.length || !nums?.length) return [];
  const text = String(raw).toLowerCase();
  const want = new Set(nums.map(n => normalizeCollector(n)));
  const hot = new Set();   // source positions of digits of wanted bare tokens
  for (const m of text.matchAll(/(?<!\d)(\d{1,4})(?!\d)(?!\s*\/\s*\d)/g)) {
    if (want.has(normalizeCollector(m[1]))) for (let i = m.index; i < m.index + m[1].length; i++) hot.add(i);
  }
  for (const m of text.matchAll(/\d{5,}/g)) {
    if (want.has(normalizeCollector(m[0].slice(-4)))) for (let i = m.index; i < m.index + m[0].length; i++) hot.add(i);
  }
  if (!hot.size) return [];
  // An occurrence that also covers an 'N/T' numerator digit reads into a
  // real printed number ('cm1 1/280': m11), so it is not counted.
  const nt = new Set();
  for (const m of text.matchAll(/(?<!\d)(\d{1,4})\s*\/\s*\d/g)) for (let i = m.index; i < m.index + m[1].length; i++) nt.add(i);
  const at = [];
  for (let i = 0; i < text.length; i++) if (/[a-z0-9]/.test(text[i])) at.push(i);
  const compact = at.map(i => text[i]).join('');
  const out = [];
  for (const code of codes) {
    for (let p = compact.indexOf(code); p >= 0; p = compact.indexOf(code, p + 1)) {
      let hit = false, real = false;
      for (let q = p; q < p + code.length; q++) { if (hot.has(at[q])) hit = true; if (nt.has(at[q])) real = true; }
      if (real) continue;
      if (hit) { out.push(code); break; }
    }
  }
  return out;
}
export function blankCodes(raw, codes) {
  const text = String(raw).toLowerCase();
  const a = text.split('');
  const at = [];
  for (let i = 0; i < text.length; i++) if (/[a-z0-9]/.test(text[i])) at.push(i);
  const compact = at.map(i => text[i]).join('');
  for (const code of codes) {
    for (let p = compact.indexOf(code); p >= 0; p = compact.indexOf(code, p + 1)) {
      for (let q = p; q < p + code.length; q++) a[at[q]] = ' ';
      // A total after a blanked code ('m21/217') is no number read either.
      const tail = /^\s*\/\s*\d{1,4}/.exec(text.slice(at[p + code.length - 1] + 1));
      if (tail) for (let q = at[p + code.length - 1] + 1; q <= at[p + code.length - 1] + tail[0].length; q++) a[q] = ' ';
    }
  }
  return a.join('');
}

export function footerNumbers(raws, ix = null) {
  const numbers = [];
  const add = (n) => { if (n && !numbers.includes(n)) numbers.push(n); };
  for (const raw of raws) {
    const lower = raw.toLowerCase();
    const spans = setCodeSpans(ix, raw);   // lowercase coordinates
    for (const m of lower.matchAll(/\d{5,}/g)) if (!overlaps(spans, m.index, m.index + m[0].length)) add(normalizeCollector(m[0].slice(-4)));
    const all = [...lower.matchAll(/(?<!\d)(\d{1,4}[a-z]?)(?:\s*\/\s*\d{1,4})?/dg)];
    // A token whose digits lie in a set code is dropped; one whose only
    // overlap is its letter suffix ('44m21': '44m') keeps its digits.
    let tokens = all.flatMap(m => {
      const [s0, e0] = m.indices[1], d = m[1].replace(/[a-z]$/, '');
      if (overlaps(spans, s0, s0 + d.length)) return [];
      return overlaps(spans, s0, e0) ? [d] : [m[1]];
    });
    if (!all.length) {
      const compact = lower.replace(/[^a-z0-9]/g, '');
      tokens = [...compact.matchAll(/(\d{1,4}[a-z]?)/g)].map(m => m[1]);
    }
    for (const token of tokens) {
      for (const cand of [token, token.replace(/[^0-9]/g, '')]) add(normalizeCollector(cand));
    }
  }
  return numbers;
}

export function footerCodes(ix, raws) {
  const codes = [];
  for (const raw of raws) {
    const best = footerCodeAt(ix, raw)?.code;
    if (best && !codes.includes(best)) codes.push(best);
  }
  return codes;
}

// The retro copyright line: only a trailing number, never a (c) year.
// 2003-2010 frames end the line with 'N/T' ('... Coast LLC 50/249'): the
// collector number is N, never the set total T.
export function retroNumber(raw) {
  return retroNumberAt(raw)?.n ?? null;
}
// The same, with the source span of the selected token in `raw` (#179: a
// token inside a set code is not a collector number).
export function retroNumberAt(raw) {
  const s0 = String(raw), off = s0.length - s0.trimStart().length;
  const t = s0.trim();
  const nt = /(?<![\d/])(\d{1,4}[a-z]?)\s*\/\s*(\d{2,4})\s*$/di.exec(t);
  // A (c) year is never a collector number, also not as '2003/2010'.
  if (nt) return !/^(19|20)\d\d$/.test(nt[1]) && Number.parseInt(nt[1], 10) <= Number(nt[2]) * 2 + 50 ? { n: nt[1].toLowerCase(), start: off + nt.indices[1][0], end: off + nt.indices[1][1] } : null;
  const m = /(\d{1,4}[a-z]?)\s*$/d.exec(t);
  if (!m || /^(19|20)\d\d$/.test(m[1])) return null;
  return { n: m[1], start: off + m.indices[1][0], end: off + m.indices[1][1] };
}
// Does [start, end) of the LOWERCASED `raw` overlap a set-code span?
export function inSetCode(ix, raw, start, end) {
  return overlaps(setCodeSpans(ix, raw), start, end);
}

// Collector numbers strong enough to name a printing WITHOUT a set code.
// Stricter than the sidecar on purpose: its global title+number rule accepts
// any digit run, and on the saved phone frames the client's noisier reads
// turned "00895093" into Damn #89 (DRC) and "7/5" into Grief #7 (H2R) — both
// real printings, both wrong. A set-less number must either be printed the
// way a modern footer prints it ("080/303") or be read in two separate strips.
//
// Returns Map(number -> printed set total or 0). A misread digit in "080/303"
// still gives a real printing elsewhere (PP-OCRv5 read "089/303" -> Damn #89,
// DRC), so a "N/T" read also carries T: the resolved set must actually run to
// #T (DRC stops at 184; MH2 goes past 303).
// Rarity letter + zero-padded 4-place collector number, the footer of frames
// with no printed total (Secret Lair "The Zeta Set": `C 0031`). Port of the
// server's footer_numbers_padded (scan_engine/printings.rs). The recognizer
// reads these small serif digits as look-alike letters (`0031` -> `oosi`,
// `c00ss`), so each token yields every digit reading. Readings are only
// candidates: with a read set code they join the exact set+number pass
// (`footerNumbersPadded`); without one they count as set-less evidence only
// when two strips (or pooled frames) agree, like any other bare number (a lone
// `U 0221` is never strong). resolveFooterGroup still needs a real collector
// number of the read title, and readings naming two footers resolve nothing.
const PADDED = /(?:^|[^a-z0-9])[cumrslt]\s*[.,\u00b7\u2022-]?\s*([0o][0-9oqdilz|!sb]{3})(?=$|[^a-z0-9])/g;
const PADDED_ALTS = { o: ['0'], q: ['0'], d: ['0'], i: ['1'], l: ['1'], '|': ['1'], '!': ['1'], z: ['2'], s: ['5', '3'], b: ['8', '6'] };
export function paddedNumbers(raws, ix = null) {
  const out = [];
  for (const raw of raws) {
    const spans = setCodeSpans(ix, raw);
    for (const m of String(raw).toLowerCase().matchAll(PADDED)) {
      const st = m.index + m[0].length - m[1].length;
      if (overlaps(spans, st, st + m[1].length)) continue;
      let reads = [''];
      for (const c of m[1]) {
        const alts = /\d/.test(c) ? [c] : PADDED_ALTS[c];
        reads = reads.flatMap(r => alts.map(a => r + a));
      }
      for (const r of reads) {
        const n = normalizeCollector(r);
        if (n !== '0' && !out.includes(n)) out.push(n);
      }
    }
  }
  return out;
}

export function footerNumbersPadded(raws, ix = null) {
  const out = footerNumbers(raws, ix);
  for (const n of paddedNumbers(raws, ix)) if (!out.includes(n)) out.push(n);
  return out;
}

export function strongNumbers(raws, ix = null) {
  const seen = new Map();
  const strong = new Map();
  raws.forEach((raw, i) => {
    const spans = setCodeSpans(ix, raw);
    for (const m of raw.toLowerCase().matchAll(/(?<![\d/])(\d{1,4})\s*\/\s*(\d{2,4})(?![\d/])/dg)) {
      // Neither the number nor its total may be a set code's digits ('5/40k').
      if (overlaps(spans, ...m.indices[1]) || overlaps(spans, ...m.indices[2])) continue;
      const n = normalizeCollector(m[1]);
      if (Number(m[1]) <= Number(m[2]) * 2 + 50 && !strong.has(n)) strong.set(n, Number(m[2]));
    }
    for (const n of [...footerNumbers([raw], ix), ...paddedNumbers([raw], ix)]) {
      if (!seen.has(n)) seen.set(n, new Set());
      seen.get(n).add(i);
    }
  });
  // Copyright years repeat across strips too; never let one through here.
  for (const [n, strips] of seen) {
    if (strips.size >= 2 && !/^(19|20)\d\d$/.test(n) && !strong.has(n)) strong.set(n, 0);
  }
  return strong;
}

// The retro copyright line has to look like one before its trailing number
// counts ("TM & (c) 2021 Wizards of the Coast 408"), so rules/flavor text that
// happens to end in a digit is not read as a collector number.
export function looksLikeCopyright(raw) {
  return /wizard|coast|\b(19|20)\d\d\b|©|tm\s*&/i.test(String(raw));
}

// server._resolve_footer_candidates, on PHYSICAL footers: the evidence must
// name exactly one physical footer (set as printed + number). Returns every
// printing of the title carrying that footer (a collision group when more
// than one: e.g. ODY 129 and The List 'ODY-129'), or null.
// `setless` = numbers allowed to resolve without a set code, as an iterable of
// numbers or a Map(number -> printed set total) from strongNumbers (default:
// every number, the sidecar's behaviour).
export function resolveFooterGroup(ix, title, codes, numbers, setless = numbers) {
  const totals = setless instanceof Map ? setless : new Map([...setless].map(n => [n, 0]));
  const pool = ix.byTitle[title] || [];
  const ph = physOf(ix);
  const exact = new Set();
  for (const code of codes) {
    for (const number of numbers) {
      for (const pi of pool) {
        if (ph[pi].set === code && ph[pi].raw === number) exact.add(pi);
      }
    }
  }
  const group = (hits) => {
    const keys = new Set([...hits].map(pi => physKeyStr(ph[pi])));
    return keys.size === 1 ? physicalTwins(ix, title, [...hits][0]) : null;
  };
  if (exact.size) return group(exact);
  // Contradictory exact set+number evidence is ambiguity, not permission to
  // fall through to the weaker set-less pass and pick one of them.
  const global = new Set();
  for (const [number, total] of totals) {
    for (const pi of pool) {
      if (normalizeCollector(ph[pi].raw) === number && (!total || (ix.setMax.get(ph[pi].set) || 0) >= total)) global.add(pi);
    }
  }
  return global.size ? group(global) : null;
}

// One printing, or null (a collision group is NOT one printing).
export function resolveFooter(ix, title, codes, numbers, setless = numbers) {
  const g = resolveFooterGroup(ix, title, codes, numbers, setless);
  return g && g.length === 1 ? g[0] : null;
}

// Multi-frame vote, constrained to the title's own printings. Consecutive
// frames of one still card garble the collector line differently ("0807303",
// "080305", "080/505" for 080/303), so no token repeats verbatim, but the
// printed, zero-padded number does. A printing wins only if its padded number
// (3+ chars, as modern footers print it) appears in >= 2 distinct frames and
// no other candidate printing's number appears in ANY frame. Set codes read in
// the frames narrow the candidates first.
// `excludeCodes` (#179 B1): set-code spans of each read are blanked to a
// token break first, so a code's digits never join a vote ('m21.7' would
// otherwise read as 'm217' and vote for #217). Used only by pipeline.mjs
// codeDigitFilter, to check an answer the plain vote gave.
export function voteFooterGroup(ix, title, frames, excludeCodes = false, codeFrames = frames) {
  let pool = ix.byTitle[title] || [];
  if (pool.length < 2 || frames.length < 2) return null;
  const ph = physOf(ix);
  // The pool is narrowed by the set codes of `codeFrames` (review R14-S1:
  // the answer filter passes the ORIGINAL reads here and blanks only the
  // text searched for numbers, so a valid 'm21 en' still narrows).
  const codes = footerCodes(ix, codeFrames.flat());
  if (codes.length) {
    const inSet = pool.filter(pi => codes.includes(ph[pi].set));
    if (inSet.length) pool = inSet;
  }
  // Drop the printed set total of every "N/T" read before flattening: once
  // separators are stripped, "080/303" becomes "080303" and would let card
  // #303 (or any number hiding in the total) vote for itself.
  // Kept as separate tokens: concatenating reads ("030" + "030") would mint
  // numbers no strip ever printed ("030030" contains "300").
  // excludeCodes: on the ORIGINAL text, blank every set-code span and every
  // 'N/T' denominator (the total of 'm21/217' is not a read of #217 once its
  // numerator is gone), then tokenise as below.
  const blank = (raw) => {
    if (!excludeCodes) return raw;
    const low = String(raw).toLowerCase();
    const a = low.split('');
    for (const [s0, e0] of setCodeSpans(ix, raw)) for (let i = s0; i < e0; i++) a[i] = ' ';
    for (const m of low.matchAll(/(\d{1,4}[a-z]?)\s*\/\s*\d{2,4}/dg)) for (let i = m.indices[1][1]; i < m.index + m[0].length; i++) a[i] = ' ';
    return a.join('');
  };
  // (In exclude mode the denominators are already blanked, once, on the
  // original text: a second pass would match across the blanks.)
  const texts = frames.map(raws => raws.map(blank).flatMap(raw => (excludeCodes ? raw.toLowerCase() : raw.toLowerCase()
    .replace(/(\d{1,4}[a-z]?)\s*\/\s*\d{2,4}/g, '$1 '))
    .split(/\s+/).map(tok => tok.replace(/[^a-z0-9]/g, '')).filter(Boolean)));
  const key = (pi) => {
    const n = ph[pi].raw;
    return /^\d+$/.test(n) ? n.padStart(3, '0') : n;
  };
  // One vote per PHYSICAL footer: twins (same set as printed + number) are
  // one candidate, never two.
  const hits = new Map();
  for (const pi of pool) {
    const k = key(pi);
    if (k.length < 3) continue;
    // "NNN/303": never let the printed set total vote for card #303.
    if (Number(k) === (ix.setMax.get(ph[pi].set) || -1)) continue;
    const n = texts.filter(toks => toks.some(tok => tok.includes(k))).length;
    if (n) hits.set(physKeyStr(ph[pi]), [pi, n]);
  }
  if (hits.size !== 1) return null;
  const [[, [pi, n]]] = [...hits];
  // The number must be unique among the candidates, too (two printings can
  // share a number across sets when no set code was read).
  const k = key(pi);
  if (pool.some(o => key(o) === k && physKeyStr(ph[o]) !== physKeyStr(ph[pi]))) return null;
  return n >= 2 ? physicalTwins(ix, title, pi) : null;
}

export function voteFooter(ix, title, frames) {
  const g = voteFooterGroup(ix, title, frames);
  return g && g.length === 1 ? g[0] : null;
}
