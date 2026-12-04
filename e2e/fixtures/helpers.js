// Small navigation/assertion helpers shared by the specs.
import { expect } from './test.js';

/** Top-nav tab or header icon button by its accessible name. */
export async function goTab(page, name) {
  await page.getByRole('button', { name, exact: true }).first().click();
}

/**
 * Open the app root on the Dashboard and wait for the logged-in shell.
 * Within one test the app remembers the last tab/deck/list (utils/viewMemory.js)
 * and restores it on load; forget that so each step starts from a known view.
 * A modal closing just before (utils/useBackGuard.js pops its history entry
 * with history.back()) can abort the navigation with ERR_ABORTED; that is the
 * app's own navigation winning the race, so retry it.
 */
export async function openApp(page) {
  if (page.url().startsWith('http')) {
    await page.evaluate(() => {
      for (const k of Object.keys(localStorage)) {
        if (/^scrybox_view_|^bindarr_last_(deck|list)$/.test(k)) localStorage.removeItem(k);
      }
    });
  }
  for (let attempt = 1; ; attempt++) {
    try {
      await page.goto('/');
      break;
    } catch (e) {
      if (attempt >= 3 || !/ERR_ABORTED/.test(e.message)) throw e;
    }
  }
  await expect(page.getByRole('banner').getByRole('heading', { name: /Scry\s*box/ })).toBeVisible();
}

/** Accept the next window.confirm() the page raises. */
export function acceptNextConfirm(page) {
  page.once('dialog', (d) => d.accept());
}

/** Names of the cards currently rendered in the Collection grid/list. */
export async function collectionNames(page) {
  return page.locator('main img[alt]').evaluateAll((imgs) => [...new Set(imgs.map((i) => i.alt))].sort());
}
