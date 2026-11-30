// Loads the Commander Wheel pool from the local Scryfall engine via
// /api/search. No React here so the paging and List-date rules stay testable.
import { commanderQuery, dedupeCommanders } from './commanderWheel.js';

const PAGE_SIZE = 250;
const MAX_PAGES = 24;
const PARALLEL_PAGES = 4;
const ALL_COMMANDERS_QUERY = 'is:commander -is:funny';

async function fetchSearchPage(query, page, signal) {
  const params = new URLSearchParams({ q: query, scope: 'internet', lang: 'en', page: String(page), limit: String(PAGE_SIZE) });
  const res = await fetch(`/api/search?${params}`, { signal });
  if (!res.ok) throw new Error(`search ${res.status}`);
  const body = await res.json();
  return { rows: Array.isArray(body) ? body : [], total: parseInt(res.headers.get('X-Total-Count'), 10) };
}

export function pageCount(total) {
  return Number.isFinite(total) ? Math.min(MAX_PAGES, Math.ceil(total / PAGE_SIZE)) : 1;
}

// Page 1 reports the total; the rest load PARALLEL_PAGES at a time (the
// all-sets pool is ~3,800 commanders, 16 pages).
export async function fetchSearchPages(query, signal) {
  const first = await fetchSearchPage(query, 1, signal);
  const rows = [...first.rows];
  const pages = pageCount(first.total);
  for (let start = 2; start <= pages; start += PARALLEL_PAGES) {
    const numbers = Array.from({ length: PARALLEL_PAGES }, (_, k) => start + k).filter(n => n <= pages);
    const batch = await Promise.all(numbers.map(n => fetchSearchPage(query, n, signal)));
    for (const page of batch) rows.push(...page.rows);
  }
  return rows;
}

// The List (plst) cards a product ships with carry the product's card release
// date, which can disagree with the set index, so read it from the cards.
// Resolved per root: a root with no dated cards of its own falls back to its
// own index date even when another picked root has dated cards.
export function listDates(rows, roots) {
  const dates = new Set();
  for (const { code, released } of roots) {
    const own = rows
      .filter(row => String(row.set_id || '').toLowerCase() === code)
      .map(row => row.released_at)
      .filter(Boolean);
    if (own.length) own.forEach(d => dates.add(d));
    else if (released) dates.add(released);
  }
  return [...dates];
}

export function listQuery(dates) {
  if (!dates.length) return '';
  const terms = dates.map(date => `date=${date}`).join(' or ');
  return `${ALL_COMMANDERS_QUERY} e:plst (${terms}) unique:prints`;
}

// selection: { codes, roots: [{ code, released }] }. No codes = every commander.
export async function fetchCommanderPool(selection, signal) {
  const { codes, roots } = selection;
  if (!codes.length) {
    const everything = await fetchSearchPages(ALL_COMMANDERS_QUERY, signal);
    return dedupeCommanders(everything, []);
  }
  const own = await fetchSearchPages(commanderQuery(codes), signal);
  const query = listQuery(listDates(own, roots));
  const listed = query ? await fetchSearchPages(query, signal) : [];
  return dedupeCommanders([...own, ...listed], [...codes, 'plst']);
}
