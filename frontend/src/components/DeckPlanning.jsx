import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { Check, Crown, Minus, Play, Plus, Search, SlidersHorizontal, Trash2, X } from 'lucide-react';
import { useT } from '../utils/i18n';
import CardImage from './CardImage';
import LoadMore from './LoadMore';
import MultiSelectDropdown from './MultiSelectDropdown';
import ColorPicker from './ColorPicker';
import Field from './FilterField';
import CardInspectorModal from './CardInspectorModal';
import OverflowMenu from './OverflowMenu';
import { MTG_FORMATS } from '../utils/deckFormats';
import { CARD_TYPES, MANA_VALUES, RARITY_ORDER } from '../utils/mtgFilters';
import { COMMON_SUBTYPES, EMPTY_SEARCH_FILTERS, SEARCH_RARITIES, compileSearchFilters, countSearchFilters } from '../utils/searchFilters';
import { bottomsOwed, buildLibrary, deal, isCommanderDeck, putOnBottom } from '../utils/mulligan';
import {
  canPairAsCommanders, copyLimit, deckSizeState, entryIssues, formatLegalityKey, GROUP_ORDER, groupKeyFor, isBasicLand, isCommanderEligible,
  isSingletonFormat, MAX_COMMANDERS, toDecklistText, totalCopies,
} from '../utils/deckPlanningRules';

// Deck Box width: a plain layout preference (not deck content), so it gets
// its own unscoped localStorage key rather than the per-user draft key below.
const WIDTH_STORAGE_KEY = 'scrybox.deckPlanningBoxWidth';
const MIN_DECKBOX_WIDTH = 280;
const MAX_DECKBOX_WIDTH = 560;
const DEFAULT_DECKBOX_WIDTH = 340;
const clampWidth = (w) => Math.min(MAX_DECKBOX_WIDTH, Math.max(MIN_DECKBOX_WIDTH, w));

const PAGE_LIMIT = 60;
const SORTS = ['name_asc', 'name_desc', 'mv_asc', 'mv_desc', 'rarity'];

// The underlying search (scope=internet) has no sort hook of its own — this
// orders whatever page(s) have been fetched so far, client-side.
function sortCards(list, sort) {
  const byName = (a, b) => String(a.name).localeCompare(String(b.name));
  const rarityRank = (c) => {
    const i = RARITY_ORDER.findIndex((r) => r.toLowerCase() === String(c.rarity).toLowerCase());
    return i < 0 ? RARITY_ORDER.length : i;
  };
  const arr = [...list];
  switch (sort) {
    case 'name_desc': return arr.sort((a, b) => -byName(a, b));
    case 'mv_asc': return arr.sort((a, b) => (Number(a.cmc) || 0) - (Number(b.cmc) || 0) || byName(a, b));
    case 'mv_desc': return arr.sort((a, b) => (Number(b.cmc) || 0) - (Number(a.cmc) || 0) || byName(a, b));
    case 'rarity': return arr.sort((a, b) => rarityRank(a) - rarityRank(b) || byName(a, b));
    default: return arr.sort(byName);
  }
}

const DRAFT_PREFIX = 'scrybox.deckPlanningDraft.';
const DRAFT_DEBOUNCE_MS = 500;

function DeckPlanning({ showToast, onNavigate, user }) {
  const { t } = useT();

  // Which Deck Box tab is active; drives what clicking a catalog card adds to.
  const [board, setBoard] = useState('main');
  const [mobilePane, setMobilePane] = useState('catalog');

  // Deck Box width, draggable via the divider between the two panes.
  const [deckBoxWidth, setDeckBoxWidth] = useState(() => {
    const stored = Number(localStorage.getItem(WIDTH_STORAGE_KEY));
    return Number.isFinite(stored) && stored > 0 ? clampWidth(stored) : DEFAULT_DECKBOX_WIDTH;
  });
  const [dragging, setDragging] = useState(false);
  const dragStart = useRef(null);

  useEffect(() => { localStorage.setItem(WIDTH_STORAGE_KEY, String(deckBoxWidth)); }, [deckBoxWidth]);
  useEffect(() => {
    if (!dragging) return undefined;
    const onMove = (e) => {
      if (!dragStart.current) return;
      const delta = dragStart.current.pointerX - e.clientX;
      setDeckBoxWidth(clampWidth(dragStart.current.startWidth + delta));
    };
    const onUp = () => { dragStart.current = null; setDragging(false); };
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    return () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
    };
  }, [dragging]);
  const startDrag = (e) => { dragStart.current = { pointerX: e.clientX, startWidth: deckBoxWidth }; setDragging(true); };
  const nudge = (e) => {
    if (e.key === 'ArrowLeft') setDeckBoxWidth((w) => clampWidth(w + 16));
    else if (e.key === 'ArrowRight') setDeckBoxWidth((w) => clampWidth(w - 16));
  };

  // Deck format — declared early because the catalog's Format Legal filter
  // needs it; the Deck Box section below just reuses this same state.
  const [format, setFormat] = useState(MTG_FORMATS[0]);

  // --- Catalog: search text (debounced), filters, client-side sort --------
  const [text, setText] = useState('');
  const [debouncedText, setDebouncedText] = useState('');
  useEffect(() => {
    const timer = setTimeout(() => setDebouncedText(text.trim()), 300);
    return () => clearTimeout(timer);
  }, [text]);

  const [sort, setSort] = useState('name_asc');
  const [filters, setFilters] = useState(EMPTY_SEARCH_FILTERS);
  const setF = (key) => (v) => setFilters((f) => ({ ...f, [key]: v }));

  // Set options for the Set filter — every known set, not just ones the user
  // owns (this is a browse-all catalog, not the Collection filter panel it
  // otherwise mirrors), same fetch Add Cards > Search already does.
  const [setOptions, setSetOptions] = useState([]);
  useEffect(() => {
    let cancelled = false;
    fetch('/api/sets?lang=en')
      .then((r) => (r.ok ? r.json() : []))
      .then((rows) => {
        if (cancelled) return;
        setSetOptions([...rows]
          .sort((a, b) => String(b.release_date || '').localeCompare(String(a.release_date || '')))
          .map((s) => {
            const code = String(s.set_code || s.id || '').replace(/^mtg-/, '').toLowerCase();
            return { value: code, label: `${s.name} (${code.toUpperCase()})` };
          })
          .filter((o) => o.value));
      })
      .catch(() => {});
    return () => { cancelled = true; };
  }, []);
  // Off by default (brief Part 4): only shows cards whose legality status is
  // exactly "legal" for the selected deck format — Scryfall's bare `f:<key>`
  // clause already excludes not_legal/banned/restricted on its own, so this
  // needs no extra logic beyond appending it.
  const [formatLegalOnly, setFormatLegalOnly] = useState(false);
  const formatKey = formatLegalityKey(format);
  const filterClause = useMemo(() => {
    const base = compileSearchFilters(filters);
    const legal = formatLegalOnly && formatKey ? `f:${formatKey}` : '';
    return [base, legal].filter(Boolean).join(' ');
  }, [filters, formatLegalOnly, formatKey]);
  // Owned isn't a Scryfall-queryable field (it's this app's own collection
  // join), so it filters the already-fetched page client-side rather than
  // going into the server `filters` clause — same precedent as Add Cards'
  // "Added" chip.
  const [ownedOnly, setOwnedOnly] = useState(false);
  const activeFilterCount = countSearchFilters(filters) + (formatLegalOnly ? 1 : 0) + (ownedOnly ? 1 : 0);
  const [showFilters, setShowFilters] = useState(false);
  const clearAllFilters = () => { setFilters(EMPTY_SEARCH_FILTERS); setFormatLegalOnly(false); setOwnedOnly(false); };

  const [rawCards, setRawCards] = useState([]);
  const cards = useMemo(() => {
    const sorted = sortCards(rawCards, sort);
    return ownedOnly ? sorted.filter((c) => c.owned_qty > 0) : sorted;
  }, [rawCards, sort, ownedOnly]);
  const [page, setPage] = useState(1);
  const [hasMore, setHasMore] = useState(false);
  const [total, setTotal] = useState(null);
  const [loading, setLoading] = useState(true);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState(false);
  const reqRef = useRef(0);

  const fetchPage = useCallback(async (pageNum) => {
    const params = new URLSearchParams({ page: String(pageNum), limit: String(PAGE_LIMIT) });
    if (debouncedText) params.set('name', debouncedText);
    if (filterClause) params.set('filters', filterClause);
    const res = await fetch(`/api/deckplanning/catalog?${params.toString()}`);
    if (!res.ok) throw new Error('catalog request failed');
    const data = await res.json();
    const reported = parseInt(res.headers.get('X-Total-Count'), 10);
    return { data: Array.isArray(data) ? data : [], total: Number.isFinite(reported) ? reported : null };
  }, [debouncedText, filterClause]);

  useEffect(() => {
    const reqId = ++reqRef.current;
    setLoading(true);
    setError(false);
    fetchPage(1)
      .then(({ data, total: t2 }) => {
        if (reqId !== reqRef.current) return;
        setRawCards(data);
        setTotal(t2);
        setPage(1);
        setHasMore(t2 != null ? data.length < t2 : data.length >= PAGE_LIMIT);
      })
      .catch(() => {
        if (reqId !== reqRef.current) return;
        setRawCards([]);
        setError(true);
      })
      .finally(() => { if (reqId === reqRef.current) setLoading(false); });
  }, [fetchPage]);

  const loadMore = async () => {
    if (loadingMore) return;
    setLoadingMore(true);
    try {
      const { data, total: t2 } = await fetchPage(page + 1);
      setRawCards((prev) => {
        const seen = new Set(prev.map((c) => c.id));
        const merged = [...prev, ...data.filter((c) => !seen.has(c.id))];
        setHasMore(t2 != null ? merged.length < t2 : data.length >= PAGE_LIMIT);
        return merged;
      });
      if (t2 != null) setTotal(t2);
      setPage((p) => p + 1);
    } catch {
      showToast?.(t('deckPlanning.errLoadCatalog'));
    } finally {
      setLoadingMore(false);
    }
  };

  // --- Deck Box: name/format/boards, autosaved per-user -------------------
  const draftKey = `${DRAFT_PREFIX}${user?.id ?? 'anon'}`;
  const [deckName, setDeckName] = useState('');
  const [mainboard, setMainboard] = useState([]); // [{ card, qty }]
  const [sideboard, setSideboard] = useState([]);
  const [commanderIds, setCommanderIds] = useState([]); // up to MAX_COMMANDERS card ids, Mainboard only
  const [draftLoaded, setDraftLoaded] = useState(false);

  useEffect(() => {
    setDraftLoaded(false);
    try {
      const raw = localStorage.getItem(draftKey);
      const draft = raw ? JSON.parse(raw) : null;
      setDeckName(draft?.deckName || '');
      setFormat(draft?.format || MTG_FORMATS[0]);
      setMainboard(Array.isArray(draft?.mainboard) ? draft.mainboard : []);
      setSideboard(Array.isArray(draft?.sideboard) ? draft.sideboard : []);
      setCommanderIds(Array.isArray(draft?.commanderIds) ? draft.commanderIds : []);
    } catch {
      setDeckName(''); setFormat(MTG_FORMATS[0]); setMainboard([]); setSideboard([]); setCommanderIds([]);
    }
    setDraftLoaded(true);
  }, [draftKey]);

  // Debounced autosave; skipped until the load above has actually run, so
  // the empty initial state can't clobber a saved draft on mount.
  useEffect(() => {
    if (!draftLoaded) return undefined;
    const timer = setTimeout(() => {
      localStorage.setItem(draftKey, JSON.stringify({ deckName, format, mainboard, sideboard, commanderIds }));
    }, DRAFT_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [draftKey, draftLoaded, deckName, format, mainboard, sideboard, commanderIds]);

  // Commander only means something in a singleton format, and a marked card
  // has to still actually be in the Mainboard — prune on either change
  // instead of leaving a stale id that no longer points at anything shown.
  useEffect(() => {
    if (!isSingletonFormat(format)) {
      if (commanderIds.length) setCommanderIds([]);
      return;
    }
    const present = new Set(mainboard.map((e) => e.card.id));
    setCommanderIds((prev) => {
      const next = prev.filter((id) => present.has(id));
      return next.length === prev.length ? prev : next;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps -- only re-prune when format or mainboard membership actually changes
  }, [format, mainboard]);

  const toggleCommander = (card) => {
    setCommanderIds((prev) => {
      if (prev.includes(card.id)) return prev.filter((id) => id !== card.id);
      if (prev.length >= MAX_COMMANDERS) {
        showToast?.(t('deckPlanning.commanderLimitReached', { max: MAX_COMMANDERS }));
        return prev;
      }
      // Adding a second commander needs a real rules reason (Partner,
      // Friends forever, Partner with <name>, or a Background pairing) —
      // "also eligible" alone isn't enough.
      if (prev.length === 1) {
        const existing = mainboard.find((e) => e.card.id === prev[0])?.card;
        if (existing && !canPairAsCommanders(existing, card)) {
          showToast?.(t('deckPlanning.commandersCannotPair', { a: existing.name, b: card.name }));
          return prev;
        }
      }
      return [...prev, card.id];
    });
  };

  // Legality is fetched lazily per card (the same /api/cards/:id/legalities
  // endpoint the card inspector's Formats panel already uses) — search
  // results don't carry it inline, and the whole catalog page never needs
  // it, only cards actually placed in a board.
  const [legalityCache, setLegalityCache] = useState({});
  const fetchLegalities = useCallback((card) => {
    if (!card?.id || legalityCache[card.id] !== undefined) return;
    setLegalityCache((prev) => ({ ...prev, [card.id]: null }));
    fetch(`/api/cards/${encodeURIComponent(card.id)}/legalities`)
      .then((r) => (r.ok ? r.json() : null))
      .then((d) => setLegalityCache((prev) => ({ ...prev, [card.id]: d?.legalities || {} })))
      .catch(() => setLegalityCache((prev) => ({ ...prev, [card.id]: {} })));
  }, [legalityCache]);

  const boardState = (key) => (key === 'main' ? [mainboard, setMainboard] : [sideboard, setSideboard]);

  const addToBoard = (card, boardKey) => {
    fetchLegalities(card);
    const [, setBoard] = boardState(boardKey);
    const limit = copyLimit(format);
    const basic = isBasicLand(card);
    setBoard((prev) => {
      const idx = prev.findIndex((e) => e.card.id === card.id);
      if (idx >= 0) {
        if (!basic && prev[idx].qty >= limit) {
          showToast?.(t('deckPlanning.copyLimitReached', { limit }));
          return prev;
        }
        const next = [...prev];
        next[idx] = { ...next[idx], qty: next[idx].qty + 1 };
        return next;
      }
      return [...prev, { card, qty: 1 }];
    });
  };

  const changeQty = (boardKey, cardId, delta) => {
    const [, setBoard] = boardState(boardKey);
    const limit = copyLimit(format);
    setBoard((prev) => {
      const idx = prev.findIndex((e) => e.card.id === cardId);
      if (idx < 0) return prev;
      const entry = prev[idx];
      const nextQty = entry.qty + delta;
      if (nextQty <= 0) return prev.filter((_, i) => i !== idx);
      if (delta > 0 && !isBasicLand(entry.card) && nextQty > limit) {
        showToast?.(t('deckPlanning.copyLimitReached', { limit }));
        return prev;
      }
      const next = [...prev];
      next[idx] = { ...entry, qty: nextQty };
      return next;
    });
  };

  const removeFromBoard = (boardKey, cardId) => {
    const [, setBoard] = boardState(boardKey);
    setBoard((prev) => prev.filter((e) => e.card.id !== cardId));
  };

  const clickCatalogCard = (card) => addToBoard(card, board);

  // The catalog Add button's label tracks the card's real quantity in the
  // active board live (not a timed flash) — "Add" at 0, "Added N" once some
  // are in, "At Max" (and disabled) once the format's copy limit is hit, so
  // re-hovering a card later still shows its true state, not a stale one.
  const activeBoardEntries = board === 'main' ? mainboard : sideboard;
  const qtyInActiveBoard = (card) => activeBoardEntries.find((e) => e.card.id === card.id)?.qty || 0;
  const isMaxedInActiveBoard = (card) => !isBasicLand(card) && qtyInActiveBoard(card) >= copyLimit(format);

  // A brief press-pulse for tactile click feedback, independent of the
  // label above (which is always correct on its own).
  const [pulseId, setPulseId] = useState(null);
  const pulseTimer = useRef(null);
  const addFromCatalog = (card) => {
    clickCatalogCard(card);
    clearTimeout(pulseTimer.current);
    setPulseId(card.id);
    pulseTimer.current = setTimeout(() => setPulseId(null), 350);
  };
  useEffect(() => () => clearTimeout(pulseTimer.current), []);

  const [inspecting, setInspecting] = useState(null);
  const openInspector = (card) => setInspecting({ ...card, card_id: card.id });

  const clearDraft = () => {
    if (!window.confirm(t('deckPlanning.confirmClear'))) return;
    setDeckName('');
    setFormat(MTG_FORMATS[0]);
    setMainboard([]);
    setSideboard([]);
    setCommanderIds([]);
    localStorage.removeItem(draftKey);
    showToast?.(t('deckPlanning.cleared'));
  };

  const activeEntries = board === 'main' ? mainboard : sideboard;
  // Commander(s) are pulled out of their normal type group and pinned above
  // everything else — Sideboard never has commanders, so this is a no-op there.
  const commanderEntries = useMemo(
    () => (board === 'main' ? mainboard.filter((e) => commanderIds.includes(e.card.id)) : []),
    [board, mainboard, commanderIds],
  );
  const grouped = useMemo(() => {
    const rest = board === 'main' ? activeEntries.filter((e) => !commanderIds.includes(e.card.id)) : activeEntries;
    const byGroup = Object.fromEntries(GROUP_ORDER.map((g) => [g, []]));
    for (const entry of rest) byGroup[groupKeyFor(entry.card)].push(entry);
    for (const g of GROUP_ORDER) byGroup[g].sort((a, b) => a.card.name.localeCompare(b.card.name));
    return GROUP_ORDER.map((g) => [g, byGroup[g]]).filter(([, list]) => list.length > 0);
  }, [activeEntries, board, commanderIds]);

  const mainCount = totalCopies(mainboard);
  const sideCount = totalCopies(sideboard);
  const sizeState = deckSizeState(format, mainCount);

  // --- Draw a Hand: Mainboard only, reusing Deck Builder's own mulligan
  // logic (utils/mulligan.js) rather than a second implementation. ---------
  const [showSimulator, setShowSimulator] = useState(false);
  useEffect(() => {
    if (!showSimulator) return undefined;
    const onKey = (e) => { if (e.key === 'Escape') setShowSimulator(false); };
    document.addEventListener('keydown', onKey);
    return () => document.removeEventListener('keydown', onKey);
  }, [showSimulator]);
  const [simLibrary, setSimLibrary] = useState([]);
  const [hand, setHand] = useState([]);
  const [commandZone, setCommandZone] = useState([]);
  const [mulliganCount, setMulliganCount] = useState(0);
  const [toBottom, setToBottom] = useState(0);
  const simCommander = isCommanderDeck({ format }, commanderIds);

  // Marked commanders never enter the library at all (buildLibrary routes
  // them to its own commandZone return value instead) — "keep it out of the
  // hand drawing" is enforced here, not by filtering the drawn hand after
  // the fact.
  const dealFresh = () => {
    const rows = mainboard.map((e) => ({ ...e.card, quantity: e.qty }));
    const { library, commandZone: zone } = buildLibrary(rows, commanderIds);
    setCommandZone(zone);
    return deal(library);
  };
  const startSimulator = () => {
    if (!mainboard.length) { showToast?.(t('deckPlanning.noMainboardToDraw')); return; }
    const dealt = dealFresh();
    setSimLibrary(dealt.library);
    setHand(dealt.hand);
    setMulliganCount(0);
    setToBottom(0);
    setShowSimulator(true);
  };
  const handleMulligan = () => {
    const next = mulliganCount + 1;
    const dealt = dealFresh();
    setSimLibrary(dealt.library);
    setHand(dealt.hand);
    setMulliganCount(next);
    setToBottom(bottomsOwed(next, simCommander));
  };
  const handleBottomCard = (idx) => {
    if (toBottom <= 0) return;
    const r = putOnBottom(hand, simLibrary, idx);
    setHand(r.hand);
    setSimLibrary(r.library);
    setToBottom((n) => n - 1);
  };

  // --- Create Deck / Add To List / Export ---------------------------------
  const downloadFile = (filename, content, mime) => {
    const blob = new Blob([content], { type: mime });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = filename;
    a.click();
    URL.revokeObjectURL(url);
  };
  const safeFileBase = () => (deckName.trim() || 'Untitled Deck').replace(/[^\w.-]+/g, '_');

  const createDeck = async () => {
    if (!mainboard.length && !sideboard.length) { showToast?.(t('deckPlanning.nothingToExport')); return; }
    // decklist_text's import now understands "Sideboard"/"Maybeboard" section
    // headers (Scrybox added real sideboard support upstream) — cards before
    // any header default to the mainboard, so one combined import carries
    // both boards in a single POST /api/decks call.
    const lines = [toDecklistText(mainboard)];
    if (sideboard.length) lines.push('', 'Sideboard', toDecklistText(sideboard));
    try {
      const res = await fetch('/api/decks', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: deckName.trim() || 'Untitled Deck',
          format,
          target_size: isSingletonFormat(format) ? 100 : 60,
          decklist_text: lines.join('\n'),
        }),
      });
      if (!res.ok) throw new Error();
      showToast?.(t('deckPlanning.deckCreated'));
      onNavigate?.('deckbuilder');
    } catch {
      showToast?.(t('deckPlanning.errCreateDeck'));
    }
  };

  const addToList = async () => {
    const all = [...mainboard, ...sideboard];
    if (!all.length) { showToast?.(t('deckPlanning.nothingToExport')); return; }
    try {
      const res = await fetch('/api/lists', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ name: deckName.trim() || 'Untitled Deck', list_text: toDecklistText(all) }),
      });
      if (!res.ok) throw new Error();
      showToast?.(sideboard.length ? t('deckPlanning.addedToListFlatNote') : t('deckPlanning.addedToList'));
      onNavigate?.('lists');
    } catch {
      showToast?.(t('deckPlanning.errAddToList'));
    }
  };

  const exportJson = () => {
    if (!mainboard.length && !sideboard.length) { showToast?.(t('deckPlanning.nothingToExport')); return; }
    const payload = {
      name: deckName.trim() || 'Untitled Deck',
      format,
      mainboard: mainboard.map((e) => ({ name: e.card.name, oracle_id: e.card.oracle_id || null, quantity: e.qty })),
      sideboard: sideboard.map((e) => ({ name: e.card.name, oracle_id: e.card.oracle_id || null, quantity: e.qty })),
    };
    downloadFile(`${safeFileBase()}.json`, JSON.stringify(payload, null, 2), 'application/json');
  };
  const exportText = () => {
    if (!mainboard.length && !sideboard.length) { showToast?.(t('deckPlanning.nothingToExport')); return; }
    const lines = [toDecklistText(mainboard)];
    if (sideboard.length) lines.push('', 'Sideboard', toDecklistText(sideboard));
    downloadFile(`${safeFileBase()}.txt`, lines.join('\n'), 'text/plain');
  };

  const menuItem = { all: 'unset', cursor: 'pointer', padding: '0.5rem 0.75rem', borderRadius: 'var(--radius-sm)', fontSize: '0.85rem', color: 'var(--text-strong)', display: 'flex', alignItems: 'center', gap: '0.5rem' };

  // Shared between the pinned Commander section and the normal type groups —
  // the crown toggle only ever shows on Mainboard, in a singleton format,
  // for a card that's actually commander-eligible.
  const renderDeckRow = (entry) => {
    const issues = entryIssues(entry, format, legalityCache[entry.card.id]);
    const isCommander = commanderIds.includes(entry.card.id);
    const showCommanderToggle = board === 'main' && isSingletonFormat(format) && isCommanderEligible(entry.card);
    return (
      <div key={entry.card.id} className="dp-deckbox-row">
        {showCommanderToggle && (
          <button type="button" className={`dp-commander-toggle${isCommander ? ' active' : ''}`}
            aria-pressed={isCommander}
            aria-label={isCommander ? t('deckPlanning.unmarkCommander', { name: entry.card.name }) : t('deckPlanning.markCommander', { name: entry.card.name })}
            title={isCommander ? t('deckPlanning.unmarkCommander', { name: entry.card.name }) : t('deckPlanning.markCommander', { name: entry.card.name })}
            onClick={() => toggleCommander(entry.card)}>
            <Crown size={13} />
          </button>
        )}
        <button type="button" className="dp-deckbox-row-name" onClick={() => openInspector(entry.card)}>
          {entry.card.name}
          {entry.card.cmc != null && <span className="dp-deckbox-row-mv">{entry.card.cmc}</span>}
        </button>
        <div className="dp-deckbox-qty">
          <button type="button" aria-label={t('deckPlanning.decreaseQty', { name: entry.card.name })} onClick={() => changeQty(board, entry.card.id, -1)}><Minus size={12} /></button>
          <span>{entry.qty}</span>
          <button type="button" aria-label={t('deckPlanning.increaseQty', { name: entry.card.name })} onClick={() => changeQty(board, entry.card.id, 1)}><Plus size={12} /></button>
          <button type="button" aria-label={t('deckPlanning.removeCard', { name: entry.card.name })} className="dp-deckbox-remove" onClick={() => removeFromBoard(board, entry.card.id)}><X size={13} /></button>
        </div>
        {issues.length > 0 && (
          <div className="dp-deckbox-issues">
            {issues.map((iss, i) => <span key={i} className="dp-issue">{t(`deckPlanning.issue.${iss.code}`, { limit: iss.limit })}</span>)}
          </div>
        )}
      </div>
    );
  };

  return (
    <div className="dp-view">
      <div className="dp-mobile-switch" role="tablist" aria-label={t('deckPlanning.mobileSwitchLabel')}>
        <button type="button" role="tab" aria-selected={mobilePane === 'catalog'} className={`dp-mobile-tab${mobilePane === 'catalog' ? ' active' : ''}`} onClick={() => setMobilePane('catalog')}>
          {t('deckPlanning.catalogTitle')}
        </button>
        <button type="button" role="tab" aria-selected={mobilePane === 'deckbox'} className={`dp-mobile-tab${mobilePane === 'deckbox' ? ' active' : ''}`} onClick={() => setMobilePane('deckbox')}>
          {t('deckPlanning.deckBoxTitle')}
        </button>
      </div>

      <div className="dp-layout" style={{ '--dp-deckbox-width': `${deckBoxWidth}px` }}>
        <section className="dp-catalog" data-mobile-hidden={mobilePane !== 'catalog'}>
          <div className="dp-catalog-toolbar glass-panel">
            <div className="deck-toolbar-search dp-catalog-search">
              <Search size={16} />
              <input
                type="search"
                enterKeyHint="search"
                className="input-control"
                placeholder={t('deckPlanning.searchPlaceholder')}
                value={text}
                onChange={(e) => setText(e.target.value)}
                aria-label={t('deckPlanning.searchPlaceholder')}
              />
              {text && (
                <button type="button" className="deck-toolbar-clear" aria-label={t('addsearch.clear')} onClick={() => setText('')}>
                  <X size={13} />
                </button>
              )}
            </div>
            <select className="select-control dp-catalog-sort" aria-label={t('deckPlanning.sortLabel')} value={sort} onChange={(e) => setSort(e.target.value)}>
              {SORTS.map((s) => <option key={s} value={s}>{t(`deckPlanning.sort.${s}`)}</option>)}
            </select>
            <button type="button" className={`deck-chip deck-chip-btn ${showFilters || activeFilterCount ? 'on' : ''}`} aria-expanded={showFilters} onClick={() => setShowFilters((s) => !s)}>
              <SlidersHorizontal size={13} />
              {t('collection.filters')}
              {activeFilterCount > 0 && <span className="deck-chip-count">{activeFilterCount}</span>}
            </button>
          </div>

          {showFilters && (
            <div className="glass-panel dp-catalog-filters-panel">
              <div className="mtg-color-row">
                <Field label={t('mtg.color')}>
                  <ColorPicker label={t('mtg.color')} value={filters.colors} onChange={setF('colors')} mode={filters.colorMode} onModeChange={setF('colorMode')} />
                </Field>
                <Field label={t('mtg.identity')}>
                  <ColorPicker label={t('mtg.identity')} value={filters.identity} onChange={setF('identity')} withColorless={false} />
                </Field>
              </div>
              <div className="dp-catalog-filters">
                <Field label={t('mtg.cardType')}>
                  <MultiSelectDropdown label={t('mtg.cardType')} allLabel={t('collection.allTypes')} value={filters.types} onChange={setF('types')}
                    options={CARD_TYPES.filter((v) => v !== 'Tribal').map((v) => ({ value: v, label: v }))} />
                </Field>
                <Field label={t('mtg.subtype')}>
                  <MultiSelectDropdown label={t('mtg.subtype')} allLabel={t('mtg.allSubtypes')} value={filters.subtypes} onChange={setF('subtypes')}
                    options={COMMON_SUBTYPES.map((v) => ({ value: v, label: v }))} />
                </Field>
                <Field label={t('collection.fManaValue')}>
                  <MultiSelectDropdown label={t('collection.fManaValue')} allLabel={t('collection.allManaValues')} value={filters.mv} onChange={setF('mv')}
                    options={MANA_VALUES.map((v) => ({ value: v, label: v }))} />
                </Field>
                <Field label={t('collection.fRarity')}>
                  <MultiSelectDropdown label={t('collection.fRarity')} allLabel={t('collection.allRarities')} value={filters.rarities} onChange={setF('rarities')}
                    options={SEARCH_RARITIES.map((v) => ({ value: v, label: v[0].toUpperCase() + v.slice(1) }))} />
                </Field>
                <Field label={t('collection.fSet')}>
                  <MultiSelectDropdown label={t('collection.fSet')} allLabel={t('collection.allSets')} value={filters.sets} onChange={setF('sets')}
                    options={setOptions} />
                </Field>
              </div>

              <div className="dp-catalog-filters">
                <Field label={t('collection.fMinPrice')}>
                  <input type="number" min="0" inputMode="decimal" className="input-control" placeholder={t('collection.minPricePlaceholder')} value={filters.minUsd} onChange={(e) => setF('minUsd')(e.target.value)} />
                </Field>
                <Field label={t('collection.fMaxPrice')}>
                  <input type="number" min="0" inputMode="decimal" className="input-control" placeholder={t('collection.maxPricePlaceholder')} value={filters.maxUsd} onChange={(e) => setF('maxUsd')(e.target.value)} />
                </Field>
                <Field label={t('deckPlanning.formatLegalLabel')}>
                  <label className="select-control dp-format-legal-toggle" title={t('deckPlanning.formatLegalCheckbox', { format })}>
                    <input type="checkbox" checked={formatLegalOnly} disabled={!formatKey} onChange={(e) => setFormatLegalOnly(e.target.checked)} />
                    <span>{t('deckPlanning.formatLegalCheckboxShort')}</span>
                  </label>
                </Field>
                <Field label={t('deckPlanning.ownedLabel')}>
                  <label className="select-control dp-format-legal-toggle">
                    <input type="checkbox" checked={ownedOnly} onChange={(e) => setOwnedOnly(e.target.checked)} />
                    <span>{t('deckPlanning.ownedCheckboxShort')}</span>
                  </label>
                </Field>
              </div>

              {activeFilterCount > 0 && (
                <button type="button" className="btn btn-secondary dp-catalog-clear-filters" onClick={clearAllFilters}>
                  <X size={13} /> {t('collection.clearFilters')}
                </button>
              )}
            </div>
          )}

          <div className="dp-catalog-grid">
            {loading && <div className="spinner" />}
            {!loading && !error && (
              <div className="dp-catalog-count">{t('addsearch.count', { shown: cards.length, total: total != null ? total : cards.length })}</div>
            )}
            {!loading && error && <div className="dp-placeholder-text">{t('common.errBackend')}</div>}
            {!loading && !error && cards.length > 0 && (
              <div className="dp-catalog-tiles">
                {cards.map((card) => (
                  <div key={card.id} className="dp-catalog-tile" role="button" tabIndex={0} aria-label={t('deckPlanning.inspectCardLabel', { name: card.name })}
                    onClick={() => openInspector(card)}
                    onKeyDown={(e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openInspector(card); } }}>
                    <div className="dp-catalog-tile-art">
                      <CardImage card={card} loading="lazy" draggable={false} />
                      {card.owned_qty > 0 && <div className="tcg-card-quantity-tag">x{card.owned_qty}</div>}
                      <div className="dp-catalog-add-overlay">
                        {(() => {
                          const qty = qtyInActiveBoard(card);
                          const maxed = isMaxedInActiveBoard(card);
                          return (
                            <button type="button"
                              className={`dp-catalog-add-btn${pulseId === card.id ? ' pulse' : ''}${maxed ? ' maxed' : ''}`}
                              disabled={maxed}
                              aria-label={maxed ? t('deckPlanning.atMaxLabel', { name: card.name, limit: copyLimit(format) }) : t('deckPlanning.addCardLabel', { name: card.name })}
                              onClick={(e) => { e.stopPropagation(); addFromCatalog(card); }}>
                              {maxed ? <Check size={14} /> : <Plus size={14} />}
                              {maxed ? t('deckPlanning.atMax') : qty > 0 ? t('deckPlanning.addedCount', { count: qty }) : t('deckPlanning.addToDeck')}
                            </button>
                          );
                        })()}
                      </div>
                    </div>
                    <div className="dp-catalog-tile-name">{card.name}</div>
                  </div>
                ))}
              </div>
            )}
            {!loading && !error && cards.length === 0 && <p className="dp-placeholder-text">{t('deckPlanning.noCards')}</p>}
            {!loading && !error && hasMore && cards.length > 0 && (
              <LoadMore busy={loadingMore} onLoad={loadMore}>{loadingMore ? t('common.loading') : t('addsearch.loadMore')}</LoadMore>
            )}
          </div>
        </section>

        <div className={`dp-divider${dragging ? ' dragging' : ''}`} role="separator" aria-orientation="vertical" aria-label={t('deckPlanning.resizeDeckBox')}
          aria-valuenow={deckBoxWidth} aria-valuemin={MIN_DECKBOX_WIDTH} aria-valuemax={MAX_DECKBOX_WIDTH} tabIndex={0}
          onPointerDown={startDrag} onDoubleClick={() => setDeckBoxWidth(DEFAULT_DECKBOX_WIDTH)} onKeyDown={nudge} />

        <aside className="dp-deckbox glass-panel" data-mobile-hidden={mobilePane !== 'deckbox'}>
          <div className="dp-deckbox-header">
            <div className="dp-deckbox-header-row">
              <input
                className="input-control dp-deckbox-name-input"
                value={deckName}
                onChange={(e) => setDeckName(e.target.value)}
                placeholder={t('deckPlanning.untitledDeck')}
                aria-label={t('deckPlanning.deckNameLabel')}
              />
              <OverflowMenu label={t('deckPlanning.actionsMenu')}>
                <button type="button" role="menuitem" style={menuItem} onClick={createDeck}>{t('deckPlanning.menuCreateDeck')}</button>
                <button type="button" role="menuitem" style={menuItem} onClick={addToList}>{t('deckPlanning.menuAddToList')}</button>
                <button type="button" role="menuitem" style={menuItem} onClick={exportJson}>{t('deckPlanning.menuExportJson')}</button>
                <button type="button" role="menuitem" style={menuItem} onClick={exportText}>{t('deckPlanning.menuExportText')}</button>
              </OverflowMenu>
            </div>
            <select className="select-control dp-deckbox-format" aria-label={t('deck.format')} value={format} onChange={(e) => setFormat(e.target.value)}>
              {MTG_FORMATS.map((f) => <option key={f} value={f}>{f}</option>)}
            </select>
            <div className="dp-deckbox-actions">
              <button type="button" className="btn btn-primary dp-draw-hand" onClick={startSimulator}>
                <Play size={14} /> {t('deck.drawHand')}
              </button>
              <button type="button" className="btn btn-secondary" onClick={clearDraft}>
                <Trash2 size={14} /> {t('deckPlanning.clearButton')}
              </button>
            </div>
            <div className={`dp-size-banner dp-size-${sizeState.state}`} role="status">
              {t(`deckPlanning.size.${sizeState.code}`, { count: sizeState.count, missing: sizeState.missing })}
            </div>
          </div>

          <div className="dp-deckbox-tabs" role="tablist" aria-label={t('deckPlanning.boardTabsLabel')}>
            <button type="button" role="tab" aria-selected={board === 'main'} className={`dp-deckbox-tab${board === 'main' ? ' active' : ''}`} onClick={() => setBoard('main')}>
              {t('deckPlanning.mainboard')} <span className="dp-deckbox-count">{mainCount}</span>
            </button>
            <button type="button" role="tab" aria-selected={board === 'side'} className={`dp-deckbox-tab${board === 'side' ? ' active' : ''}`} onClick={() => setBoard('side')}>
              {t('deckPlanning.sideboard')} <span className="dp-deckbox-count">{sideCount}</span>
            </button>
          </div>

          <div className="dp-deckbox-list">
            {activeEntries.length === 0 && <p className="dp-placeholder-text">{t('deckPlanning.boardEmptyHint')}</p>}
            {commanderEntries.length > 0 && (
              <div className="dp-deckbox-group dp-deckbox-group-commander">
                <div className="dp-deckbox-group-head">{t('deck.commandZone')} <span className="dp-deckbox-count">{totalCopies(commanderEntries)}</span></div>
                {commanderEntries.map(renderDeckRow)}
              </div>
            )}
            {grouped.map(([group, entries]) => (
              <div key={group} className="dp-deckbox-group">
                <div className="dp-deckbox-group-head">{t(`deck.group.${group}`)} <span className="dp-deckbox-count">{totalCopies(entries)}</span></div>
                {entries.map(renderDeckRow)}
              </div>
            ))}
          </div>
        </aside>
      </div>

      {inspecting && (
        <CardInspectorModal card={inspecting} readOnly onClose={() => setInspecting(null)} showToast={showToast} />
      )}

      {showSimulator && (
        <div className="modal-overlay" style={{ position: 'fixed', inset: 0, background: 'rgba(0,0,0,0.75)', backdropFilter: 'blur(8px)', display: 'flex', alignItems: 'center', justifyContent: 'center', zIndex: 999 }} onClick={() => setShowSimulator(false)}>
          <div className="glass-panel" style={{ width: 'min(900px, 92vw)', maxHeight: '88vh', overflowY: 'auto', padding: '1.5rem', position: 'relative' }} onClick={(e) => e.stopPropagation()}>
            <button type="button" className="btn btn-secondary btn-icon-only" onClick={() => setShowSimulator(false)} aria-label={t('common.close')} style={{ position: 'absolute', top: '1rem', right: '1rem', borderRadius: '50%' }}>
              <X size={16} />
            </button>
            <h3 style={{ fontSize: '1.25rem', color: 'var(--text-strong)', margin: 0 }}>{t('deck.handSimulator')}</h3>
            <p style={{ color: 'var(--text-secondary)', fontSize: '0.85rem' }}>{t('deck.mulliganCountText', { mulligans: mulliganCount, handSize: hand.length })}</p>
            {simCommander && <p className="dh-rule">{t('deck.mulliganCommanderRule')}</p>}
            {toBottom > 0 && <p className="dh-bottom-prompt" role="status">{t('deck.mulliganBottomPrompt', { count: toBottom })}</p>}
            {commandZone.length > 0 && (
              <div className="dh-zone">
                <span className="dh-zone-label">{t('deck.commandZone')}</span>
                {commandZone.map((card) => (
                  <button key={card.id} type="button" className="dh-zone-card" onClick={() => openInspector(card)} aria-label={card.name}>
                    <CardImage card={card} style={{ width: '100%', height: '100%', objectFit: 'cover' }} />
                  </button>
                ))}
              </div>
            )}
            <div className={`dp-sim-hand${toBottom > 0 ? ' is-bottoming' : ''}`} style={{ display: 'grid', gridTemplateColumns: 'repeat(auto-fill, minmax(110px, 1fr))', gap: '0.75rem', margin: '1rem 0' }}>
              {hand.map((card, idx) => (
                <div key={`${card.id}-${idx}`} className="dp-sim-card" style={{ cursor: 'pointer', borderRadius: 'var(--radius-sm)', overflow: 'hidden' }}
                  onClick={() => (toBottom > 0 ? handleBottomCard(idx) : openInspector(card))}>
                  <CardImage card={card} draggable={false} style={{ width: '100%', borderRadius: 'var(--radius-sm)' }} />
                </div>
              ))}
            </div>
            <div style={{ display: 'flex', gap: '0.75rem', flexWrap: 'wrap' }}>
              <button type="button" className="btn btn-secondary" onClick={startSimulator}>{t('deckPlanning.drawAgain')}</button>
              <button type="button" className="btn btn-secondary" onClick={handleMulligan} disabled={hand.length === 0 || toBottom > 0}>
                {simCommander && mulliganCount === 0 ? t('deck.mulliganFree') : t('deck.mulliganLondon', { count: bottomsOwed(mulliganCount + 1, simCommander) })}
              </button>
              <button type="button" className="btn btn-primary" onClick={() => setShowSimulator(false)} style={{ marginLeft: 'auto' }}>{t('deckPlanning.closeSimulator')}</button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

export default DeckPlanning;
