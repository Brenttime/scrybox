// Small navigation/assertion helpers shared by the specs.
import { expect } from './test.js';

/** Top-nav tab or header icon button by its accessible name. */
export async function goTab(page, name) {
  await page.getByRole('button', { name, exact: true }).first().click();
}

/** Open the app root and wait for the logged-in shell. */
export async function openApp(page) {
  await page.goto('/');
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
