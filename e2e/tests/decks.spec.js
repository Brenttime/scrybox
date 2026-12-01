import { test, expect, seed } from '../fixtures/test.js';
import { goTab, openApp, acceptNextConfirm } from '../fixtures/helpers.js';

const DECK = 'E2E Deck';

const deckByName = async (api, name) => (await api.get('/api/decks')).find((d) => d.name === name);
const deckCards = async (api, id) => {
  const d = await api.get(`/api/decks/${id}`);
  return (d.cards || []).map((c) => [c.name, c.quantity]).sort();
};

async function openDeck(page, name) {
  await openApp(page);
  await goTab(page, 'Decks');
  await page.getByRole('heading', { name, level: 3 }).first().click();
  await expect(page.getByRole('heading', { name, level: 2 })).toBeVisible();
}

test.describe.serial('decks', () => {
  test('create a deck', async ({ page, api }) => {
    expect(await deckByName(api, DECK)).toBeUndefined();
    await openApp(page);
    await goTab(page, 'Decks');
    await page.getByRole('button', { name: 'Add Deck' }).click();
    await page.getByRole('button', { name: /^Build or import a deck/ }).click();
    await page.getByPlaceholder('e.g. Atarka Red or Aggro White...').fill(DECK);
    await page.getByRole('button', { name: 'Create Deck' }).click();
    await expect(page.getByRole('heading', { name: DECK, level: 3 })).toBeVisible();
    expect(await deckByName(api, DECK)).toMatchObject({ name: DECK });
  });

  test('add an owned card through the deck search', async ({ page, api }) => {
    await openDeck(page, DECK);
    const box = page.getByRole('searchbox', { name: 'Add a card…' });
    await box.fill(seed().cards.counterspell.name);
    await box.press('Enter');
    await page.getByTitle('Add to deck').first().click();
    const { id } = await deckByName(api, DECK);
    await expect.poll(() => deckCards(api, id)).toEqual([['Counterspell', 1]]);
    await expect(page.getByRole('button', { name: 'Counterspell' }).first()).toBeVisible();
  });

  test('remove the card from the deck', async ({ page, api }) => {
    await openDeck(page, DECK);
    await page.getByRole('main').getByRole('button', { name: 'Counterspell' }).first().click();
    await page.getByRole('button', { name: 'Remove from deck' }).last().click();
    const { id } = await deckByName(api, DECK);
    await expect.poll(() => deckCards(api, id)).toEqual([]);
  });

  test('delete the deck', async ({ page, api }) => {
    await openDeck(page, DECK);
    await page.getByRole('button', { name: 'More deck actions' }).click();
    acceptNextConfirm(page);
    await page.getByRole('menuitem', { name: 'Delete Deck' }).click();
    await expect.poll(() => deckByName(api, DECK)).toBeUndefined();
    // The seeded deck survives.
    expect(await deckByName(api, 'Seed Deck')).toBeTruthy();
  });
});
