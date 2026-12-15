import { test, expect, seed } from '../fixtures/test.js';
import { goTab, openApp, acceptNextConfirm, collectionNames } from '../fixtures/helpers.js';
import { cleanupCreated } from '../fixtures/cleanup.mjs';

const BOLT = 'Lightning Bolt';
const ELVES = 'Llanowar Elves';
const COUNTER = 'Counterspell';
const BLACK_BOLT = 'Black Bolt, Inhuman King';

async function openCollection(page) {
  await openApp(page);
  await goTab(page, 'Collection');
  await expect(page.getByRole('textbox', { name: 'Search Cards' })).toBeVisible();
}

async function searchCollection(page, q) {
  const box = page.getByRole('textbox', { name: 'Search Cards' });
  await box.fill(q);
  await box.press('Enter');
}

test('card formats show legality and game changer on every viewport @mobile', async ({ page }) => {
  await page.route('**/api/cards/*/legalities', route => route.fulfill({
    json: { game_changer: true, legalities: { commander: 'legal', modern: 'not_legal', legacy: 'banned', vintage: 'restricted' } },
  }));
  await openCollection(page);
  await searchCollection(page, BOLT);
  await page.getByRole('main').getByRole('img', { name: BOLT }).first().click();
  await page.getByText('Formats', { exact: true }).click();
  const formats = page.locator('.ci-legalities');
  await expect(formats.getByText('Commander Game Changer')).toBeVisible();
  for (const [format, status] of [['Commander', 'Legal'], ['Modern', 'Not legal'], ['Legacy', 'Banned'], ['Vintage', 'Restricted']]) {
    await expect(formats.locator('.ci-format').filter({ hasText: format })).toContainText(status);
  }
});

test('card legality API reads the local index and requires authentication', async ({ api, request }) => {
  const path = `/api/cards/${seed().cards.bolt.id}/legalities`;
  expect((await request.get(path)).status()).toBe(401);
  const card = await api.get(path);
  expect(card.legalities).toMatchObject({ commander: 'legal', modern: 'legal', historic: 'banned' });
  expect(card.game_changer).toBe(false);
});

test.describe('collection search (Scryfall syntax via local-scryfall)', () => {
  // Seeded owned cards: Bolt (sld, rare, R instant), Elves (m12, common, G
  // creature), Counterspell (dmr, common, U instant), Black Bolt (msc, rare,
  // W/U legendary creature). Each query must narrow to exactly these names.
  const cases = [
    ['c:r', [BOLT]],
    ['t:creature', [BLACK_BOLT, ELVES]],
    ['set:dmr', [COUNTER]],
    ['r:rare', [BLACK_BOLT, BOLT]],
    ['is:commander', [BLACK_BOLT]],
  ];
  for (const [q, want] of cases) {
    test(`"${q}" narrows the owned cards`, async ({ page }) => {
      await openCollection(page);
      await expect.poll(() => collectionNames(page)).toEqual(expect.arrayContaining([BLACK_BOLT, COUNTER, ELVES, BOLT]));
      await searchCollection(page, q);
      await expect.poll(() => collectionNames(page)).toEqual([...want].sort());
    });
  }

  test('is:commander narrows on every viewport @mobile', async ({ page }) => {
    await openCollection(page);
    await searchCollection(page, 'is:commander');
    await expect.poll(() => collectionNames(page)).toEqual([BLACK_BOLT]);
  });
});

test.describe('collection add / edit / delete', () => {
  const SHOCK = 'Shock';
  // Scrybox stores one row per physical copy (stacks split), so a card's
  // owned state is the multiset of its rows' printings.
  const rowsFor = async (api, name) => (await api.get('/api/collection')).filter((r) => r.name === name);
  const copies = async (api, name) => (await rowsFor(api, name)).flatMap((r) => Array(r.quantity).fill(r.printing)).sort();

  // Delete only collection rows this test created (see fixtures/cleanup.mjs).
  cleanupCreated(test, { path: '/api/collection', idOf: (r) => r.entry_id });

  test('add a card, edit quantity + foil, delete a copy', async ({ page, api }) => {
    expect(await copies(api, SHOCK)).toEqual([]);
    const seededBolts = await copies(api, seed().cards.bolt.name);

    await test.step('add from Add Cards search', async () => {
      await openApp(page);
      await goTab(page, 'Add Cards');
      await page.getByRole('tab', { name: 'Search cards' }).click();
      const box = page.getByRole('main').getByRole('searchbox').first();
      await box.fill(SHOCK);
      await box.press('Enter');
      await page.getByRole('button', { name: `Add one ${SHOCK}`, exact: true }).first().click();
      await expect.poll(() => copies(api, SHOCK)).toEqual(['Normal']);
    });

    await test.step('edit quantity and foil in the card inspector', async () => {
      await openCollection(page);
      await searchCollection(page, SHOCK);
      await expect.poll(() => collectionNames(page)).toEqual([SHOCK]);
      await page.getByRole('main').getByRole('img', { name: SHOCK }).first().click();
      await page.getByRole('button', { name: 'Edit Card' }).click();
      await page.getByRole('button', { name: 'Increase quantity' }).click();
      await page.getByRole('button', { name: 'Increase quantity' }).click();
      await expect(page.getByRole('textbox', { name: 'Quantity' })).toHaveValue('3');
      await page.getByRole('button', { name: 'Non-foil' }).click();
      await expect(page.getByRole('button', { name: 'Foil', exact: true })).toBeVisible();
      await page.getByRole('button', { name: 'Save Changes' }).click();
      await expect.poll(() => copies(api, SHOCK)).toEqual(['Holofoil', 'Holofoil', 'Holofoil']);
    });

    await test.step('delete one copy', async () => {
      await openCollection(page);
      await searchCollection(page, SHOCK);
      await page.getByRole('main').getByRole('img', { name: SHOCK }).first().click();
      await page.getByRole('button', { name: 'Edit Card' }).click();
      acceptNextConfirm(page);
      await page.getByRole('button', { name: 'Delete Card' }).click();
      await expect.poll(() => copies(api, SHOCK)).toEqual(['Holofoil', 'Holofoil']);
      await expect(page.getByRole('button', { name: 'Delete Card' })).toHaveCount(0);
      // Other cards are untouched.
      expect(await copies(api, seed().cards.bolt.name)).toEqual(seededBolts);
    });
  });
});
