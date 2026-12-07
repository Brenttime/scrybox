# BFZ basic lands: the collector line cannot identify the layout

The English Scryfall catalog has 25 pairs in Battle for Zendikar: Plains 250–254, Island 255–259, Swamp 260–264, Mountain 265–269, Forest 270–274. For each `N`, the `N` entry is full art and `Na` is regular. On **both** high-resolution scans the actual text is `N/274 L` and `BFZ • EN`, with no `a`. All 50 footer crops were checked, not just the first Plains. Compare [250](https://scryfall.com/card/bfz/250/plains) and [250a](https://scryfall.com/card/bfz/250a/plains). The [ZEN 230a](https://scryfall.com/card/zen/230a/plains) scan actually prints its suffix; `a` is not generally a catalog-only marker.

A reference replay used the full client index and the OCR model, an inset reference image, a supplied card outline, and a fresh reader for each presentation. At `4b75d406` all 50 returned the unsuffixed ID: 25 regular cards were identified as full art. With the guard, all 50 offered exactly the two catalog IDs for their printed number; none emitted an exact ID. The crops, catalog UUID/image manifest and replay outputs are on brain in `~/scrybox-ci/bfz-audit-4b75/` and `~/scrybox-ci/bfz-fix-4b75/`.

As a negative control, ZEN Plains 230, 230a, 231 and 231a were replayed with the same setup. Both baseline and candidate incorrectly emitted MD1 19 for all four (OCR included `&019` or similar copyright fragments). This is a separate pre-existing false exact, not evidence for removing ZEN suffixes. The BFZ guard neither fixes nor worsens it.

This is an abstention rule for those BFZ catalog coordinates, not art recognition. A guessed suffix, unique title/alias projection, or footer certificate cannot select either layout. These reference results do not measure live detection, copy counting, or phone latency.
