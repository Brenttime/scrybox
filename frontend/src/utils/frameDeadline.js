// One deadline over the whole /api/cardscan/frame round trip: request,
// headers AND body read (#218). Without it a response that stalls after its
// headers (or mid-body) keeps the scan pass awaiting forever, and Auto only
// schedules its next pass once the current one settles.
//
// 6 s: live telemetry (1,782 auto server reads, 2026-10..12) peaked at
// server_rtt_ms 3,901 (p99 2,418), so this only cuts reads already ~1.5x
// slower than any observed answer.
export const FRAME_DEADLINE_MS = 6000;

export class FrameTimeoutError extends Error {
  constructor(ms) {
    super(`scan server did not answer within ${ms} ms`);
    this.name = 'FrameTimeoutError';
  }
}

// fetch + body read under one timer. The caller's `signal` (stop, unmount,
// local answer won) still aborts it and surfaces as the usual AbortError.
// 429 resolves without reading the body, as before. `readBody(r)` must not
// throw for a non-JSON body (FastScanner's readJson).
export async function fetchFrame(url, init, { signal, readBody, ms = FRAME_DEADLINE_MS, fetchImpl = fetch } = {}) {
  const ctl = new AbortController();
  const onAbort = () => ctl.abort(signal.reason);
  if (signal?.aborted) onAbort();
  else signal?.addEventListener('abort', onAbort, { once: true });
  let timer;
  // Rejects on the deadline even if a body stream ignores the abort.
  const deadline = new Promise((_, reject) => {
    timer = setTimeout(() => { reject(new FrameTimeoutError(ms)); ctl.abort(); }, ms);
  });
  const work = (async () => {
    const r = await fetchImpl(url, { ...init, signal: ctl.signal });
    if (r.status === 429) return { r, j: null };
    return { r, j: await readBody(r) };
  })();
  work.catch(() => {});
  try {
    return await Promise.race([work, deadline]);
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener('abort', onAbort);
  }
}
