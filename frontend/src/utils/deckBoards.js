import { buildDeckExport } from './deckText.js';

export const BOARD_KEYS = ['main', 'sideboard', 'maybeboard'];
const HEADERS = { main: 'Main', sideboard: 'Sideboard', maybeboard: 'Maybeboard' };
const normalized = (name) => String(name || '').trim().toLocaleLowerCase();
export const boardCards = (deck, board) => board === 'main'
  ? (deck.mainboard || deck.cards || []) : (deck[board] || []);
export const boardsReadOnly = (deck) => !!deck.checked_out || deck.source === 'moxfield';
export const boardEnabled = (deck, board) => board === 'main' ||
  Boolean(deck[`${board}_enabled`] ?? boardCards(deck, board).length);

export function buildDeckBoardsExport(deck, format = 'mtga') {
  return buildDeckExport(
    format === 'buylist' ? deck.cards : boardCards(deck, 'main'),
    format,
    boardEnabled(deck, 'sideboard') ? boardCards(deck, 'sideboard') : [],
  );
}

export function boardPayload(deck) {
  return {
    ...Object.fromEntries(BOARD_KEYS.map(board => [board, boardCards(deck, board).map(c => ({
      card_id: c.card_id ?? c.id, quantity: c.quantity,
    }))])),
    sideboard_enabled: boardEnabled(deck, 'sideboard'),
    maybeboard_enabled: boardEnabled(deck, 'maybeboard'),
  };
}

export function updateBoardPayload(deck, board, cardId, quantity) {
  const payload = boardPayload(deck);
  payload[board] = payload[board].filter(card => card.card_id !== cardId);
  if (quantity > 0) payload[board].push({ card_id: cardId, quantity });
  return payload;
}

export function boardsText(deck) {
  const identities = new Map();
  for (const card of BOARD_KEYS.flatMap(board => boardCards(deck, board))) {
    const name = normalized(card.name);
    if (!identities.has(name)) identities.set(name, new Set());
    identities.get(name).add(card.card_id ?? card.id);
  }
  return BOARD_KEYS.map(board => `${HEADERS[board]}\n${boardCards(deck, board)
    .map(c => `${c.quantity} ${c.name}${identities.get(normalized(c.name)).size > 1 ? ` [id:${c.card_id ?? c.id}]` : ''}`).join('\n')}`).join('\n\n');
}

// Every nonblank line must be accounted for before a replacement can be sent.
// ID annotations round-trip separate printings even when their names are equal.
export async function resolveBoardsText(text, deck, search) {
  const result = { main: [], sideboard: [], maybeboard: [] };
  const errors = [];
  const known = BOARD_KEYS.flatMap(board => boardCards(deck, board));
  const searches = new Map();
  let board = 'main';
  for (const [index, raw] of String(text).split(/\r?\n/).entries()) {
    const line = raw.trim();
    if (!line) continue;
    const header = line.replace(/:$/, '').toLowerCase();
    const section = new Map([['main', 'main'], ['mainboard', 'main'], ['main deck', 'main'], ['deck', 'main'], ['sideboard', 'sideboard'], ['maybeboard', 'maybeboard']]).get(header);
    if (section) { board = section; continue; }
    const match = line.match(/^(\d+)x?\s+(.+?)(?:\s+\[id:([^\]]+)\])?$/i);
    const quantity = Number(match?.[1]);
    if (!match || !Number.isSafeInteger(quantity) || quantity <= 0 || quantity > 2147483647) {
      errors.push({ line: index + 1, name: line, reason: 'invalid' });
      continue;
    }
    const name = match[2].trim();
    let candidates = known.filter(c => normalized(c.name) === normalized(name) &&
      (!match[3] || String(c.card_id ?? c.id) === match[3]));
    if (!candidates.length && !match[3]) {
      const key = normalized(name);
      if (!searches.has(key)) searches.set(key, search(name));
      candidates = (await searches.get(key)).filter(c => normalized(c.name) === key);
      // A new name uses the collection search's preferred printing. Existing
      // ambiguous printings must retain their explicit ID annotation instead.
      candidates = candidates.slice(0, 1);
    }
    const ids = [...new Set(candidates.map(c => c.card_id ?? c.id).filter(Boolean))];
    if (ids.length !== 1) {
      errors.push({ line: index + 1, name, reason: ids.length ? 'ambiguous' : 'unmatched' });
      continue;
    }
    const existing = result[board].find(c => c.card_id === ids[0]);
    if (existing) {
      existing.quantity += quantity;
      if (existing.quantity > 2147483647) errors.push({ line: index + 1, name, reason: 'invalid' });
    } else result[board].push({ card_id: ids[0], quantity });
  }
  return { boards: result, errors };
}
