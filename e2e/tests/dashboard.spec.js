import { test, expect } from '../fixtures/test.js';
import { openApp } from '../fixtures/helpers.js';

test('dashboard renders the collection summary @mobile', async ({ page, api }) => {
  const owned = (await api.get('/api/collection')).reduce((n, r) => n + r.quantity, 0);
  expect(owned).toBeGreaterThanOrEqual(8); // seed: 4 Bolt + 2 Elves + Counterspell + Black Bolt
  await openApp(page);
  const main = page.getByRole('main');
  await expect(main.getByRole('heading', { name: 'Dashboard', level: 2 })).toBeVisible();
  // The Cards tile counts the same copies the collection API returns.
  await expect(main).toContainText(new RegExp(`Cards\\s*${owned}(?!\\d)`));
  await expect(main.getByRole('button', { name: /^Decks \d+/ })).toBeVisible();
  await expect(main.getByRole('heading', { name: 'Recently added' })).toBeVisible();
  await expect(main.getByRole('img', { name: 'Black Bolt, Inhuman King' }).first()).toBeVisible();
  for (const tool of ['MTG Rules', 'Commander Wheel', 'Local Scryfall']) {
    await expect(main.getByRole('button', { name: tool })).toBeVisible();
  }
});
