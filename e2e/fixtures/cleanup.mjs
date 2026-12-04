// Per-test cleanup of server-side rows a test creates: snapshot the ids that
// exist before the test, delete only ids that appeared after. This assumes a
// single writer (the suite runs with one worker): ids another client created
// meanwhile would look new too. If the snapshot
// was never taken (its GET failed), delete nothing: an empty baseline would
// make every pre-existing row look new.
export function trackNew({ list, remove, idOf }) {
  let baseline = null;
  return {
    async snapshot() {
      const rows = await list();
      baseline = new Set(rows.map(idOf));
    },
    async cleanup() {
      if (baseline === null) return [];
      const fresh = (await list()).map(idOf).filter((id) => !baseline.has(id));
      baseline = null;
      // Try every id even if one DELETE fails, then report the failures.
      const failed = [];
      for (const id of fresh) {
        try { await remove(id); } catch (e) { failed.push(`${id}: ${e.message}`); }
      }
      if (failed.length) throw new Error(`cleanup could not delete ${failed.join('; ')}`);
      return fresh;
    },
  };
}

/** Wire trackNew into a spec file's beforeEach/afterEach for one API collection. */
export function cleanupCreated(test, { path, idOf = (r) => r.id, del = (id) => `${path}/${id}` }) {
  let tracker = null;
  test.beforeEach(async ({ api }) => {
    tracker = trackNew({ list: () => api.get(path), remove: (id) => api.del(del(id)), idOf });
    await tracker.snapshot();
  });
  test.afterEach(async () => {
    if (tracker) await tracker.cleanup();
    tracker = null;
  });
}
