// The revealed commander: art, identity, set, price, text and the actions.
import { Info, RotateCw, Swords } from 'lucide-react';
import { useT } from '../utils/i18n';
import { cardPriceText } from '../utils/formatPrice';
import { identityLetters } from '../utils/commanderWheel';
import CardImage from './CardImage';

function ResultMeta({ card }) {
  const price = cardPriceText(card);
  return (
    <div className="cw-meta">
      {identityLetters(card.color_identity).map(c => <img key={c} src={`/mana/${c}.svg`} alt={c} className="cw-pip" />)}
      <span>{card.set_name}{card.number ? ` #${card.number}` : ''}</span>
      {price && <span className="cw-price">{price}</span>}
    </div>
  );
}

// actions: { onStartDeck, onDetails, onSpin, creating, spinning }
export default function CommanderWheelResult({ card, actions }) {
  const { t } = useT();
  return (
    <div className="cw-result" role="status">
      <CardImage card={card} alt={card.name} className="cw-art" onClick={actions.onDetails} />
      <div className="cw-info">
        <div className="cw-eyebrow">{t('cw.yourCommander')}</div>
        <h3 className="cw-name">{card.name}</h3>
        <ResultMeta card={card} />
        {card.oracle_text && <p className="cw-oracle">{card.oracle_text}</p>}
        <div className="cw-actions">
          <button type="button" className="btn btn-primary" onClick={actions.onStartDeck} disabled={actions.creating}>
            <Swords size={16} /> {actions.creating ? t('cw.creating') : t('cw.startDeck')}
          </button>
          <button type="button" className="btn btn-secondary" onClick={actions.onDetails}><Info size={16} /> {t('cw.details')}</button>
          <button type="button" className="btn btn-secondary" onClick={actions.onSpin} disabled={actions.spinning}><RotateCw size={16} /> {t('cw.again')}</button>
        </div>
      </div>
    </div>
  );
}
