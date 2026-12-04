# Browser E2E suite (Playwright)

`e2e/` holds Scrybox's browser end-to-end suite: real Chromium driving the real
single Rust container (`Dockerfile.rust`), against a throwaway seeded database.

## Run it

```sh
scripts/e2e.sh                                   # build the image from HEAD here, run everything
scripts/e2e.sh --remote-build user@buildhost     # build on a bigger Docker host, `docker load` it here
SCRYBOX_E2E_IMAGE=scrybox-rust:<tag> scripts/e2e.sh   # reuse an image you already built
scripts/e2e.sh -- --project=desktop --grep decks      # anything after -- goes to `playwright test`
KEEP=1 scripts/e2e.sh                            # leave the instance + run dir up afterwards
```

Needs Docker, Node 20+ (the pinned Playwright requires it), the Playwright
Chromium build (`cd e2e && npm ci && npx playwright install chromium` once),
and a host that can reach Docker bridge IPs directly (Linux; not Docker
Desktop's VM), because the container publishes no port. The image build is
the slow part (~25 min cold on 12 cores, far longer on small hosts); the suite
itself runs in about 3 minutes.

Reports and failure artifacts (trace, screenshot, page snapshot) go to
`e2e/runs/<run id>/` (git-ignored; `npx playwright show-report runs/<run id>/report`).

## What `scripts/e2e.sh` does

1. Generates a run id (`e2e-<epoch>-<random>`) and a private run dir
   (`mktemp -d`), and installs the cleanup trap before anything else.
2. Builds (or reuses) the image from the current checkout. `--remote-build`
   uses a private `mktemp -d` dir on the build host and removes it afterwards.
3. Creates a per-run `--internal` Docker network (no internet egress), a fresh
   named volume for `/app/database` (refusing to reuse an existing one), and
   starts `scrybox-<run id>` on that network, all labelled
   `scrybox.e2e.run=<run id>`. The committed 192-card bulk fixture
   `server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz`
   is the in-process local-Scryfall data (`SCRYBOX_LSF_DATA_DIR`, with
   `SCRYBOX_LSF_FETCH=off` and `RUST_JOBS` empty so nothing downloads).
   No host port is published: the host reaches the container by its network
   IP, so the suite can never collide with the production ports (3001-3002,
   3443, 13443).
4. Writes the run manifest `<run dir>/run.json` (run id, container, network,
   volume, base URL) and waits (3 s per probe, 120 s overall) for
   `/api/health` and a non-empty fixture search.
5. `e2e/seed.mjs` verifies the target (below), refuses unless the instance is
   fresh (`setupRequired === true`), creates the owner account through the real
   first-run bootstrap API, marks setup complete, adds 4 cards from the fixture
   (Lightning Bolt x4, Llanowar Elves x2, Counterspell, Black Bolt), one deck and
   one list, and writes `<run dir>/session.json` (ids + session token).
6. Runs `npx playwright test`, then removes exactly the container, network,
   volume and dirs it created, reporting (and failing on) any removal error.
   On failure it prints the container log tail first.

### Target verification (`e2e/target.mjs`)

Nothing takes a URL from the environment. The seed and `playwright.config.js`
read the base URL from the run manifest and, before any HTTP request, check
with `docker inspect` that: the run id has the generated shape; the container,
network and volume names are the ones derived from it and all three carry the
`scrybox.e2e.run=<run id>` label; `/app/database` is mounted from that volume;
the container sits only on that network, which is `--internal`; no host ports
are published; and the base URL is the container's IP on that network, port
3001 (the exact string `http://<ip>:3001`). The seed additionally refuses any
instance that already has accounts. `e2e/target.test.mjs` exercises each
refusal offline (`npm run test:guard`, also run by `scripts/e2e.sh` before
seeding). Provisioning steps in `scripts/e2e.sh` are separate checked
commands: a failed create stops the run, the network and volume are claimed
only after reading this run's label back from them, and only claimed
resources are removed.

## Coverage

| Spec | Flows |
| --- | --- |
| `auth.spec.js` | UI login, logout (token cleared, survives reload), wrong password (401 + message) |
| `dashboard.spec.js` | Dashboard renders; the Cards tile equals the API's owned-copy count; tool buttons |
| `collection.spec.js` | Collection search with Scryfall syntax `c:r`, `t:creature`, `set:dmr`, `r:rare`, `is:commander` (exact result sets); one lifecycle test: add a card from Add Cards, edit quantity + foil, delete a copy |
| `decks.spec.js` | One lifecycle test: create deck, add a card via deck search, remove it, delete the deck (UI and API) |
| `lists.spec.js` | One lifecycle test: create lists, add a card via Add Cards' destination, hold-and-drag reorder (full order in API and after a reload), delete (UI and API) |
| `settings.spec.js` | Collection-sharing toggle saves and survives reload; Export CSV / JSON parsed and compared, card by card, to the API's copy counts |
| `tools.spec.js` | In-app Local Scryfall view and the standalone `/scryfall-portal/` site both search the fixture (`t:legendary t:creature` -> exactly the 2 fixture legends); Commander Wheel opens, filters to owned, spins onto the one owned commander |

Each mutating flow is one test with named `test.step`s, asserted through both
the UI and the API. `cleanupCreated()` (`e2e/fixtures/cleanup.mjs`) snapshots
ids before each test and afterwards deletes only ids that appeared, so a
failure midway does not leak into later specs; if the snapshot itself failed it
deletes nothing, and a failed DELETE does not stop the others but fails the
test afterwards (`e2e/cleanup.test.mjs`). Cleanup is best-effort and
assumes a single writer: the suite runs with one worker, and you must not
point two runs or another client at the same (kept) instance at once, since
rows they create would look new to the snapshot.

Projects: `desktop` (Desktop Chrome) runs everything; `mobile` (iPhone 15
viewport/UA/touch on Chromium) runs the tests tagged `@mobile` (login/logout,
dashboard, collection search, portal).

## Guards built into every test (`e2e/fixtures/test.js`)

- **No console errors.** Any `console.error` or uncaught exception in any page
  of the test's browser context (popups included) fails the test. Allowed: `/api/cardscan/status` answering 503 (the scanner's ~300 MB
  OCR indexes are not shipped to the test container), plus per-test
  `test.use({ allowedConsoleError: /.../ })` for errors a test provokes on
  purpose (the wrong-password test's 401).
- **No network from the page.** Off-origin image requests (card art on
  `cards.scryfall.io`) are answered locally with a 1x1 PNG; any other
  off-origin HTTP request is aborted before it leaves the browser and fails the
  test. WebSockets other than the app's own `ws://<ip>:3001` are closed and
  fail the test. Redirect hops cannot be intercepted by Playwright: a redirect
  that lands off-origin fails the test but that hop's request may already have
  left the host browser (the app has no such redirects today). Service workers
  are blocked so they cannot bypass routing. The browser runs on the host, so
  this is a page-level guard, not a sandbox; the container has no egress.
- **One session.** The server rate-limits auth routes (20 per 15 min per IP), so
  specs reuse the token minted by `seed.mjs` instead of logging in per test.
  It is injected only into pages on the run's verified origin.
- The origin is plain HTTP on a container IP; Chromium is told to treat it as
  secure (`--unsafely-treat-insecure-origin-as-secure`) so COOP/COEP behave as on
  the production HTTPS/localhost origins.

## Writing more tests

- Import `test`, `expect`, `seed` from `../fixtures/test.js` (not from
  `@playwright/test`) to get the login, console and network guards.
- Use the `api` fixture (`api.get/post/put/del`, owner token) to arrange and to
  assert server state; prefer role/name locators.
- Write a lifecycle as one test with `test.step`s and register
  `cleanupCreated(test, { path: '/api/...' })` for what it creates. Do not rely on another spec's leftovers.
- `openApp(page)` (fixtures/helpers.js) starts each step from the Dashboard: it
  clears the app's remembered tab/deck/list and retries a navigation aborted
  by the app's own `history.back()`.
- Tag a test `@mobile` to also run it on the iPhone project.
- Iterate against a kept instance: `KEEP=1 SCRYBOX_E2E_IMAGE=... scripts/e2e.sh -- --list`
  seeds it and prints both the rerun command
  (`cd e2e && SCRYBOX_E2E_RUN_DIR=<run dir> npx playwright test ...`) and the
  cleanup command (container, network, volume and run dir).
