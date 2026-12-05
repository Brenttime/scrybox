// Camera start/stop with a start generation (#220). Pure: getUserMedia and
// the <video> attach are injected, so the races are unit-testable.
// Every start() and stop() bumps the generation. A start whose generation is
// no longer current after an await is stale: it stops the stream it acquired
// (never a newer one) and reports { stale: true } instead of an error.
//   acquire(isCurrent) -> Promise<MediaStream> (isCurrent() gates any retry)
//   attach(stream)     -> Promise (srcObject + play(); rejects if it cannot play)
const stopTracks = s => s?.getTracks().forEach(tr => tr.stop());

export function createCameraSession() {
  let gen = 0;
  let stream = null;
  const stop = () => {
    gen++;
    stopTracks(stream);
    stream = null;
  };
  const start = async ({ acquire, attach }) => {
    stop();
    const mine = gen;
    let s;
    try { s = await acquire(() => mine === gen); } catch (e) {
      if (mine !== gen) return { stale: true };
      throw e;
    }
    if (mine !== gen) { stopTracks(s); return { stale: true }; }
    stream = s;
    try { await attach(s); } catch (e) {
      // A newer start/stop already stopped this stream; only ours is ours.
      if (mine !== gen) return { stale: true };
      stop();
      throw e;
    }
    if (mine !== gen) return { stale: true };
    return { stream: s };
  };
  return {
    start,
    stop,
    get stream() { return stream; },
  };
}
