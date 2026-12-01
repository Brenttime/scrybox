import { readFileSync } from 'node:fs';
import { test, expect } from '../fixtures/test.js';
import { goTab, openApp } from '../fixtures/helpers.js';

async function openSection(page, name) {
  await openApp(page);
  await goTab(page, 'Settings');
  await expect(page.getByRole('heading', { name: 'Account Settings' })).toBeVisible();
  await page.getByRole('button', { name }).click();
}

test.describe.serial('settings', () => {
  test('collection sharing toggle saves and survives a reload', async ({ page, api }) => {
    const before = (await api.get('/api/auth/me')).user;
    const was = !!before.share_enabled;
    await openSection(page, 'Collection Sharing');
    // The checkbox is visually hidden inside a styled switch; click the switch.
    const box = page.getByRole('main').getByRole('checkbox').first();
    const flip = async () => {
      const saved = page.waitForResponse((r) => r.url().endsWith('/api/auth/settings') && r.request().method() === 'PUT');
      await page.locator('label.switch-control').first().click();
      expect((await saved).ok()).toBe(true);
    };
    await expect(box).toBeChecked({ checked: was });
    await flip();
    const me = async () => !!(await api.get('/api/auth/me')).user.share_enabled;
    await expect.poll(me).toBe(!was);
    await page.reload();
    await page.getByRole('button', { name: 'Collection Sharing' }).click();
    await expect(box).toBeChecked({ checked: !was });
    // Restore for later specs.
    await flip();
    await expect.poll(me).toBe(was);
  });
});

test.describe('export', () => {
  for (const [label, ext, check] of [
    ['Export CSV', 'csv', (t) => expect(t.split('\n')[0]).toMatch(/name/i)],
    ['Export JSON', 'json', (t) => expect(Array.isArray(JSON.parse(t)) || typeof JSON.parse(t) === 'object').toBe(true)],
  ]) {
    test(`${label} downloads the collection`, async ({ page }) => {
      await openSection(page, 'Collection Backup & Data');
      const dl = page.waitForEvent('download');
      await page.getByRole('button', { name: label }).click();
      const file = await dl;
      expect(file.suggestedFilename()).toBe(`scrybox_collection.${ext}`);
      const text = readFileSync(await file.path(), 'utf8');
      check(text);
      for (const name of ['Lightning Bolt', 'Llanowar Elves', 'Counterspell', 'Black Bolt, Inhuman King']) {
        expect(text).toContain(name);
      }
    });
  }
});
