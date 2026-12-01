// Commander Wheel: pure helpers (set families, query, pool, wheel geometry).
// A "master set" is a top-level node of /api/sets?tree=1 plus every child
// (Final Fantasy = fin + fic + fca + pfin ...). Scryfall's `e:` matches any
// printing in the set, so reprints (Mystery Booster Commander, Through the
// Ages) are part of the pool by construction.

// Flatten a tree node into its set codes (self + all descendants).
export function familyCodes(node) {
  const out = [];
  const walk = (n) => {
    if (!n) return;
    // Roots carry `set_code`, children `code`; token/memorabilia children
    // can never hold a commander.
    const code = n.set_code || n.code;
    if (code && !/^(token|memorabilia)$/.test(n.type || '')) out.push(String(code).toLowerCase());
    (n.children || []).forEach(walk);
  };
  walk(node);
  return [...new Set(out)];
}

// Top-level families, newest first. Families made only of token sets/art
// series can never hold a commander, so they are dropped.
export function masterSets(tree) {
  if (!Array.isArray(tree)) return [];
  return tree
    .map(n => ({
      code: String(n.set_code || '').toLowerCase(),
      name: n.name || n.set_code || '',
      released: n.release_date || '',
      symbol: n.symbol_url || '',
      codes: familyCodes(n),
      childNames: (n.children || []).filter(c => !/^(token|memorabilia)$/.test(c.type || '')).map(c => c.name).filter(Boolean),
    }))
    .filter(f => f.code && f.codes.length && !/\b(tokens?|art series|minigames?)\b/i.test(f.name))
    .sort((a, b) => (b.released || '').localeCompare(a.released || '') || a.name.localeCompare(b.name));
}

export function filterMasterSets(families, text) {
  const q = String(text || '').trim().toLowerCase();
  if (!q) return families;
  return families.filter(f => f.name.toLowerCase().includes(q)
    || f.codes.some(c => c === q)
    || f.childNames.some(n => n.toLowerCase().includes(q)));
}

// Scryfall query for "anything that can lead a deck, printed in these sets".
// The List printings a product ships with are added by commanderPool.js.
export function commanderQuery(codes) {
  const list = [...new Set((codes || []).map(c => String(c).toLowerCase()).filter(c => /^[a-z0-9]+$/.test(c)))];
  if (!list.length) return '';
  const sets = list.length === 1 ? `e:${list[0]}` : `(${list.map(c => `e:${c}`).join(' or ')})`;
  return `is:commander -is:funny ${sets} unique:prints`;
}

// One entry per card name. Prefer a printing from the chosen sets, then the
// newest one, so the reveal shows the art the user rolled from.
// Sortable rank: in-set printing first, then one with art, then newest.
function printingRank(row, inSet) {
  const ownSet = inSet.has(String(row.set_id || '').toLowerCase()) ? '1' : '0';
  const hasArt = row.image_url ? '1' : '0';
  return `${ownSet}${hasArt}${row.released_at || ''}`;
}

export function dedupeCommanders(rows, codes) {
  const inSet = new Set((codes || []).map(c => String(c).toLowerCase()));
  const best = new Map();
  for (const r of rows || []) {
    if (!r || !r.name) continue;
    const prev = best.get(r.name);
    if (!prev) { best.set(r.name, r); continue; }
    if (printingRank(r, inSet) > printingRank(prev, inSet)) best.set(r.name, r);
  }
  return [...best.values()].sort((a, b) => a.name.localeCompare(b.name));
}

// Uniform pick over the whole pool (not just the visible slices).
export function pickWinner(pool, rand = Math.random) {
  if (!pool || !pool.length) return -1;
  return Math.min(pool.length - 1, Math.floor(rand() * pool.length));
}

// Final rotation (deg, clockwise) that lands slice `idx` under the top
// pointer. Slice i spans [i*step, (i+1)*step) measured clockwise from 12
// o'clock; always spins forward at least `turns` full turns from `current`.
// spin: { from, index, count, turns = 6, jitter = 0.5 } (jitter 0..1 picks a
// point inside the slice so landings don't all hit the exact centre).
export function landingRotation({ from, index, count, turns = 6, jitter = 0.5 }) {
  if (count <= 0 || index < 0) return from;
  const step = 360 / count;
  const center = index * step + step / 2 + (jitter - 0.5) * step * 0.7;
  const target = (360 - center) % 360;
  const base = from - (from % 360) + turns * 360;
  return base + target;
}

// Slice under the top pointer for a wheel rotated `deg` clockwise.
export function sliceAtPointer(deg, n) {
  if (n <= 0) return -1;
  const at = (((360 - deg) % 360) + 360) % 360;
  return Math.min(n - 1, Math.floor(at / (360 / n)));
}

// Clockwise rotation (deg) of a computed CSS `matrix(a, b, ...)` transform;
// null when there is none to read.
export function transformDegrees(matrix) {
  const m = typeof matrix === 'string' ? matrix.match(/^matrix\(([^)]+)\)$/) : null;
  if (!m) return null;
  const [a, b] = m[1].split(',').map(Number);
  return (Math.atan2(b, a) * 180) / Math.PI;
}

const COLOR_CODES = { WHITE: 'W', BLUE: 'U', BLACK: 'B', RED: 'R', GREEN: 'G' };
const WUBRG = 'WUBRG';

// Colour identity as WUBRG letters. /api/search sends full names (['Blue']);
// other sources send letters ('w,u' / ['W']). Names must be mapped first:
// stripping non-WUBRG letters from "BLUE" would yield B + U.
export function identityLetters(identity) {
  const parts = Array.isArray(identity) ? identity : String(identity || '').split(/[\s,]+/);
  const letters = new Set();
  for (const part of parts) {
    const word = String(part || '').trim().toUpperCase();
    if (COLOR_CODES[word]) letters.add(COLOR_CODES[word]);
    else for (const ch of word) if (WUBRG.includes(ch)) letters.add(ch);
  }
  return [...WUBRG].filter(c => letters.has(c));
}

const IDENTITY_FILL = { W: '#e9dfb8', U: '#3a7bc8', B: '#5b5560', R: '#c8453a', G: '#3c8c55' };
export function sliceColor(identity, i) {
  const ids = identityLetters(identity);
  if (ids.length === 1) return IDENTITY_FILL[ids[0]];
  if (ids.length > 1) return '#c9a43a';
  return i % 2 ? '#8a8f98' : '#a3a8b0';
}

export function deckNameFor(card) {
  const name = String(card?.name || '').split(' // ')[0].trim();
  return name ? `${name} (Wheel)` : 'Commander Wheel deck';
}
