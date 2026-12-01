import { Suspense, lazy, useState } from 'react';
import { ChevronLeft, Dices, RotateCw } from 'lucide-react';
import { useT } from '../utils/i18n';
import { rememberOpen } from '../utils/viewMemory';
import { useCommanderPool } from '../utils/useCommanderPool';
import { useWheelSpin } from '../utils/useWheelSpin';
import { createWheelDeck } from '../utils/wheelDeck';
import CommanderWheelSets from './CommanderWheelSets';
import CommanderWheelDial from './CommanderWheelDial';
import CommanderWheelResult from './CommanderWheelResult';

const CardInspectorModal = lazy(() => import('./CardInspectorModal'));

// Commander Wheel: pick master sets (a set plus its children, e.g. every Final
// Fantasy product) or none for every set, spin, and start a deck from the
// result. Cards come from the local Scryfall engine.

function poolStatus(t, picker) {
  if (picker.loading) return t('cw.loading');
  if (picker.error) return picker.error;
  const prefix = picker.allSets ? `${t('cw.allSets')} · ` : '';
  const count = picker.ownedOnly
    ? t('cw.poolCountOwned', { n: picker.pool.length, total: picker.totalCount })
    : t('cw.poolCount', { n: picker.pool.length });
  return prefix + count;
}

function useStartDeck({ t, picker, showToast, onNavigate }) {
  const [creating, setCreating] = useState(false);
  const start = async (card) => {
    if (!card || creating) return;
    setCreating(true);
    try {
      const sets = picker.allSets ? t('cw.allSets') : picker.pickedFamilies.map(f => f.name).join(', ');
      const { id, landed } = await createWheelDeck(card, t('cw.deckDesc', { sets }));
      showToast?.(landed ? t('cw.deckCreated', { name: card.name }) : t('cw.addFailed'));
      onNavigate?.('deckbuilder');
      rememberOpen('deckbuilder', id);
    } catch {
      showToast?.(t('cw.createFailed'));
    } finally {
      setCreating(false);
    }
  };
  return { creating, start };
}

function Header({ t, onNavigate }) {
  return (
    <div className="cw-header">
      <button type="button" className="btn btn-secondary btn-icon-only" onClick={() => onNavigate?.('dashboard')} aria-label={t('common.back')}>
        <ChevronLeft size={18} />
      </button>
      <h2 className="cw-title"><Dices size={20} /> {t('cw.title')}</h2>
    </div>
  );
}

export default function CommanderWheel({ onNavigate, showToast }) {
  const { t } = useT();
  const picker = useCommanderPool(t('cw.error'));
  const wheel = useWheelSpin(picker.pool);
  const deck = useStartDeck({ t, picker, showToast, onNavigate });
  const [inspect, setInspect] = useState(false);
  const { winner } = wheel;
  const actions = { onStartDeck: () => deck.start(winner), onDetails: () => setInspect(true), onSpin: wheel.spin, creating: deck.creating, spinning: wheel.spinning };

  return (
    <div className="cw-view">
      <Header t={t} onNavigate={onNavigate} />
      <div className="cw-layout">
        <CommanderWheelSets families={picker.families} picked={picker.picked} pickedFamilies={picker.pickedFamilies} onToggle={picker.toggleSet} />
        <section className="glass-panel cw-stage">
          <div className="cw-ticker" aria-live="off">{wheel.ticker || '\u00a0'}</div>
          <CommanderWheelDial slices={picker.pool} rotation={wheel.rotation} spinning={wheel.spinning} dialRef={wheel.dialRef} />
          <div className="cw-status">{poolStatus(t, picker)}</div>
          <label className="cw-owned">
            <input type="checkbox" checked={picker.ownedOnly} onChange={e => picker.setOwnedOnly(e.target.checked)} disabled={wheel.spinning} />
            {t('cw.ownedOnly')}
          </label>
          <button type="button" className="btn btn-primary cw-spin" onClick={wheel.spin} disabled={wheel.spinning || picker.loading || !picker.pool.length}>
            <RotateCw size={18} /> {wheel.spinning ? t('cw.spinning') : t('cw.spin')}
          </button>
          {winner && <CommanderWheelResult card={winner} actions={actions} />}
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
