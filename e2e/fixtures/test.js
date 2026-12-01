// Test fixture. Every test's browser context:
//  - fails the test on any console error or uncaught exception in ANY page of
//    the context (popups included), minus a narrow allow-list;
//  - answers off-origin IMAGE requests (card art on cards.scryfall.io) with a
//    local 1x1 PNG and fails on any other off-origin request, redirect hop
//    or WebSocket;
//  - is logged in as the seeded owner (unless `anonymous`), with the token
//    injected only into pages on this run's verified origin.
import { test as base, expect } from '@playwright/test';
import { loadSession } from '../target.mjs';

const PIXEL = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNkYAAAAAYAAjCB0C8AAAAASUVORK5CYII=', 'base64');
// Errors the throwaway environment itself causes, not the app under test:
// the cardscan status probe answers 503 because the scanner's ~300 MB OCR
// indexes are not shipped to the test container (docs/E2E.md).
const ENV_ALLOWED = [/status of 503 .* @ https?:\/\/[^/]+\/api\/cardscan\/status$/];

// One session for the whole run, minted by seed.mjs: the server rate-limits
// auth routes (20 per 15 min per IP), so specs never log in through the API.
export const seed = () => loadSession();

export const test = base.extend({
  anonymous: [false, { option: true }],
  // Per-test opt-in for console errors the test itself provokes (e.g. a
  // deliberate 401): one RegExp matched against "text @ url". (A single
  // value, because test.use() reads a bare array as [value, options].)
  allowedConsoleError: [null, { option: true }],
  context: async ({ context, anonymous, allowedConsoleError, baseURL }, use) => {
    const origin = new URL(baseURL).origin;
    const errors = [];
    const allowed = allowedConsoleError ? [...ENV_ALLOWED, allowedConsoleError] : ENV_ALLOWED;
    context.on('console', (m) => {
      if (m.type() !== 'error') return;
      const line = `${m.text()} @ ${m.location().url}`;
      if (!allowed.some((re) => re.test(line))) errors.push(`console: ${line}`);
    });
    context.on('weberror', (e) => errors.push(`pageerror: ${e.error().message}`));
    // The app's own WebSocket endpoint is the same host:port over ws(s).
    const wsOrigin = origin.replace(/^http/, 'ws');
    const offOrigin = (u) => {
      const url = new URL(u);
      if (/^https?:$/.test(url.protocol)) return url.origin !== origin;
      if (/^wss?:$/.test(url.protocol)) return url.origin !== wsOrigin;
      return false;
    };
    // Off-origin images (card art on cards.scryfall.io) get a local 1x1 PNG;
    // any other off-origin HTTP request is aborted and fails the test.
    await context.route((url) => offOrigin(url.href), (route) => {
      if (route.request().resourceType() === 'image') {
        return route.fulfill({
          status: 200, contentType: 'image/png', body: PIXEL,
          headers: { 'Access-Control-Allow-Origin': '*', 'Cross-Origin-Resource-Policy': 'cross-origin' },
        });
      }
      errors.push(`unexpected off-origin request: ${route.request().method()} ${route.request().url()}`);
      return route.abort('blockedbyclient');
    });
    // Routing is not re-applied to redirect hops (Playwright cannot stop
    // them), but every hop is its own request event: any redirect that lands
    // off-origin, images included, fails the test. The app redirects nowhere
    // off-origin today, so this detects rather than prevents.
    context.on('request', (r) => {
      if (r.redirectedFrom() && offOrigin(r.url())) {
        errors.push(`off-origin redirect: ${r.redirectedFrom().url()} -> ${r.url()}`);
      }
    });
    // WebSockets bypass HTTP routing: close any off-origin socket.
    await context.routeWebSocket((url) => offOrigin(url.href), (ws) => {
      errors.push(`unexpected off-origin websocket: ${ws.url()}`);
      ws.close();
    });
    if (!anonymous) {
      const { token, user } = seed();
      await context.addInitScript(([o, t, u]) => {
        if (location.origin !== o || sessionStorage.getItem('e2e_injected')) return;
        localStorage.setItem('bindarr_token', t);
        localStorage.setItem('bindarr_user', JSON.stringify(u));
        sessionStorage.setItem('e2e_injected', '1');
      }, [origin, token, user]);
    }
    await use(context);
    // An aborted off-origin request also logs a console error; report the
    // request line, which says what leaked.
    expect(errors, 'browser console errors / off-origin requests').toEqual([]);
  },
  // API helper bound to the seeded owner session, to arrange and assert.
  api: async ({ request }, use) => {
    const headers = { Authorization: `Bearer ${seed().token}` };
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
