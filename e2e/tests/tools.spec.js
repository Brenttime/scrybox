import { test, expect } from '../fixtures/test.js';
import { goTab, openApp } from '../fixtures/helpers.js';

test('Scryfall portal loads and searches the local index @mobile', async ({ page }) => {
  await openApp(page);
  await goTab(page, 'Search cards');
  await expect(page.getByRole('heading', { name: 'Local Scryfall' })).toBeVisible();
  const box = page.getByRole('main').getByRole('searchbox', { name: 'Search' });
  await box.fill('t:legendary t:creature');
  const res = page.waitForResponse((r) => r.url().includes('/search') && r.url().includes('legendary'));
  await box.press('Enter');
  expect((await res).ok()).toBe(true);
  // The 192-card fixture holds exactly two legendary creatures.
  const main = page.getByRole('main');
  await expect(main.getByText('2 cards', { exact: true })).toBeVisible();
  await expect(main.getByRole('img', { name: 'Black Bolt, Inhuman King' })).toBeVisible();
  await expect(main.getByRole('img', { name: "D'Vana Tendi, Optimistic Ensign" })).toBeVisible();
});

test('Commander Wheel opens, spins, and lands on an owned commander', async ({ page }) => {
  await openApp(page);
  await page.getByRole('main').getByRole('button', { name: 'Commander Wheel' }).click();
  const main = page.getByRole('main');
  await expect(main.getByRole('heading', { name: 'Commander Wheel', level: 2 })).toBeVisible();
  // The fixture's whole commander pool is on the wheel...
  await expect(main.getByText(/\b3 commanders on the wheel/)).toBeVisible();
  // ...and "only my collection" narrows it to the one owned commander, so the
  // spin result is deterministic.
  await main.getByRole('checkbox', { name: 'Only cards in my collection' }).check();
  await expect(main.getByText(/\b1 of 3 commanders are in your collection/)).toBeVisible();
  await main.getByRole('button', { name: 'Spin' }).click();
  await expect(main.getByRole('status').getByRole('heading', { level: 3 }))
    .toHaveText('Black Bolt, Inhuman King', { timeout: 15_000 });
});
