import { useEffect, useState } from 'react';
import { useT } from '../utils/i18n';

const FORMAT_NAMES = {
  penny: 'Penny Dreadful',
  paupercommander: 'Pauper Commander',
  standardbrawl: 'Standard Brawl',
  competitivebrawl: 'Competitive Brawl',
  oldschool: 'Old School',
  predh: 'PreDH',
  tlr: 'The Lord of the Rings',
};

function CardLegalities({ cardId, name }) {
  const { t } = useT();
  const [open, setOpen] = useState(false);
  const [data, setData] = useState(null);
  const [error, setError] = useState(false);

  useEffect(() => {
    if (!open || !cardId) return undefined;
    let cancelled = false;
    const lookup = (id) => fetch(`/api/cards/${encodeURIComponent(id)}/legalities`);
    setData(null);
    setError(false);
    lookup(cardId)
      .then(r => (r.status === 404 && name ? lookup(name) : r))
      .then(r => {
        if (!r.ok) throw new Error('Card lookup failed');
        return r.json();
      })
      .then(card => {
        if (!card.legalities || typeof card.legalities !== 'object') throw new Error('Missing legalities');
        if (!cancelled) setData(card);
      })
      .catch(() => { if (!cancelled) setError(true); });
    return () => { cancelled = true; };
  }, [open, cardId, name]);

  if (!cardId) return null;
  return (
    <details className="ci-legalities" open={open} onToggle={e => setOpen(e.currentTarget.open)}>
      <summary>{t('inspector.formats')}</summary>
      {error ? <p>{t('inspector.formatsUnavailable')}</p> : !data ? <p>{t('common.loading')}…</p> : (
        <>
          {data.game_changer && <p className="ci-game-changer">{t('inspector.gameChanger')}</p>}
          <div className="ci-format-grid">
            {Object.entries(data.legalities).map(([format, status]) => (
              <div className="ci-format" key={format}>
                <span className={`ci-format-status ci-format-status--${status}`}>{t(`inspector.formatStatus.${status}`)}</span>
                <span>{FORMAT_NAMES[format] || format.replace(/_/g, ' ').replace(/\b\w/g, c => c.toUpperCase())}</span>
              </div>
            ))}
          </div>
        </>
      )}
    </details>
  );
}

export default CardLegalities;
