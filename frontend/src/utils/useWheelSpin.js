// Spin state for the Commander Wheel: rotation, the winner, and the ticker
// naming the slice under the pointer while the wheel turns.
import { useEffect, useRef, useState } from 'react';
import { landingRotation, pickWinner, sliceAtPointer, transformDegrees } from './commanderWheel.js';

export const SPIN_MS = 5200;
const SPIN_TURNS = 6;

function useTicker(spinning, slices, dialRef) {
  const [ticker, setTicker] = useState('');
  useEffect(() => {
    if (!spinning) return undefined;
    let frame;
    const tick = () => {
      const deg = dialRef.current ? transformDegrees(getComputedStyle(dialRef.current).transform) : null;
      const slice = deg === null ? null : slices[sliceAtPointer(deg, slices.length)];
      if (slice) setTicker(slice.name);
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
  }, [spinning, slices, dialRef]);
  return [ticker, setTicker];
}

// The wheel is the whole pool in a stable order; it changes only with the
// pool (sets / owned filter), never between spins.
export function useWheelSpin(slices) {
  const dialRef = useRef(null);
  const timer = useRef(null);
  const [rotation, setRotation] = useState(0);
  const [spinning, setSpinning] = useState(false);
  const [winner, setWinner] = useState(null);
  const [ticker, setTicker] = useTicker(spinning, slices, dialRef);

  // A new pool (sets changed mid-spin) cancels the pending landing, which
  // still points into the old slices.
  useEffect(() => {
    clearTimeout(timer.current);
    setSpinning(false);
    setWinner(null);
    setTicker('');
  }, [slices, setTicker]);
  useEffect(() => () => clearTimeout(timer.current), []);

  const spin = () => {
    if (spinning || !slices.length) return;
    const index = pickWinner(slices);
    setWinner(null);
    setSpinning(true);
    setRotation(r => landingRotation({ from: r, index, count: slices.length, turns: SPIN_TURNS, jitter: Math.random() }));
    clearTimeout(timer.current);
    timer.current = setTimeout(() => {
      setSpinning(false);
      setWinner(slices[index]);
      setTicker(slices[index].name);
    }, SPIN_MS + 80);
  };

  return { dialRef, rotation, spinning, winner, ticker, spin };
}
