import { test, expect, seed } from '../fixtures/test.js';
import { goTab, openApp, acceptNextConfirm } from '../fixtures/helpers.js';

const A = 'E2E List A';
const B = 'E2E List B';

const listNames = async (api) => (await api.get('/api/lists')).map((l) => l.name);
const listByName = async (api, name) => (await api.get('/api/lists')).find((l) => l.name === name);

async function openLists(page) {
  await openApp(page);
  await goTab(page, 'Lists');
  await expect(page.getByRole('button', { name: 'New List' })).toBeVisible();
}

async function createList(page, name) {
  await page.getByRole('button', { name: 'New List' }).click();
  const dialog = page.locator('.modal-overlay').last();
  await dialog.getByRole('textbox').first().fill(name);
  await dialog.getByRole('button', { name: /^(Create|Save)/ }).click();
}

const tile = (page, name) => page.locator('.list-tile', { hasText: name });

test.describe.serial('lists', () => {
  test('create two lists', async ({ page, api }) => {
    await openLists(page);
    await createList(page, A);
    await expect.poll(() => listNames(api)).toContain(A);
    await openLists(page);
    await createList(page, B);
    await expect.poll(() => listNames(api)).toContain(B);
  });

  test('add a card to a list from Add Cards', async ({ page, api }) => {
    await openApp(page);
    await goTab(page, 'Add Cards');
    await page.getByRole('tab', { name: 'Search cards' }).click();
    await page.getByRole('combobox', { name: 'Add to' }).selectOption({ label: A });
    const box = page.getByRole('main').getByRole('searchbox').first();
    await box.fill(seed().cards.elves.name);
    await box.press('Enter');
    await page.getByRole('button', { name: `Add one ${seed().cards.elves.name}`, exact: true }).first().click();
    const { id } = await listByName(api, A);
    await expect.poll(async () => (await api.get(`/api/lists/${id}`)).cards.map((c) => c.name)).toEqual(['Llanowar Elves']);
    // The list detail view shows it.
    await openLists(page);
    await tile(page, A).click();
    await expect(page.getByRole('heading', { name: A, level: 2 })).toBeVisible();
    await expect(page.getByRole('main').getByText('Llanowar Elves').first()).toBeVisible();
  });

  test('reorder lists by hold-and-drag', async ({ page, api }) => {
    await openLists(page);
    const before = await listNames(api);
    const [first, second] = before.indexOf(A) < before.indexOf(B) ? [A, B] : [B, A];
    // Drag the later tile onto the earlier one.
    const from = await tile(page, second).boundingBox();
    const to = await tile(page, first).boundingBox();
    await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
    await page.mouse.down();
    await page.waitForTimeout(700); // hold to arm (useHoldReorder HOLD_MS)
    await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 12 });
    const saved = page.waitForResponse((r) => r.url().endsWith('/api/lists/order') && r.request().method() === 'PUT');
    await page.mouse.up();
    expect((await saved).ok()).toBe(true);
    await expect.poll(async () => { const n = await listNames(api); return n.indexOf(second) < n.indexOf(first); }).toBe(true);
    // And the new order survives a reload.
    await openLists(page);
    const shown = await page.locator('.list-tile').evaluateAll((els) => els.map((e) => e.innerText));
    expect(shown.findIndex((t) => t.includes(second))).toBeLessThan(shown.findIndex((t) => t.includes(first)));
  });

  test('delete both lists', async ({ page, api }) => {
    for (const name of [A, B]) {
      await openLists(page);
      await tile(page, name).click();
      await expect(page.getByRole('heading', { name, level: 2 })).toBeVisible();
      await page.getByRole('button', { name: 'More list actions' }).click();
      acceptNextConfirm(page);
      await page.getByRole('menuitem', { name: 'Delete List' }).click();
      await expect.poll(() => listNames(api)).not.toContain(name);
    }
    expect(await listNames(api)).toContain('Seed List');
  });
});
