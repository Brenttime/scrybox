import { test, expect } from '../fixtures/test.js';
import { goTab, openApp } from '../fixtures/helpers.js';

// The portal's current query, decoded (independent of + vs %20 encoding).
const portalQuery = (page) => { const u = new URL(page.url()); return u.pathname === '/scryfall-portal/' ? u.searchParams.get('q') : null; };
const LEGENDS = ['Black Bolt, Inhuman King', "D'Vana Tendi, Optimistic Ensign"];

test('in-app Local Scryfall view searches the local index @mobile', async ({ page }) => {
  await openApp(page);
  await goTab(page, 'Search cards');
  const main = page.getByRole('main');
  await expect(main.getByRole('heading', { name: 'Local Scryfall' })).toBeVisible();
  const box = main.getByRole('searchbox', { name: 'Search' });
  await box.fill('t:legendary t:creature');
  const res = page.waitForResponse((r) => r.url().includes('/search') && r.url().includes('legendary'));
  await box.press('Enter');
  expect((await res).ok()).toBe(true);
  // The 192-card fixture holds exactly two legendary creatures.
  await expect(main.getByText('2 cards', { exact: true })).toBeVisible();
  for (const n of LEGENDS) await expect(main.getByRole('img', { name: n })).toBeVisible();
});

test.describe('standalone /scryfall-portal/ site', () => {
  test.use({ anonymous: true }); // public page, no app session involved

  test('loads and its search form returns the fixture results @mobile', async ({ page }) => {
    await page.goto('/scryfall-portal/');
    await expect(page).toHaveTitle(/Scryfall/i);
    const field = page.getByRole('textbox', { name: 'Search for Magic cards' }).first();
    await field.fill('t:legendary t:creature');
    await field.press('Enter');
    await expect.poll(() => portalQuery(page)).toBe('t:legendary t:creature');
    const main = page.getByRole('main');
    await expect(main.getByText('2 cards', { exact: true })).toBeVisible();
    for (const n of LEGENDS) await expect(main.getByRole('img', { name: `${n} card image` })).toBeVisible();
    // A query with no hits says so instead of showing stale results.
    await field.fill('t:legendary c:r');
    await field.press('Enter');
    await expect.poll(() => portalQuery(page)).toBe('t:legendary c:r');
    await expect(main.getByText(/^No cards match your search/)).toBeVisible();
    await expect(main.getByRole('img', { name: / card image$/ })).toHaveCount(0);
  });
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
    .toHaveText(LEGENDS[0], { timeout: 15_000 });
});
