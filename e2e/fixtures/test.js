// Test fixture: every test gets a page that (a) is logged in as the seeded
// owner unless `anonymous` is set and (b) fails the test on any console error
// or uncaught page exception, per page visited.
import { test as base, expect } from '@playwright/test';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join } from 'node:path';
import { SEED_FILE } from './constants.js';

const here = dirname(fileURLToPath(import.meta.url));
const PIXEL = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64');
// Errors the throwaway environment itself causes, not the app under test:
// the cardscan status probe answers 503 because the scanner's ~300 MB OCR
// indexes are not shipped to the test container (docs/E2E.md).
const ENV_ALLOWED = [/status of 503 .* @ https?:\/\/[^/]+\/api\/cardscan\/status$/];
export const seed = () => JSON.parse(readFileSync(join(here, '..', SEED_FILE), 'utf8'));

// One session for the whole run, minted by seed.mjs: the server rate-limits
// auth routes (20 per 15 min per IP), so specs never log in through the API.
const session = () => { const { token, user } = seed(); return { token, user }; };

export const test = base.extend({
  anonymous: [false, { option: true }],
  // Per-test opt-in for console errors the test itself provokes (e.g. a
  // deliberate 401): one RegExp matched against "text @ url". (A single
  // value, because test.use() reads a bare array as [value, options].)
  allowedConsoleError: [null, { option: true }],
  consoleErrors: [async ({ page, allowedConsoleError }, use) => {
    const errors = [];
    const allowed = allowedConsoleError ? [...ENV_ALLOWED, allowedConsoleError] : ENV_ALLOWED;
    page.on('console', (m) => {
      if (m.type() !== 'error') return;
      const line = `${m.text()} @ ${m.location().url}`;
      if (!allowed.some((re) => re.test(line))) errors.push(`console: ${line}`);
    });
    page.on('pageerror', (e) => errors.push(`pageerror: ${e.message}`));
    await use(errors);
    expect(errors, 'browser console errors').toEqual([]);
  }, { auto: true }],
  page: async ({ page, anonymous, baseURL }, use) => {
    // No network beyond the throwaway server: card art etc. points at
    // cards.scryfall.io; answer every off-origin request with a 1x1 PNG.
    const origin = new URL(baseURL).origin;
    await page.route((url) => url.origin !== origin, (route) => route.fulfill({
      status: 200, contentType: 'image/png', body: PIXEL,
      headers: { 'Access-Control-Allow-Origin': '*', 'Cross-Origin-Resource-Policy': 'cross-origin' },
    }));
    if (!anonymous) {
      const { token, user } = session();
      await page.addInitScript(([t, u]) => {
        if (!sessionStorage.getItem('e2e_injected')) {
          localStorage.setItem('bindarr_token', t);
          localStorage.setItem('bindarr_user', JSON.stringify(u));
          sessionStorage.setItem('e2e_injected', '1');
        }
      }, [token, user]);
    }
    await use(page);
  },
  // API helper bound to the seeded owner session, for arrange/assert via HTTP.
  api: async ({ request }, use) => {
    const { token } = session();
    const headers = { Authorization: `Bearer ${token}` };
    const json = async (r) => { expect(r.ok(), `${r.url()} ${r.status()}`).toBeTruthy(); return r.json(); };
    await use({
      get: (p) => request.get(p, { headers }).then(json),
      post: (p, data) => request.post(p, { headers, data }).then(json),
      put: (p, data) => request.put(p, { headers, data }).then(json),
      del: (p) => request.delete(p, { headers }).then(json),
    });
  },
});
export { expect };
