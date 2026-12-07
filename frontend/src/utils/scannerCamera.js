// A stored camera id can expire between visits. Losing that selector must
// not lose the size request: WebKit can return VGA for facingMode alone.
export async function openScannerCamera(media, id) {
  const size = { width: { ideal: 2560 }, height: { ideal: 1440 }, frameRate: { ideal: 30 } };
  const open = selector => media.getUserMedia({ audio: false, video: { ...size, ...selector } });
  if (id) {
    try { return await open({ deviceId: { exact: id } }); }
    catch (e) {
      if (e?.name === 'NotAllowedError' || e?.name === 'SecurityError') throw e;
    }
  }
  return open({ facingMode: { ideal: 'environment' } });
}

// Use the decoded video size (it can differ from track settings). Only try
// again on a known low-resolution stream from an HD-capable camera. No new
// permission request, zoom, required minimum or per-frame work.
export async function tuneScannerCamera(track, video, caps) {
  const { videoWidth: w, videoHeight: h } = video;
  const low = w > 0 && h > 0 && Math.max(w, h) < 1280;
  const tryHd = low && Math.max(caps.width?.max || 0, caps.height?.max || 0) >= 1280;
  const focus = caps.focusMode?.includes('continuous');
  if (!track.applyConstraints || (!focus && !tryHd)) return;
  // applyConstraints replaces the previous request, even when only tuning focus.
  const constraints = { ...track.getConstraints?.() };
  if (tryHd) Object.assign(constraints, { width: { ideal: 1920 }, height: { ideal: 1080 } });
  if (focus) constraints.advanced = [...(constraints.advanced || []), { focusMode: 'continuous' }];
  try { await track.applyConstraints(constraints); } catch { /* keep the working stream */ }
}