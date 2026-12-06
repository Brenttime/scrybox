// A last-look confirmation for modern same-set variants. The ordinary cascade
// has already failed. Ask for a complementary FIELD, never a nearest number.
import { normName, normalizeCollector, resolveFooterGroup, footerNumbersPadded, strongNumbers, footerCodes } from './text.mjs';

// Narrow strips avoid the start of the artist credit next to the EN marker.
// Neither crop duplicates any strip in the normal cascade.
const NUMBER_RECT = Object.freeze([0.065, 0.217, 0.860, 0.881]);
const CODE_RECT = Object.freeze([0.065, 0.217, 0.875, 0.896]);

function fields(ix, raws) {
  const nums = new Set(), codes = new Set();
  for (const raw of raws) {
    const line = String(raw).trim().toLowerCase();
    // No N/T denominator, suffix, long-run tail, clipped code, lookalike
    // substitution, concatenation of strips or loosely decoded substring.
    const n = /^(?:[cumrls]\s*)?(0\d{3})$/.exec(line);
    if (n && Number(n[1]) > 0) nums.add(normalizeCollector(n[1]));
    const c = /^([a-z][a-z0-9]{1,5})\s*[-·•★]\s*en$/.exec(line);
    if (c && ix.setLookup.has(c[1])) codes.add(c[1]);
  }
  return { nums, codes };
}

// Qualify on this frame alone. Never spend another call on an isolated
// number that belongs to another title (0047 on Saruman the White), or on
// an unknown, clipped or fuzzy-matched title. For now, only titles whose
// physical printings are variants within ONE set exercise this stage.
export function planVariantFooter(ix, title, titleRaw, raws) {
  if (normName(titleRaw) !== title) return null;
  const pool = ix.byTitle[title] || [];
  if (pool.length < 2) return null;
  const set = ix.phys[pool[0]].set;
  if (pool.some(pi => ix.phys[pi].set !== set)) return null;
  const eligible = new Set(pool.map(pi => ix.phys[pi].raw));
  if (eligible.size < 2) return null;
  const { codes, nums } = fields(ix, raws);
  if (codes.size > 1 || (codes.size && !codes.has(set)) || nums.size > 1) return null;
  const [number] = nums;
  if (number && !eligible.has(number)) return null;
  if (number && !codes.size) return { field: 'code', rect: CODE_RECT, number, set };
  if (!number && codes.has(set)) return { field: 'number', rect: NUMBER_RECT, set };
  return null;
}

// `all` includes current AND pooled ordinary reads; `held` includes every
// retained retro number. Return a physical group (never choose between twins).
// The caller also applies the cascade's strongConflict and codeDigitFilter.
export function confirmVariantFooter(ix, title, plan, read, all, held = []) {
  if (!plan || !(read?.conf >= 0.85)) return null;
  const fresh = fields(ix, [read.text]);
  const [number] = plan.field === 'number' ? fresh.nums : [plan.number];
  if (!number || (plan.field === 'code' && !fresh.codes.has(plan.set))) return null;
  const evidence = [...all, read.text];
  const { codes, nums } = fields(ix, evidence);
  if (codes.size !== 1 || !codes.has(plan.set) || nums.size !== 1 || !nums.has(number) || held.some(n => n !== number)) return null;
  const group = resolveFooterGroup(ix, title, [plan.set], [number], []);
  if (!group) return null;
  // Don't bypass ambiguity in the original, less strict parser: e.g. a
  // competing same-title number in a noisy strip still vetoes the new exit.
  const parsed = resolveFooterGroup(ix, title, footerCodes(ix, evidence), footerNumbersPadded(evidence), strongNumbers(evidence));
  return parsed && parsed.length === group.length && group.every(pi => parsed.includes(pi)) ? group : null;
}
