// Master-set picker for the Commander Wheel. No pick = every set.
import { useMemo, useState } from 'react';
import { Search, X } from 'lucide-react';
import { useT } from '../utils/i18n';
import { filterMasterSets } from '../utils/commanderWheel';

const VISIBLE_SETS = 60;

function SetRow({ family, on, onToggle }) {
  const { t } = useT();
  return (
    <button type="button" className={`cw-setrow${on ? ' on' : ''}`} onClick={() => onToggle(family.code)} aria-pressed={on}>
      {family.symbol && <img crossOrigin="anonymous" src={family.symbol} alt="" className="cw-sym" loading="lazy" />}
      <span className="cw-setname">
        {family.name}
        {family.childNames.length > 0 && <span className="cw-setkids">{t('cw.includes', { n: family.codes.length })}</span>}
      </span>
      <span className="cw-setdate">{(family.released || '').slice(0, 4)}</span>
    </button>
  );
}

export default function CommanderWheelSets({ families, picked, pickedFamilies, onToggle }) {
  const { t } = useT();
  const [filter, setFilter] = useState('');
  const visible = useMemo(() => filterMasterSets(families, filter).slice(0, VISIBLE_SETS), [families, filter]);
  return (
    <section className="glass-panel cw-sets">
      <h3 className="cw-h">{t('cw.pickSets')}</h3>
      <div className="cw-search">
        <Search size={15} className="cw-search-ic" />
        <input className="form-input" value={filter} onChange={e => setFilter(e.target.value)} placeholder={t('cw.searchSets')} aria-label={t('cw.searchSets')} />
      </div>
      {pickedFamilies.length > 0 && (
        <div className="cw-chips">
          {pickedFamilies.map(f => (
            <button key={f.code} type="button" className="cw-chip on" onClick={() => onToggle(f.code)} aria-label={t('cw.remove', { name: f.name })}>
              {f.name} <X size={12} />
            </button>
          ))}
        </div>
      )}
      <div className="cw-setlist">
        {visible.map(f => <SetRow key={f.code} family={f} on={picked.includes(f.code)} onToggle={onToggle} />)}
      </div>
    </section>
  );
}
