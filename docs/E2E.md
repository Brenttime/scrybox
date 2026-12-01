# Browser E2E suite (Playwright)

`e2e/` holds Scrybox's browser end-to-end suite: real Chromium driving the real
single Rust container (`Dockerfile.rust`), against a throwaway seeded database.

## Run it

```sh
scripts/e2e.sh                                   # build the image from HEAD here, run everything
scripts/e2e.sh --remote-build user@buildhost     # build on a bigger Docker host, `docker load` it here
SCRYBOX_E2E_IMAGE=scrybox-rust:<tag> scripts/e2e.sh   # reuse an image you already built
scripts/e2e.sh -- --project=desktop --grep decks      # anything after -- goes to `playwright test`
KEEP=1 scripts/e2e.sh                            # leave the container up afterwards (prints its URL)
```

Needs Docker, Node 18+, and the Playwright Chromium build
(`cd e2e && npm ci && npx playwright install chromium` once). The image build is
the slow part (~25 min cold on 12 cores, far longer on small hosts); the suite
itself runs in about 3 minutes.

HTML report: `e2e/playwright-report/` (`npx playwright show-report` in `e2e/`).
Failures keep a trace, screenshot and page snapshot under `e2e/test-results/`.

## What `scripts/e2e.sh` does

1. Builds (or reuses) the image from the current checkout.
2. Creates a per-run `--internal` Docker network (no internet egress), a fresh
   named volume for `/app/database`, and a temp dir holding the committed
   192-card bulk fixture `server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz`
   as the in-process local-Scryfall data (`SCRYBOX_LSF_DATA_DIR`, with
   `SCRYBOX_LSF_FETCH=off` and `RUST_JOBS` empty so nothing tries to download).
3. Starts `scrybox-e2e-<time>-<pid>` on that network. No host port is published:
   the host reaches the container by its network IP, so the suite can never
   collide with the production ports (3001-3002, 3443, 13443).
4. Waits for `/api/health` and for the portal search to answer.
5. `e2e/seed.mjs`: creates the owner account through the real first-run
   bootstrap API, marks setup complete, adds 4 cards from the fixture
   (Lightning Bolt x4, Llanowar Elves x2, Counterspell, Black Bolt), one deck
   and one list, and writes `e2e/.seed.json` (ids + the session token).
6. Runs `npx playwright test`, then removes the container, network, volume and
   temp dir (and prints the container log tail on failure).

It never touches the production container `bindarr`, its volume, or its ports;
`seed.mjs` also refuses a base URL that looks like production.

## Coverage

| Spec | Flows |
| --- | --- |
| `auth.spec.js` | UI login, logout (token cleared, survives reload), wrong password (401 + message) |
| `dashboard.spec.js` | Dashboard renders; the Cards tile equals the API's owned-copy count; tool buttons |
| `collection.spec.js` | Collection search with Scryfall syntax `c:r`, `t:creature`, `set:dmr`, `r:rare`, `is:commander` (exact result sets); add a card from Add Cards; edit quantity + foil; delete a copy |
| `decks.spec.js` | Create deck, add a card via deck search, remove it, delete the deck |
| `lists.spec.js` | Create lists, add a card to a list via Add Cards' destination, hold-and-drag reorder (persisted, survives reload), delete |
| `settings.spec.js` | Collection-sharing toggle saves and survives reload; Export CSV / JSON downloads contain the collection |
| `tools.spec.js` | Local Scryfall portal loads and searches (`t:legendary t:creature` -> the 2 fixture legends); Commander Wheel opens and spins |

Each mutating flow is asserted through the API as well as the UI, and the
`describe.serial` blocks clean up after themselves so the specs stay
order-independent across files.

Projects: `desktop` (Desktop Chrome) runs everything; `mobile` (iPhone 15
viewport/UA/touch on Chromium) runs the tests tagged `@mobile` (login/logout,
dashboard, collection search, portal).

## Guards built into every test (`e2e/fixtures/test.js`)

- **No console errors.** Any `console.error` or uncaught page exception fails
  the test. Allowed: `/api/cardscan/status` answering 503 (the scanner's ~300 MB
  OCR indexes are not shipped to the test container), plus per-test
  `test.use({ allowedConsoleError: /.../ })` for errors a test provokes on
  purpose (the wrong-password test's 401).
- **No network.** Every request to another origin (card art on
  `cards.scryfall.io`, etc.) is answered locally with a 1x1 PNG; the container
  itself has no egress.
- **One session.** The server rate-limits auth routes (20 per 15 min per IP), so
  specs reuse the token minted by `seed.mjs` instead of logging in per test.
- The origin is plain HTTP on a container IP; Chromium is told to treat it as
  secure (`--unsafely-treat-insecure-origin-as-secure`) so COOP/COEP behave as on
  the production HTTPS/localhost origins.

## Writing more tests

- Import `test`, `expect`, `seed` from `../fixtures/test.js` (not from
  `@playwright/test`) to get the login, console and network guards.
- Use the `api` fixture (`api.get/post/put/del`, owner token) to arrange and to
  assert server state; prefer role/name locators.
- Data you create: give it an `E2E ...` name and delete it in the same
  `describe.serial` block. Do not rely on another spec's leftovers.
- Tag a test `@mobile` to also run it on the iPhone project.
- Iterate against a kept instance: `KEEP=1 SCRYBOX_E2E_IMAGE=... scripts/e2e.sh -- --list`,
  then `cd e2e && SCRYBOX_E2E_BASE_URL=http://<ip>:3001 npx playwright test ...`.
  Remove it afterwards with `docker rm -f`, `docker network rm`, `docker volume rm`
  on the printed names.
