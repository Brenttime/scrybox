// Server scan-engine health for the fast scanner (#216). The engine is only a
// fallback: the on-device reader, /cards hydration and bulk-add work without
// it, and it legitimately answers 503 while it warms up. So a failed probe is
// retried with backoff until the engine answers, instead of one probe deciding
// the whole mount. Pure: fetch and timers are injected for tests.
//   onState(true)  engine healthy (probing stops)
//   onState(false) engine unavailable (probing continues)
// A 401 is an auth problem, not an engine outage: it reports nothing and stops.
export const SERVICE_RETRY_MS = [2000, 4000, 8000, 15000, 30000];

export function watchScanService({ fetchFn, onState, setTimer = setTimeout, clearTimer = clearTimeout, delays = SERVICE_RETRY_MS }) {
  let live = true;
  let timer = null;
  let tries = 0;
  const probe = () => {
    fetchFn('/api/cardscan/status')
      .then(r => (r.status === 401 ? null : r.ok), () => false)
      .then(ok => {
        if (!live || ok === null) return;
        onState(ok);
        if (!ok) timer = setTimer(probe, delays[Math.min(tries++, delays.length - 1)]);
      });
  };
  probe();
  return () => { live = false; clearTimer(timer); };
}
