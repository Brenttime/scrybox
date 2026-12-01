// The wheel itself: one slice per commander. Names fit up to LABEL_MAX slices;
// past that the dial is colour-only and the ticker names the pointed slice.
import { sliceColor } from '../utils/commanderWheel';
import { SPIN_MS } from '../utils/useWheelSpin';

const RADIUS = 160;
const LABEL_MAX = 60;
const THIN_SLICES = 90;

function slicePath(index, count) {
  if (count === 1) return `M ${RADIUS} 0 A ${RADIUS} ${RADIUS} 0 1 1 ${RADIUS - 0.01} 0 Z`;
  const start = (index / count) * 2 * Math.PI;
  const end = ((index + 1) / count) * 2 * Math.PI;
  const point = angle => [RADIUS + RADIUS * Math.sin(angle), RADIUS - RADIUS * Math.cos(angle)];
  const [x0, y0] = point(start);
  const [x1, y1] = point(end);
  const largeArc = end - start > Math.PI ? 1 : 0;
  return `M ${RADIUS} ${RADIUS} L ${x0} ${y0} A ${RADIUS} ${RADIUS} 0 ${largeArc} 1 ${x1} ${y1} Z`;
}

function shortName(name) {
  const front = String(name || '').split(' // ')[0].split(',')[0];
  return front.length > 18 ? `${front.slice(0, 17)}…` : front;
}

function labelSize(count) {
  if (count <= 16) return 11;
  return count <= 32 ? 9 : 6.5;
}

function Slice({ card, index, count }) {
  const mid = ((index + 0.5) / count) * 360;
  return (
    <g>
      <path d={slicePath(index, count)} fill={sliceColor(card.color_identity, index)} className={`cw-slice${count > THIN_SLICES ? ' thin' : ''}`} />
      {count <= LABEL_MAX && (
        <text x={RADIUS} y={RADIUS} className="cw-label" fontSize={labelSize(count)}
          transform={`rotate(${mid - 90} ${RADIUS} ${RADIUS}) translate(${RADIUS * 0.3} 0)`}>{shortName(card.name)}</text>
      )}
    </g>
  );
}

export default function CommanderWheelDial({ slices, rotation, spinning, dialRef }) {
  const transition = spinning ? `transform ${SPIN_MS}ms cubic-bezier(0.12, 0.7, 0.08, 1)` : 'none';
  return (
    <div className="cw-wheel-wrap">
      <div className="cw-pointer" aria-hidden="true" />
      <svg ref={dialRef} className="cw-wheel" viewBox={`0 0 ${RADIUS * 2} ${RADIUS * 2}`} style={{ transform: `rotate(${rotation}deg)`, transition }}>
        {slices.length === 0 && <circle cx={RADIUS} cy={RADIUS} r={RADIUS} className="cw-empty" />}
        {slices.map((card, i) => <Slice key={`${card.name}-${i}`} card={card} index={i} count={slices.length} />)}
        <circle cx={RADIUS} cy={RADIUS} r={22} className="cw-hub" />
      </svg>
    </div>
  );
}
