# On-device Scan Cards

> **Current state:** "the sidecar" below means the server-side cardscan
> engine. It began as a Python service and now runs in-process in the Rust
> server (`server/crates/scrybox-server/src/{cardscan.rs,scan_engine/,scan_ocr/}`).
> The Node replay harness was removed with `backend/` (PR #170) and restored
> as `scripts/client-scan-replay.mjs` (#187); see "Validating".

Scan Cards can read a card on the phone itself. The phone proves the
printing, the backend only turns the Scryfall id into a card row (prices, art),
and the cardscan sidecar is asked only for what the phone cannot prove.

## How a frame is handled

1. `FastScanner` grabs the frame (same 1920 px ceiling as the server upload)
   plus a 384×384 copy, and hands both to `utils/clientScanWorker.js`.
2. The worker runs `shared/clientScan/pipeline.mjs`:
   - **cornelius** (already used by the scanner, `/models/cornelius.onnx`) predicts
     the card corners. The quad is then padded to the sidecar's crop margins, so
     all of its strip fractions carry over unchanged.
   - **Gates:** a card touching the frame edge (1%), a blurry title band, or (in
     Auto) a card still moving between passes is not read. The next pass retries.
   - **Title:** the sidecar's title strips go through the PP-OCRv6 recognizer
     (RapidOCR preprocessing: height 48, `(x/255-0.5)/0.5`, BGR, batches of 6, CTC
     greedy decode). The read is then fuzzy-matched with the same rules as
     `find_card_by_ocr`, including rapidfuzz `ratio`.
   - **Printing:** a title with one printing, or a unique printed alias, resolves
     right away. Otherwise the footer is read in stages, stopping at the first
     proof: 0.90/0.92, then the retro copyright line, then 0.86-0.94, then
     0.76-0.84. The result must be **exactly one** printing. It is never the
     likeliest printing of a name.
   - A number **without a set code** counts only when it is printed like a
     modern footer (`080/303`) or agrees across two strips. This is stricter
     than the sidecar, and it was added after the first replay produced two
     wrong printings from noisy digit runs.
3. A proven result goes to `POST /api/cardscan/cards`, which hydrates it the
   same way `/frame` does. Everything else goes up as the same frame to
   `POST /api/cardscan/frame`: an unproven card, no card on a shutter press,
   or a worker/model failure. The fallback rules are in `needsServer()`
   (`utils/fastScan.js`, unit-tested).

## Assets

Served from `/scan-assets/` out of `CLIENT_SCAN_DIR` (default
`<CV_MODEL_DIR>/client-scan`). If the directory is missing, the scanner stays on
the server path.

| file | size |
|---|---|
| `PP-OCRv6_rec_small.<hash>.onnx` | 21.2 MB |
| `scan-index.<hash>.json.gz` | 3.9 MB |
| `rec-dict.<hash>.txt` | 75 KB |
| `manifest.json` | tiny, `no-cache` |

The hashed files are served `immutable` and are also kept in the Cache API
(`scrybox-scan-assets`), so a returning phone downloads nothing.
cornelius (3.2 MB) is already cached by the live detector. The download
starts when the camera is started, not when the tab opens.

Generate the assets with the cardscan repo (it reuses the sidecar's own loaders,
so exclusions, aliases and printing keys cannot drift):

```sh
cd ~/projects/cardscan
.venv/bin/python tools/build_client_index.py <CLIENT_SCAN_DIR>
```

Re-run it after the sidecar's printing index is refreshed for new sets.

## Validating

`scripts/client-scan-replay.mjs` replays saved frames through
`shared/clientScan/pipeline.mjs` (the exact module the scan worker imports)
under Node, with onnxruntime-node or onnxruntime-web's wasm build standing in
for the browser runtime. It needs no backend and no running server.

Inputs:

- `<assets>`: a client-scan asset dir (`manifest.json` + the index, recognizer
  and dictionary it names), e.g. `docker cp
  bindarr:/app/database/models/client-scan/. /tmp/client-assets`. Put
  `cornelius.onnx` in it (or pass `--cornelius <file>` / set `CV_MODEL_DIR`).
- `<frames>`: one or more dirs of `.jpg`/`.png` frames. A `<stem>.json` next
  to a frame (the sidecar's `CARDSCAN_DEBUG_DIR` output, e.g.
  `~/projects/bindarr-host/cardscan/debug`) is the server answer it is scored
  against. Frames without one (e.g.
  `server/crates/scrybox-server/tests/fixtures/scan_engine`, `--match zeta_`)
  are still replayed, counted (`clientOnly`/`bothMiss`, timings) and
  diffed against the baseline, but cannot be scored `wrong`. A sidecar json that exists but does
  not parse is an error (exit 2). Truncated debug JPEGs are skipped and
  listed; with more than one frames dir, frame keys are `<dir name>/<file>`
  and the dir names must differ.
- Dependencies resolve from `--modules <node_modules>` first, then
  `frontend/node_modules`. The frontend tree has onnxruntime-web, but its
  sharp (a transitive dependency) may lack its native build; then only PNG
  frames decode (built-in decoder; a JPEG then is a setup error, exit 2). For JPEG corpora point `--modules` at a
  tree with `onnxruntime-node` + `sharp` (`npm i onnxruntime-node sharp` in a
  scratch dir).

```sh
# baseline on the base commit's worktree, candidate on the branch
node scripts/client-scan-replay.mjs /tmp/client-assets ~/projects/bindarr-host/cardscan/debug \
  --modules /tmp/replay-deps/node_modules --json /tmp/base.json
node scripts/client-scan-replay.mjs /tmp/client-assets ~/projects/bindarr-host/cardscan/debug \
  --modules /tmp/replay-deps/node_modules --json /tmp/cand.json --baseline /tmp/base.json
# or re-score two saved runs
node scripts/client-scan-replay.mjs --compare /tmp/base.json /tmp/cand.json
```

Scoring per frame: `agree` (client printing = server's), `wrong` (a different
printing), `guessDiff` (a guessed printing of the server's title; not wrong),
`titleConflict` (the server proved nothing but read another title),
`clientOnly` (as in the original script, this summary count includes the
title conflicts), `serverOnly`, `bothMiss`. "Wrong" only covers frames the
server answered; it is not independent ground truth.

Exit codes: without `--baseline`, 1 on any `wrong`/`titleConflict` row. With
`--baseline`, only regressions fail: **lost** (the baseline returned a printing
for the frame, the candidate returned none), **changed** (both returned a
printing, different Scryfall ids; with `--guess` a guessed printing counts as
returned), **new wrong** (verdict recomputed from the stored answers is
wrong/titleConflict now, not in the baseline), any frame present in only one
run, replayed in one and skipped in the other, or whose saved server answer
(sidecar json) differs between the runs (same corpus and
`--every/--limit/--match` needed), and a diff that compared no frames. Gained
and fixed-wrong frames are listed and do not fail by themselves (they still
fail if they are also changed or new wrong). A wrong row that keeps the same
printing is pre-existing and passes. This is the scanner-rules gate "0 lost /
0 changed / 0 new wrong". 2 = usage, load or any unexpected error, or no
frame replayed.

Options: `--every N`, `--limit N`, `--match <regex>` pick frames (sorted by
name); `--two-phase` runs `probe()` then `read(quad)` as the browser worker
does (default: `read()` with the 384 px copy); `--stream` keeps cross-frame
evidence, `--auto` adds requireStill + distinct frame ids (Auto-only logic
such as pooling and stamp confirmation), `--guess` turns on the printing guess
with the last 3 client adds as context; `--flags '{"retroFirst":true}'` passes
worker FLAGS into `createReader` (`retroFirst` defaults on at `--threads` >= 4,
as in the worker); `STAGES='[...]'` overrides footer stages for
ablations; `--ort node|web`, `--threads N`.

`npm test` (frontend) runs the harness end to end on a committed 5-frame
fixture (`scripts/client-scan-replay/fixture`) with a stub reader, so the
frame loop, scoring and baseline gate are covered without models. The real
pipeline still needs a manual run on a saved corpus as above.

## Limits

- One card per frame (cornelius predicts one quad). Multi-card scenes fall back
  to the server.
- The wasm EP is single-threaded (there is no COOP/COEP), so a phone runs ~4
  recognizer batches per new card.
