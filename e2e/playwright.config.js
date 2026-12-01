// Playwright config for the Scrybox browser E2E suite. Run via scripts/e2e.sh,
// which boots a throwaway container and exports SCRYBOX_E2E_RUN_DIR; the base
// URL comes only from that run's manifest, after verifyTarget() has checked it.
import { defineConfig, devices } from '@playwright/test';
import { verifyTarget } from './target.mjs';

const run = verifyTarget();
const baseURL = run.base;
const out = `runs/${run.runId}`;

export default defineConfig({
  testDir: './tests',
  // One shared seeded DB: run serially for determinism.
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  outputDir: `${out}/test-results`,
  reporter: [['list'], ['html', { open: 'never', outputFolder: `${out}/report` }]],
  use: {
    baseURL,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    acceptDownloads: true,
    // Routing is the network boundary for the page; service workers would
    // bypass it, so the suite runs without them.
    serviceWorkers: 'block',
    // The container is reached by its internal-network IP over plain HTTP;
    // mark that origin secure so COOP/COEP and secure-context APIs behave as
    // they do on the production HTTPS/localhost origins (otherwise Chromium
    // logs a COOP "untrustworthy origin" console error on every page).
    launchOptions: { args: [`--unsafely-treat-insecure-origin-as-secure=${new URL(baseURL).origin}`] },
  },
  projects: [
    { name: 'desktop', use: { ...devices['Desktop Chrome'] } },
    {
      // iPhone viewport/UA/touch on Chromium (the suite pins one engine).
      name: 'mobile',
      use: { ...devices['iPhone 15'], browserName: 'chromium', defaultBrowserType: 'chromium' },
      grep: /@mobile/,
    },
  ],
});
