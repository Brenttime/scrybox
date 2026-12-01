// Playwright config for the Scrybox browser E2E suite. Run via scripts/e2e.sh,
// which boots a throwaway container and exports SCRYBOX_E2E_BASE_URL.
import { defineConfig, devices } from '@playwright/test';

const baseURL = process.env.SCRYBOX_E2E_BASE_URL;
if (!baseURL) throw new Error('SCRYBOX_E2E_BASE_URL is unset: run scripts/e2e.sh (see docs/E2E.md)');

export default defineConfig({
  testDir: './tests',
  // One shared seeded DB: specs mutate it, so run serially for determinism.
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 45_000,
  expect: { timeout: 10_000 },
  reporter: [['list'], ['html', { open: 'never', outputFolder: 'playwright-report' }]],
  use: {
    baseURL,
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    acceptDownloads: true,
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
