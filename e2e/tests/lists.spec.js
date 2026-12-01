import { test, expect, seed } from '../fixtures/test.js';
import { goTab, openApp, acceptNextConfirm } from '../fixtures/helpers.js';
import { cleanupCreated } from '../fixtures/cleanup.mjs';

const A = 'E2E List A';
const B = 'E2E List B';

const listNames = async (api) => (await api.get('/api/lists')).map((l) => l.name);
const listByName = async (api, name) => (await api.get('/api/lists')).find((l) => l.name === name);
const tile = (page, name) => page.locator('.hold-reorder').filter({ has: page.locator('.list-tile', { hasText: name }) });
// Rendered tile order, as the known list names each tile shows (longest match
// first so one name containing another cannot be misread).
const shownNames = async (page, known) => {
  const byLength = [...known].sort((a, b) => b.length - a.length);
  const texts = await page.locator('.list-tile').allInnerTexts();
  return texts.map((t) => byLength.find((n) => t.includes(n)) ?? `<unknown: ${t.slice(0, 40)}>`);
};

async function openLists(page, expectNames) {
  await openApp(page);
  await goTab(page, 'Lists');
  await expect(page.getByRole('button', { name: 'New List' })).toBeVisible();
  if (expectNames) await expect.poll(() => shownNames(page, expectNames)).toEqual(expectNames);
}

async function createList(page, name) {
  await page.getByRole('button', { name: 'New List' }).click();
  const dialog = page.locator('.modal-overlay').last();
  await dialog.getByRole('textbox').first().fill(name);
  await dialog.getByRole('button', { name: /^(Create|Save)/ }).click();
}

// Delete only lists this test created (see fixtures/cleanup.mjs).
cleanupCreated(test, { path: '/api/lists' });

test('list lifecycle: create, add a card, reorder, delete', async ({ page, api }) => {
  const seeded = await listNames(api);
  expect(seeded).toEqual(['Seed List']);
  const elves = seed().cards.elves.name;

  await test.step('create two lists', async () => {
    await openLists(page);
    await createList(page, A);
    await expect.poll(() => listNames(api)).toContain(A);
    await openLists(page);
    await createList(page, B);
    await expect.poll(async () => (await listNames(api)).sort()).toEqual([A, B, 'Seed List'].sort());
  });

  await test.step('add a card to a list from Add Cards', async () => {
    await openApp(page);
    await goTab(page, 'Add Cards');
    await page.getByRole('tab', { name: 'Search cards' }).click();
    await page.getByRole('combobox', { name: 'Add to' }).selectOption({ label: A });
    const box = page.getByRole('main').getByRole('searchbox').first();
    await box.fill(elves);
    await box.press('Enter');
    await page.getByRole('button', { name: `Add one ${elves}`, exact: true }).first().click();
    const { id } = await listByName(api, A);
    await expect.poll(async () => (await api.get(`/api/lists/${id}`)).cards.map((c) => [c.name, c.quantity])).toEqual([[elves, 1]]);
    await openLists(page);
    await page.locator('.list-tile', { hasText: A }).click();
    await expect(page.getByRole('heading', { name: A, level: 2 })).toBeVisible();
    await expect(page.getByRole('main').getByRole('img', { name: elves })).toBeVisible();
  });

  await test.step('reorder by hold-and-drag', async () => {
    const before = await listNames(api);
    await openLists(page, before);
    // Drag the later of the two E2E lists onto the earlier one.
    const [first, second] = before.indexOf(A) < before.indexOf(B) ? [A, B] : [B, A];
    const want = [...before];
    want.splice(want.indexOf(second), 1);
    want.splice(want.indexOf(first), 0, second);
    const from = await tile(page, second).boundingBox();
    const to = await tile(page, first).boundingBox();
    await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
    await page.mouse.down();
    await expect(tile(page, second)).toHaveClass(/is-dragging/); // the hold armed the drag
    await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 12 });
    const saved = page.waitForResponse((r) => r.url().endsWith('/api/lists/order') && r.request().method() === 'PUT');
    await page.mouse.up();
    expect((await saved).ok()).toBe(true);
    await expect.poll(() => listNames(api)).toEqual(want);
    await openLists(page, want); // persisted: a fresh load renders the new order
  });

  await test.step('delete both lists', async () => {
    for (const name of [A, B]) {
      await openLists(page);
      await page.locator('.list-tile', { hasText: name }).click();
      await expect(page.getByRole('heading', { name, level: 2 })).toBeVisible();
      await page.getByRole('button', { name: 'More list actions' }).click();
      acceptNextConfirm(page);
      await page.getByRole('menuitem', { name: 'Delete List' }).click();
      await expect.poll(() => listNames(api)).not.toContain(name);
    }
    expect(await listNames(api)).toEqual(seeded);
    await openLists(page, seeded);
  });
});
