// State for the Commander Wheel's set picker and the commander pool it loads.
import { useEffect, useMemo, useState } from 'react';
import { masterSets } from './commanderWheel.js';
import { fetchCommanderPool } from './commanderPool.js';

const PICKED_KEY = 'scrybox.commanderWheel.sets';
const OWNED_KEY = 'scrybox.commanderWheel.ownedOnly';

function readPicked() {
  try {
    const stored = JSON.parse(localStorage.getItem(PICKED_KEY) || '[]');
    return Array.isArray(stored) ? stored.filter(code => typeof code === 'string') : [];
  } catch {
    return []; // corrupt or blocked storage: start with no sets
  }
}

function readOwnedOnly() {
  try { return localStorage.getItem(OWNED_KEY) === '1'; } catch { return false; }
}

function store(key, value) {
  try { localStorage.setItem(key, value); } catch { /* private mode / quota: preference not kept */ }
}

function useSetFamilies() {
  const [families, setFamilies] = useState([]);
  useEffect(() => {
    fetch('/api/sets?game=mtg&lang=en&tree=1')
      .then(r => (r.ok ? r.json() : []))
      .then(tree => setFamilies(masterSets(tree)))
      .catch(() => setFamilies([]));
  }, []);
  return families;
}

function selectionOf(pickedFamilies) {
  return {
    codes: [...new Set(pickedFamilies.flatMap(f => f.codes))],
    rootCodes: pickedFamilies.map(f => f.code),
    fallbackDates: pickedFamilies.map(f => f.released).filter(Boolean),
  };
}

function useLoadedPool(selection, errorText) {
  const [cards, setCards] = useState([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const key = `${selection.codes.join(',')}|${selection.fallbackDates.join(',')}`;
  useEffect(() => {
    const ctl = new AbortController();
    setLoading(true);
    setError('');
    fetchCommanderPool(selection, ctl.signal)
      .then(setCards)
      .catch(e => { if (e.name !== 'AbortError') { setError(errorText); setCards([]); } })
      .finally(() => { if (!ctl.signal.aborted) setLoading(false); });
    return () => ctl.abort();
    // Keyed on the selection's content; the object itself is rebuilt each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [key]);
  return { cards, loading, error };
}

export function useCommanderPool(errorText) {
  const families = useSetFamilies();
  const [picked, setPicked] = useState(readPicked);
  const [ownedOnly, setOwnedOnly] = useState(readOwnedOnly);
  useEffect(() => store(PICKED_KEY, JSON.stringify(picked)), [picked]);
  useEffect(() => store(OWNED_KEY, ownedOnly ? '1' : '0'), [ownedOnly]);

  const pickedFamilies = useMemo(() => families.filter(f => picked.includes(f.code)), [families, picked]);
  const selection = selectionOf(pickedFamilies);
  const { cards, loading, error } = useLoadedPool(selection, errorText);
  // owned_qty counts every printing of the name, so any copy qualifies.
  const pool = useMemo(() => (ownedOnly ? cards.filter(c => (c.owned_qty || 0) > 0) : cards), [cards, ownedOnly]);
  const toggleSet = code => setPicked(p => (p.includes(code) ? p.filter(c => c !== code) : [...p, code]));

  return {
    families, picked, pickedFamilies, toggleSet, ownedOnly, setOwnedOnly,
    pool, totalCount: cards.length, allSets: selection.codes.length === 0, loading, error,
  };
}
