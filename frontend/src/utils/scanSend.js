// Scanner Send: post tray rows one chunk at a time (issue #219).
//
// `sendChunk(part)` posts one chunk and resolves `{ okRows, entries }`, or
// throws on an HTTP or network failure. The first failure stops the loop,
// and a thrown fetch is handled the same way as an HTTP error, so rows that
// earlier chunks already sent are still reported. The caller then removes
// them from the tray and keeps an Undo record. Without this, a retry would
// post them again. Rows in the failed chunk and later chunks stay in the
// tray (the failed chunk may still have committed on the server).
export async function sendInChunks(parts, sendChunk) {
  const sentRows = [], entries = [];
  let error = null;
  for (const part of parts) {
    let res;
    try { res = await sendChunk(part); } catch (e) { error = e; break; }
    sentRows.push(...res.okRows);
    entries.push(...(res.entries || []));
  }
  return { sentRows, entries, error };
}
