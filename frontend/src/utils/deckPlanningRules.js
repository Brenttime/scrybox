// Deck Planning's format/legality/copy-limit rules.
//
// Deliberately small: Scrybox's own Decks feature has no per-format rules
// engine of its own to reuse (DeckBuilder validates nothing beyond target
// size), so this is net-new — but it stays data-driven off the same format
// list Create Deck already uses (MTG_FORMATS), not a second hardcoded one.

export const SINGLETON_FORMAT_RE = /commander|edh/i;
export const isSingletonFormat = (format) => SINGLETON_FORMAT_RE.test(String(format || ''));

// Scryfall's `legalities` object keys, matched to Create Deck's display strings.
const LEGALITY_KEY = {
  'Commander / EDH': 'commander',
  Standard: 'standard',
  Modern: 'modern',
  Pioneer: 'pioneer',
  Legacy: 'legacy',
  Vintage: 'vintage',
  Pauper: 'pauper',
};
export const formatLegalityKey = (format) => LEGALITY_KEY[format] || null;

// card_cache stores color names in `types` and type-line words in
// `subtypes` (see mtgFilters.js) — a basic land carries both "Basic" and
// "Land" there.
export const isBasicLand = (card) => {
  const subtypes = Array.isArray(card?.subtypes) ? card.subtypes : [];
  return subtypes.includes('Basic') && subtypes.includes('Land');
};

export const copyLimit = (format) => (isSingletonFormat(format) ? 1 : 4);

export const MAX_COMMANDERS = 2; // solo, or a Partner/Background pair.

// Commander eligibility — deliberately approximate (this is a lightweight
// deck-testing tool, not a full rules engine): any Legendary Creature,
// anything explicitly worded "can be your commander" (covers the handful of
// non-creature legendaries and Planeswalkers that qualify), or a Background
// (pairs with a Legendary creature that reads "Choose a Background" and
// occupies a command-zone slot the same way a second commander would).
export function isCommanderEligible(card) {
  const subtypes = Array.isArray(card?.subtypes) ? card.subtypes : [];
  if (subtypes.includes('Legendary') && subtypes.includes('Creature')) return true;
  if (subtypes.includes('Background')) return true;
  if (typeof card?.oracle_text === 'string' && /can be your commander/i.test(card.oracle_text)) return true;
  return false;
}

const normalizeName = (s) => String(s || '').trim().toLowerCase();
const isBackground = (card) => (Array.isArray(card?.subtypes) ? card.subtypes : []).includes('Background');
const choosesBackground = (card) => /choose a background/i.test(card?.oracle_text || '');
// "Partner with Ikra Shidiqi" — the name right after "partner with", stopping
// at a reminder-text paren or line break.
const partnerWithTarget = (card) => (card?.oracle_text || '').match(/partner with ([^\n(]+)/i)?.[1]?.trim() || null;
// The bare "Partner" keyword — a standalone word, not the lead-in to
// "Partner with <name>" (that's matched separately above).
const hasPlainPartner = (card) => /\bpartner\b(?!\s+with)/i.test(card?.oracle_text || '');
// A separate keyword from Partner — functionally the same (any two
// Friends-forever cards can pair), but a Partner card can't pair with a
// Friends-forever card or vice versa, so this isn't folded into the check
// above.
const hasFriendsForever = (card) => /friends forever/i.test(card?.oracle_text || '');

// Whether two eligible cards may actually share the command zone — a second
// commander needs a real rules reason, not just "also eligible": the plain
// Partner keyword (any two Partner cards), Friends forever (same idea, a
// distinct keyword), "Partner with <name>" (must name each other
// specifically), or a Background pairing (one card reads "Choose a
// Background", the other has the Background type).
export function canPairAsCommanders(a, b) {
  if (!a || !b || a === b) return false;
  if ((choosesBackground(a) && isBackground(b)) || (choosesBackground(b) && isBackground(a))) return true;
  const aWants = partnerWithTarget(a);
  const bWants = partnerWithTarget(b);
  if (aWants || bWants) {
    if (aWants && normalizeName(aWants) !== normalizeName(b.name)) return false;
    if (bWants && normalizeName(bWants) !== normalizeName(a.name)) return false;
    return true;
  }
  if (hasPlainPartner(a) && hasPlainPartner(b)) return true;
  return hasFriendsForever(a) && hasFriendsForever(b);
}

// One line per rule violation on a single board entry; empty = clean.
// `legalities` is the entry's card's `{format: status}` map, looked up
// separately (GET /api/cards/:id/legalities, the same endpoint the card
// inspector's Formats panel already uses) and cached by the caller — search
// results don't carry legality data inline, so this never blocks on it.
export function entryIssues(entry, format, legalities) {
  const issues = [];
  const key = formatLegalityKey(format);
  const status = key && legalities ? legalities[key] : null;
  if (status === 'banned') issues.push({ level: 'illegal', code: 'banned' });
  else if (status === 'not_legal') issues.push({ level: 'illegal', code: 'notLegal' });
  else if (status === 'restricted' && entry.qty > 1) issues.push({ level: 'illegal', code: 'restricted' });
  if (!isBasicLand(entry.card)) {
    const limit = copyLimit(format);
    if (entry.qty > limit) issues.push({ level: 'illegal', code: 'tooManyCopies', limit });
  }
  return issues;
}

export const totalCopies = (entries) => entries.reduce((n, e) => n + (Number(e.qty) || 0), 0);

// Deck-size state: 'valid' | 'warning' (below minimum / incomplete) |
// 'illegal' (over a hard maximum). Commander-family formats have a hard
// 100-card target (over OR under is noteworthy, but only over is illegal —
// under is an incomplete-deck warning); everything else just has a soft
// 60-card minimum with no hard ceiling.
export function deckSizeState(format, count) {
  if (isSingletonFormat(format)) {
    if (count > 100) return { state: 'illegal', code: 'commanderOver', count };
    if (count < 100) return { state: 'warning', code: 'commanderUnder', count, missing: 100 - count };
    return { state: 'valid', code: 'commanderComplete', count };
  }
  if (count < 60) return { state: 'warning', code: 'belowMinimum', count, missing: 60 - count };
  return { state: 'valid', code: 'minimumMet', count };
}

// Card-type bucket for the Deck Box's grouped display (brief Part 7).
// Checked in this order so an artifact creature lands under Creatures and a
// land with other types still reads as a Land, matching normal deckbuilding
// convention.
const GROUPS = ['Creature', 'Land', 'Instant', 'Sorcery', 'Enchantment', 'Artifact'];
export const GROUP_ORDER = ['Creature', 'Instant', 'Sorcery', 'Enchantment', 'Artifact', 'Land', 'Other'];
export function groupKeyFor(card) {
  const subtypes = Array.isArray(card?.subtypes) ? card.subtypes : [];
  return GROUPS.find((g) => subtypes.includes(g)) || 'Other';
}

// "qty Name" lines, one per board entry — the decklist_text / list_text
// import format both /api/decks and /api/lists already parse.
export function toDecklistText(entries) {
  return entries.map((e) => `${e.qty} ${e.card.name}`).join('\n');
}
