import { useRef } from 'react';
import { X } from 'lucide-react';
import CardImageActions from './CardImageActions';
import CardImage from './CardImage';
import { useT } from '../utils/i18n';

// Full-screen card art viewer, shared by the collection inspector and the
// Search & Add quick-add drawer so "tap the art to enlarge" works the same
// everywhere. Callers own the open/closed flag and render this when open.
//
// Takes the whole card rather than a URL so a card with no art enlarges to its
// card back instead of to a broken image at full screen size.
//
// stopPropagation on every click: both callers sit inside an overlay whose own
// click handler dismisses the popup, so without it, closing the zoom would
// dismiss the popup underneath as well.
//
// `onPrintings` (card details only) swaps the Share pill for Printings, so a
// copy's printing can be changed from the enlarged card too.
export default function CardImageZoom({ card, onClose, onPrintings = null }) {
  const { t } = useT();
  const wrapRef = useRef(null);

  return (
    <div
      className="modal-overlay zoom-overlay"
      style={{
        position: 'fixed',
        top: 0, left: 0, right: 0, bottom: 0,
        backgroundColor: 'rgba(0,0,0,0.92)',
        backdropFilter: 'blur(12px)',
        display: 'flex',
        alignItems: 'center',
        justifyContent: 'center',
        zIndex: 1100,
        cursor: 'zoom-out',
        padding: 'max(1rem, max(env(safe-area-inset-top, 0px), var(--sat, 0px))) 1rem max(1rem, max(env(safe-area-inset-bottom, 0px), var(--sab, 0px))) 1rem'
      }}
      onClick={(e) => { e.stopPropagation(); onClose(); }}
    >
      <button
        className="modal-close btn btn-secondary btn-icon-only"
        aria-label={t('common.close')}
        onClick={(e) => { e.stopPropagation(); onClose(); }}
        style={{
          position: 'absolute',
          top: 'max(1rem, max(env(safe-area-inset-top, 0px), var(--sat, 0px)))',
          right: '1rem',
          borderRadius: '50%',
          zIndex: 10,
          background: 'rgba(0,0,0,0.6)',
          color: '#fff'
        }}
      >
        <X size={20} />
      </button>
      <div
        className="zoom-stage"
        ref={wrapRef}
        onClick={(e) => e.stopPropagation()}
      >
      <CardImage
        card={card}
        crossOrigin="anonymous"
        style={{
          maxHeight: '78vh',
          maxWidth: '88vw',
          objectFit: 'contain',
          /* No border-radius: the card art already has its own rounded
             corners, so a CSS radius here clips them. drop-shadow follows
             the image's own shape instead of a rounded box. */
          filter: 'drop-shadow(0 20px 60px rgba(0,0,0,0.8))'
        }}
      />
      <CardImageActions card={card} share={!onPrintings} onPrintings={onPrintings} getSrc={() => wrapRef.current?.querySelector('img')?.currentSrc} />
      </div>
    </div>
  );
}
