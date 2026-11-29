import { Suspense, lazy, useEffect, useMemo, useRef, useState } from 'react';
import { ChevronLeft, Dices, Search, Swords, RotateCw, Info, X } from 'lucide-react';
import { useT } from '../utils/i18n';
import { rememberOpen } from '../utils/viewMemory';
import { cardPriceText } from '../utils/formatPrice';
import CardImage from './CardImage';
import {
  masterSets, filterMasterSets, commanderQuery, dedupeCommanders, pickWinner,
  landingRotation, sliceAtPointer, sliceColor, deckNameFor,
} from '../utils/commanderWheel';

const CardInspectorModal = lazy(() => import('./CardInspectorModal'));

// Commander Wheel: pick one or more master sets (a set plus its children,
// e.g. every Final Fantasy product), spin, and start a deck from the result.
// Cards come from the local Scryfall engine (`e:` includes reprints).

const PAGE = 250;
const MAX_PAGES = 24;
const SPIN_MS = 5200;
const STORE = 'scrybox.commanderWheel.sets';
const OWNED_STORE = 'scrybox.commanderWheel.ownedOnly';

function loadPicked() {
  try { const a = JSON.parse(localStorage.getItem(STORE) || '[]'); return Array.isArray(a) ? a.filter(x => typeof x === 'string') : []; } catch { return []; }
}

// Page 1 tells the total; the rest load four at a time (the all-sets pool
// is ~3,800 commanders, 16 pages).
async function fetchQuery(q, signal) {
  const get = async (page) => {
    const params = new URLSearchParams({ q, scope: 'internet', lang: 'en', page: String(page), limit: String(PAGE) });
    const res = await fetch(`/api/search?${params}`, { signal });
    if (!res.ok) throw new Error(String(res.status));
    const body = await res.json();
    return { rows: Array.isArray(body) ? body : [], total: parseInt(res.headers.get('X-Total-Count'), 10) };
  };
  const first = await get(1);
  const rows = [...first.rows];
  const pages = Number.isFinite(first.total) ? Math.min(MAX_PAGES, Math.ceil(first.total / PAGE)) : 1;
  for (let p = 2; p <= pages; p += 4) {
    const batch = await Promise.all([p, p + 1, p + 2, p + 3].filter(n => n <= pages).map(get));
    batch.forEach(b => rows.push(...b.rows));
  }
  return rows;
}

// Two passes: the family's own printings, then The List cards filed with the
// same release date as the family's main set. The date comes from the cards
// themselves (the set index can disagree with Scryfall's card dates).
async function fetchPool(codes, rootCodes, fallbackDates, signal) {
  // No set picked: every commander, one row per card.
  if (!codes.length) return dedupeCommanders(await fetchQuery(ALL_QUERY, signal), []);
  const own = await fetchQuery(commanderQuery(codes), signal);
  const roots = new Set(rootCodes);
  const dates = new Set(own.filter(r => roots.has(String(r.set_id || '').toLowerCase())).map(r => r.released_at).filter(Boolean));
  if (!dates.size) fallbackDates.forEach(d => dates.add(d));
  const listQ = `is:commander -is:funny e:plst (${[...dates].map(d => `date=${d}`).join(' or ')}) unique:prints`;
  const list = dates.size ? await fetchQuery(listQ, signal) : [];
  return dedupeCommanders([...own, ...list], [...codes, 'plst']);
}

const ALL_QUERY = 'is:commander -is:funny';
const R = 160;
function slicePath(i, n) {
  if (n === 1) return `M ${R} 0 A ${R} ${R} 0 1 1 ${R - 0.01} 0 Z`;
  const a0 = (i / n) * 2 * Math.PI;
  const a1 = ((i + 1) / n) * 2 * Math.PI;
  const p = a => [R + R * Math.sin(a), R - R * Math.cos(a)];
  const [x0, y0] = p(a0);
  const [x1, y1] = p(a1);
  return `M ${R} ${R} L ${x0} ${y0} A ${R} ${R} 0 ${a1 - a0 > Math.PI ? 1 : 0} 1 ${x1} ${y1} Z`;
}
const shortName = s => { const n = String(s || '').split(' // ')[0].split(',')[0]; return n.length > 18 ? `${n.slice(0, 17)}…` : n; };

// Every commander in the pool gets a slice. Names fit up to LABEL_MAX
// slices; past that the wheel is colour-only and the ticker above it names
// the slice under the pointer as it spins.
const LABEL_MAX = 60;
function Wheel({ slices, rotation, spinning, svgRef }) {
  const n = slices.length;
  const labels = n <= LABEL_MAX;
  const fontSize = n <= 16 ? 11 : n <= 32 ? 9 : 6.5;
  return (
    <div className="cw-wheel-wrap">
      <div className="cw-pointer" aria-hidden="true" />
      <svg ref={svgRef} className="cw-wheel" viewBox={`0 0 ${R * 2} ${R * 2}`}
        style={{ transform: `rotate(${rotation}deg)`, transition: spinning ? `transform ${SPIN_MS}ms cubic-bezier(0.12, 0.7, 0.08, 1)` : 'none' }}>
        {n === 0 && <circle cx={R} cy={R} r={R} className="cw-empty" />}
        {slices.map((c, i) => {
          const mid = ((i + 0.5) / n) * 360;
          return (
            <g key={`${c.name}-${i}`}>
              <path d={slicePath(i, n)} fill={sliceColor(c.color_identity, i)} className={`cw-slice${n > 90 ? ' thin' : ''}`} />
              {labels && (
                <text x={R} y={R} className="cw-label" fontSize={fontSize}
                  transform={`rotate(${mid - 90} ${R} ${R}) translate(${R * 0.3} 0)`}>{shortName(c.name)}</text>
              )}
            </g>
          );
        })}
        <circle cx={R} cy={R} r={22} className="cw-hub" />
      </svg>
    </div>
  );
}

export default function CommanderWheel({ onNavigate, showToast }) {
  const { t } = useT();
  const [families, setFamilies] = useState([]);
  const [filter, setFilter] = useState('');
  const [picked, setPicked] = useState(loadPicked);
  const [allPool, setPool] = useState([]);
  const [ownedOnly, setOwnedOnly] = useState(() => { try { return localStorage.getItem(OWNED_STORE) === '1'; } catch { return false; } });
  // owned_qty on search rows counts every printing of the name, so any copy
  // in the collection qualifies the commander.
  const pool = useMemo(() => (ownedOnly ? allPool.filter(c => (c.owned_qty || 0) > 0) : allPool), [allPool, ownedOnly]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState('');
  const [slices, setSlices] = useState([]);
  const [rotation, setRotation] = useState(0);
  const [spinning, setSpinning] = useState(false);
  const [winner, setWinner] = useState(null);
  const [inspect, setInspect] = useState(false);
  const [creating, setCreating] = useState(false);
  const timer = useRef(null);
  const svgRef = useRef(null);
  const [ticker, setTicker] = useState('');

  useEffect(() => {
    fetch('/api/sets?game=mtg&lang=en&tree=1').then(r => (r.ok ? r.json() : [])).then(d => setFamilies(masterSets(d))).catch(() => setFamilies([]));
    return () => clearTimeout(timer.current);
  }, []);

  const pickedFamilies = useMemo(() => families.filter(f => picked.includes(f.code)), [families, picked]);
  const codes = useMemo(() => [...new Set(pickedFamilies.flatMap(f => f.codes))], [pickedFamilies]);
  const dates = useMemo(() => pickedFamilies.map(f => f.released).filter(Boolean), [pickedFamilies]);
  const roots = useMemo(() => pickedFamilies.map(f => f.code), [pickedFamilies]);
  const codesKey = `${codes.join(',')}|${dates.join(',')}`;

  useEffect(() => {
    try { localStorage.setItem(STORE, JSON.stringify(picked)); } catch { /* best effort */ }
  }, [picked]);

  useEffect(() => {
    setWinner(null);
    const ctl = new AbortController();
    setLoading(true);
    setError('');
    fetchPool(codes, roots, dates, ctl.signal)
      .then(p => setPool(p))
      .catch(e => { if (e.name !== 'AbortError') { setError(t('cw.error')); setPool([]); setSlices([]); } })
      .finally(() => { if (!ctl.signal.aborted) setLoading(false); });
    return () => ctl.abort();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [codesKey]);

  const visible = useMemo(() => filterMasterSets(families, filter).slice(0, 60), [families, filter]);
  const toggle = code => setPicked(p => (p.includes(code) ? p.filter(c => c !== code) : [...p, code]));

  useEffect(() => {
    try { localStorage.setItem(OWNED_STORE, ownedOnly ? '1' : '0'); } catch { /* best effort */ }
  }, [ownedOnly]);

  // The wheel is the whole pool, in a stable order: it only changes when the
  // chosen sets or the owned filter change, never between spins.
  useEffect(() => {
    setWinner(null);
    setSlices(pool);
    setTicker('');
  }, [pool]);

  // Name under the pointer while spinning, read from the live transform.
  useEffect(() => {
    if (!spinning) return undefined;
    let raf;
    const tick = () => {
      const el = svgRef.current;
      if (el) {
        const m = getComputedStyle(el).transform;
        const v = m && m !== 'none' ? m.match(/matrix\(([^)]+)\)/) : null;
        if (v) {
          const [a, b] = v[1].split(',').map(Number);
          const deg = (Math.atan2(b, a) * 180) / Math.PI;
          const i = sliceAtPointer(deg, slices.length);
          if (slices[i]) setTicker(slices[i].name);
        }
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [spinning, slices]);

  const spin = () => {
    if (spinning || !slices.length) return;
    const w = pickWinner(slices);
    setWinner(null);
    setSpinning(true);
    setRotation(r => landingRotation(r, w, slices.length, 6, Math.random()));
    clearTimeout(timer.current);
    timer.current = setTimeout(() => { setSpinning(false); setWinner(slices[w]); setTicker(slices[w].name); }, SPIN_MS + 80);
  };

  const startDeck = async () => {
    if (!winner || creating) return;
    setCreating(true);
    try {
      // decklist_text is the create-time import path: it adds the card even
      // when it isn't owned yet (the single-card add route enforces
      // ownership), so a rolled commander always lands in the new deck.
      const from = pickedFamilies.map(f => f.name).join(', ');
      const res = await fetch('/api/decks', {
        method: 'POST', headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({
          name: deckNameFor(winner), description: t('cw.deckDesc', { sets: from }),
          format: 'Commander / EDH', category: 'Casual', target_size: 100,
          decklist_text: `1 ${winner.name}`,
        }),
      });
      const body = await res.json().catch(() => ({}));
      if (!res.ok || !body.id) throw new Error('create');
      const check = await fetch(`/api/decks/${body.id}`).then(r => (r.ok ? r.json() : null)).catch(() => null);
      const landed = Array.isArray(check?.cards) && check.cards.length > 0;
      showToast && showToast(landed ? t('cw.deckCreated', { name: winner.name }) : t('cw.addFailed'));
      onNavigate && onNavigate('deckbuilder');
      rememberOpen('deckbuilder', body.id);
    } catch {
      showToast && showToast(t('cw.createFailed'));
    } finally {
      setCreating(false);
    }
  };

  const price = winner ? cardPriceText(winner) : '';

  return (
    <div className="cw-view">
      <div style={{ display: 'flex', alignItems: 'center', gap: '0.5rem', marginBottom: '1rem' }}>
        <button type="button" className="btn btn-secondary btn-icon-only" onClick={() => onNavigate && onNavigate('dashboard')} aria-label={t('common.back')}>
          <ChevronLeft size={18} />
        </button>
        <h2 style={{ margin: 0, color: 'var(--text-strong)', display: 'flex', alignItems: 'center', gap: '0.5rem' }}>
          <Dices size={20} /> {t('cw.title')}
        </h2>
      </div>

      <div className="cw-layout">
        <section className="glass-panel cw-sets">
          <h3 className="cw-h">{t('cw.pickSets')}</h3>
          <div style={{ position: 'relative', marginBottom: '0.5rem' }}>
            <Search size={15} style={{ position: 'absolute', left: 10, top: '50%', transform: 'translateY(-50%)', color: 'var(--text-muted)' }} />
            <input className="form-input" style={{ paddingLeft: 32, width: '100%' }} value={filter} onChange={e => setFilter(e.target.value)} placeholder={t('cw.searchSets')} aria-label={t('cw.searchSets')} />
          </div>
          {pickedFamilies.length > 0 && (
            <div className="cw-chips">
              {pickedFamilies.map(f => (
                <button key={f.code} type="button" className="cw-chip on" onClick={() => toggle(f.code)} aria-label={t('cw.remove', { name: f.name })}>
                  {f.name} <X size={12} />
                </button>
              ))}
            </div>
          )}
          <div className="cw-setlist">
            {visible.map(f => (
              <button key={f.code} type="button" className={`cw-setrow${picked.includes(f.code) ? ' on' : ''}`} onClick={() => toggle(f.code)} aria-pressed={picked.includes(f.code)}>
                {f.symbol && <img crossOrigin="anonymous" src={f.symbol} alt="" className="cw-sym" loading="lazy" />}
                <span className="cw-setname">{f.name}
                  {f.childNames.length > 0 && <span className="cw-setkids">{t('cw.includes', { n: f.codes.length })}</span>}
                </span>
                <span className="cw-setdate">{(f.released || '').slice(0, 4)}</span>
              </button>
            ))}
          </div>
        </section>

        <section className="glass-panel cw-stage">
          <div className="cw-ticker" aria-live="off">{ticker || '\u00a0'}</div>
          <Wheel slices={slices} rotation={rotation} spinning={spinning} svgRef={svgRef} />
          <div className="cw-status">
            {loading ? t('cw.loading') : error || ((codes.length ? '' : `${t('cw.allSets')} · `) + (ownedOnly ? t('cw.poolCountOwned', { n: pool.length, total: allPool.length }) : t('cw.poolCount', { n: pool.length })))}
          </div>
          <label className="cw-owned">
            <input type="checkbox" checked={ownedOnly} onChange={e => setOwnedOnly(e.target.checked)} disabled={spinning} />
            {t('cw.ownedOnly')}
          </label>
          <button type="button" className="btn btn-primary cw-spin" onClick={spin} disabled={spinning || loading || !pool.length}>
            <RotateCw size={18} /> {spinning ? t('cw.spinning') : t('cw.spin')}
          </button>

          {winner && (
            <div className="cw-result" role="status">
              <CardImage card={winner} alt={winner.name} className="cw-art" onClick={() => setInspect(true)} />
              <div className="cw-info">
                <div className="cw-eyebrow">{t('cw.yourCommander')}</div>
                <h3 className="cw-name">{winner.name}</h3>
                <div className="cw-meta">
                  {String(winner.color_identity || '').replace(/[^WUBRG]/gi, '').split('').map(c => <img key={c} src={`/mana/${c.toUpperCase()}.svg`} alt={c} className="cw-pip" />)}
                  <span>{winner.set_name}{winner.number ? ` #${winner.number}` : ''}</span>
                  {price && <span className="cw-price">{price}</span>}
                </div>
                {winner.oracle_text && <p className="cw-oracle">{winner.oracle_text}</p>}
                <div className="cw-actions">
                  <button type="button" className="btn btn-primary" onClick={startDeck} disabled={creating}><Swords size={16} /> {creating ? t('cw.creating') : t('cw.startDeck')}</button>
                  <button type="button" className="btn btn-secondary" onClick={() => setInspect(true)}><Info size={16} /> {t('cw.details')}</button>
                  <button type="button" className="btn btn-secondary" onClick={spin} disabled={spinning}><RotateCw size={16} /> {t('cw.again')}</button>
                </div>
              </div>
            </div>
          )}
        </section>
      </div>

      {inspect && winner && (
        <Suspense fallback={null}>
          <CardInspectorModal card={{ ...winner, card_id: winner.id, quantity: winner.owned_qty || 0 }} readOnly onClose={() => setInspect(false)} showToast={showToast} />
        </Suspense>
      )}
    </div>
  );
}
