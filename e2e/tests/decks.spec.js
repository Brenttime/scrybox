import { test, expect, seed } from '../fixtures/test.js';
import { goTab, openApp, acceptNextConfirm } from '../fixtures/helpers.js';
import { cleanupCreated } from '../fixtures/cleanup.mjs';

const DECK = 'E2E Deck';

const decksNamed = async (api, name) => (await api.get('/api/decks')).filter((d) => d.name === name);
const deckCards = async (api, id) => (await api.get(`/api/decks/${id}`)).cards.map((c) => [c.name, c.quantity]).sort();

async function openDecks(page) {
  await openApp(page);
  await goTab(page, 'Decks');
  await expect(page.getByRole('button', { name: 'Add Deck' })).toBeVisible();
}

// Delete only decks this test created (see fixtures/cleanup.mjs).
cleanupCreated(test, { path: '/api/decks' });

test('deck lifecycle: create, add a card, remove it, delete the deck', async ({ page, api }) => {
  expect(await decksNamed(api, DECK)).toEqual([]);
  const card = seed().cards.counterspell.name;
  let id;

  await test.step('create', async () => {
    await openDecks(page);
    await page.getByRole('button', { name: 'Add Deck' }).click();
    await page.getByRole('button', { name: /^Build or import a deck/ }).click();
    await page.getByPlaceholder('e.g. Atarka Red or Aggro White...').fill(DECK);
    await page.getByRole('button', { name: 'Create Deck' }).click();
    await expect(page.getByRole('heading', { name: DECK, level: 3 })).toBeVisible();
    const made = await decksNamed(api, DECK);
    expect(made).toHaveLength(1);
    id = made[0].id;
    expect(await deckCards(api, id)).toEqual([]);
  });

  await test.step('add an owned card through the deck search', async () => {
    await page.getByRole('heading', { name: DECK, level: 3 }).click();
    await expect(page.getByRole('heading', { name: DECK, level: 2 })).toBeVisible();
    const box = page.getByRole('searchbox', { name: 'Add a card…' });
    await box.fill(card);
    await box.press('Enter');
    await page.getByTitle('Add to deck').first().click();
    await expect.poll(() => deckCards(api, id)).toEqual([[card, 1]]);
    await expect(page.getByRole('main').getByRole('button', { name: card, exact: true })).toBeVisible();
  });

  await test.step('remove it from the deck', async () => {
    await page.getByRole('main').getByRole('button', { name: card, exact: true }).click();
    await page.getByRole('button', { name: 'Remove from deck' }).last().click();
    await expect.poll(() => deckCards(api, id)).toEqual([]);
    await expect(page.getByRole('main').getByRole('button', { name: card, exact: true })).toHaveCount(0);
  });

  await test.step('delete the deck', async () => {
    await page.getByRole('button', { name: 'More deck actions' }).click();
    acceptNextConfirm(page);
    await page.getByRole('menuitem', { name: 'Delete Deck' }).click();
    await expect.poll(() => decksNamed(api, DECK)).toEqual([]);
    await openDecks(page);
    await expect(page.getByRole('heading', { name: 'Seed Deck', level: 3 })).toBeVisible();
    await expect(page.getByRole('heading', { name: DECK, level: 3 })).toHaveCount(0);
  });
});
