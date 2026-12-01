// "Start a deck" for a Commander Wheel result.
import { deckNameFor } from './commanderWheel.js';

// decklist_text is the create-time import path: it adds the card even when it
// isn't owned yet (the single-card add route enforces ownership), so a rolled
// commander always lands in the new deck. Returns { id, landed }.
export async function createWheelDeck(card, description) {
  const res = await fetch('/api/decks', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      name: deckNameFor(card),
      description,
      format: 'Commander / EDH',
      category: 'Casual',
      target_size: 100,
      decklist_text: `1 ${card.name}`,
    }),
  });
  const created = await res.json().catch(() => ({}));
  if (!res.ok || !created.id) throw new Error(`create deck ${res.status}`);
  // A failed read-back only costs the toast wording, never the new deck.
  const deck = await fetch(`/api/decks/${created.id}`).then(r => (r.ok ? r.json() : null)).catch(() => null);
  const landed = Array.isArray(deck?.cards) && deck.cards.length > 0;
  return { id: created.id, landed };
}
