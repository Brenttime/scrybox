# BFZ basic-land layout — offline experiment, not printing proof

**Do not wire this into recognition.** A valid layout from the wrong physical card survives a lateral swap. Even perfect OCR of the shared collector number cannot distinguish the two cards. Front-end, worker, and server do not import this directory.

This probes rectified crops **conditional on** a separately established English BFZ twin pair (250 through 274). It does not perform OCR, establish the pair, locate the active card, or issue a printing ID. The non-BFZ controls deliberately bypass that prerequisite. Features are frame geometry, not comparisons with reference artwork or the absence of a stamp:

- Full: both bowed upper art rails, low straight type-bar wings and a centered medallion contour protruding above and below the wings.
- Regular: both straight art rails, horizontally aligned mid-card type-bar boundaries and a lower rectangular box with a bounded foreground mana shape between two quiet fields.
- Both require upper header alignment. A missing feature is not evidence of the other layout. Each crop's individual measurements and outcomes are logged.

## Protocol and results (base `e49ae5d2`)

Only pairs 250 and 255 (one Plains and one Island artwork, both layouts) were used for feature development. No threshold was retuned on the holdout. 251–254 and 256–259 are eight unseen artworks in those colors; 260–274 are fifteen unseen artworks in three wholly unseen colors. Each pair stays together. Counts below are deterministic views **not independent physical presentations**.

| Held-out input | Correct layout | Abstain | Wrong layout / unsafe output |
|---|---:|---:|---:|
| Clean reference scans | 29 (6/23 full; 23/23 regular) | 17 | 0 |
| Synthetic phone views | 269 (61/276 full; 208/276 regular) | 283 | 0 |
| Two-layout composites: horizontal and vertical splits | — | 276 | 0 |
| Reboxed clipped faces: four edges | — | 184 | 0 |
| Diagonal two-card piles | — | 138 | 0 |
| Occlusions: rail, medallion, panel, art or footer | — | 168 | 62 |
| Lateral swap: query stale outgoing box | — | 414 | 46 |
| Same swaps: query complete incoming face | 290 | 170 | 0 |
| Other nonland printings, raw + phone | — | 44 | 0 |
| Other lands, raw + phone (pair gate bypassed) | — | 11 | 3 |

Synthetic phone: 480×640 canvas, perspective, slight blur/noise/exposure change and JPEG Q78. Card widths 188, 243 and 406 px are observed p10/p50/p90 of 3,223 upright iOS telemetry boxes from 19 sessions at that video size (box aspect between 0.60 and 0.84). Detector is not run: the rectifier is given corners independently displaced on each axis by uniform noise within ±0/2/5/10 source px. Correct calls by displacement: 93/138, 89/138, 63/138, 24/138 respectively. Unseen artwork: 80/192; unseen colors: 189/360. No physical BFZ camera capture, throughput, latency, OCR success, or copy count is established by these rows.

**Failure:** a regular card partly covered by the entering full-art twin still proves both straight rails and its mana box. At 189 px offset on a 210 px card, the outgoing ROI returned regular on 46/92 views (all stale regular originals, both lateral directions); all other stale offsets abstained. The complete incoming ROI was tested separately, not chosen by a real tracker; its identical crops repeat. Partial-occlusion outputs retained the visible layout, not necessarily a wrong layout, but violated the negative's abstention requirement: 29 central artwork, 29 footer, 4 medallion masks. The two other lands that yielded regular were ZEN 230a and 231a. No probability or score margin solves the missing link between OCR, geometry and the active physical face.

## Reproduce on brain only

`bfzmacro.py`, `replay_bfz_macro.py` and `check_bfz_macro.py` require Python, NumPy and headless OpenCV. Tested with numpy 2.5.5, OpenCV 5.1.0. From an isolated brain workspace containing these files:

```sh
ROOT=$HOME/scrybox-ci
OPENBLAS_NUM_THREADS=1 venv/bin/python replay_bfz_macro.py "$ROOT/bfz-audit-4b75" "$ROOT/cs-data/printing_index.json" "$ROOT/visual-evidence-4667/probe/reference_cards" all.json
venv/bin/python check_bfz_macro.py all.json
```

The evidence log has one row per probe, not one row per card. Image references and traces belong on brain. Tests reproduce a **known failure**, not a safety pass.

## Smallest useful physical follow-up (not enough for launch)

Use one **English** same-number BFZ pair, one full and one regular, and a second copy of either printing. Before recording, photograph all three fronts together and label the catalog number, layout and copy A/B/C from the physical cards (not scanner output). Give the phone model, Safari version and orientation. On iPhone Safari with normal scan camera, record the native uncropped frames with their capture timestamps and the on-screen tray/clock; record diagnostic quads/ROI, OCR source frame, and first sendable row if available. A screen recording alone cannot validate source pixels.

One uninterrupted overhead take under ordinary light, card width ~240 px at 480×640 (or same view fraction at native resolution): hold A regular fully visible for two seconds, slide B full in **from the left without an empty frame**, hold two seconds, then slide A regular in **from the right**, hold two seconds. Repeat with the left/right directions reversed. Pause each slide briefly when only ~10% overlaps the outgoing card. Repeat once with the third identical copy replacing its matching printing (use two actual pieces of cardboard). Finish with the held active face's footer covered, then the panel/low bar covered, and one deliberate two-card pile. Mark first visible, first fully exposed, direction and intended copy for each presentation and the deliberate ambiguous intervals. Export raw video/frames + labels together; don't infer copy identity from face pixels. This clip can falsify active-face binding; validation for enabling still needs separate pairs/colors, devices/lighting and no wrong first rows across labeled presentations.
