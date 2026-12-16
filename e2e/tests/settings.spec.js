import { readFileSync } from 'node:fs';
import { test, expect } from '../fixtures/test.js';
import { goTab, openApp } from '../fixtures/helpers.js';

async function openSection(page, name) {
  await openApp(page);
  await goTab(page, 'Settings');
  await expect(page.getByRole('heading', { name: 'Account Settings' })).toBeVisible();
  await page.getByRole('button', { name }).click();
}

test('settings: collection sharing toggle saves and survives a reload', async ({ page, api }) => {
  const me = async () => !!(await api.get('/api/auth/me')).user.share_enabled;
  const was = await me();
  await openSection(page, 'Collection Sharing');
  // The checkbox is visually hidden inside a styled switch; click the switch.
  const box = page.getByRole('main').getByRole('checkbox').first();
  const flip = async () => {
    const saved = page.waitForResponse((r) => r.url().endsWith('/api/auth/settings') && r.request().method() === 'PUT');
    await page.locator('label.switch-control').first().click();
    expect((await saved).ok()).toBe(true);
  };
  try {
    await expect(box).toBeChecked({ checked: was });
    await flip();
    await expect.poll(me).toBe(!was);
    await page.reload();
    await page.getByRole('button', { name: 'Collection Sharing' }).click();
    await expect(box).toBeChecked({ checked: !was });
  } finally {
    if ((await me()) !== was) await api.put('/api/auth/settings', { share_enabled: was });
  }
});

test('settings: API key can be created, used for read-only access, and revoked', async ({ page, api, request }) => {
  try {
    await api.del('/api/auth/api-key');
    await openSection(page, 'API Keys');
    const keyInput = page.getByLabel('API Keys');
    const hasKeyInUi = await keyInput.count() > 0;
    const create = page.getByRole('button', { name: hasKeyInUi ? 'Replace Key' : 'Create API Key' });

    if (hasKeyInUi) page.once('dialog', (dialog) => dialog.accept());
    await create.click();
    await expect(keyInput).toHaveValue(/^bnd_[a-f0-9]{48}$/);
    const key = await keyInput.inputValue();

    const read = await request.get('/api/stats/networth', { headers: { Authorization: 'Bearer ' + key } });
    expect(read.ok()).toBe(true);
    const write = await request.post('/api/auth/logout', { headers: { Authorization: 'Bearer ' + key } });
    expect(write.status()).toBe(403);

    page.once('dialog', (dialog) => dialog.accept());
    await page.getByRole('button', { name: 'Revoke' }).click();
    await expect(keyInput).toHaveCount(0);
    const revoked = await request.get('/api/stats/networth', { headers: { Authorization: 'Bearer ' + key } });
    expect(revoked.status()).toBe(401);
  } finally {
    await api.del('/api/auth/api-key');
  }
});

// RFC 4180 parse (quoted cells, "" escapes, commas inside quotes).
function parseCsv(text) {
  const rows = []; let row = []; let cell = ''; let q = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (q) {
      if (ch === '"' && text[i + 1] === '"') { cell += '"'; i++; } else if (ch === '"') q = false; else cell += ch;
    } else if (ch === '"') q = true;
    else if (ch === ',') { row.push(cell); cell = ''; }
    else if (ch === '\n' || ch === '\r') { if (ch === '\r' && text[i + 1] === '\n') i++; row.push(cell); rows.push(row); row = []; cell = ''; }
    else cell += ch;
  }
  if (cell || row.length) { row.push(cell); rows.push(row); }
  const [head, ...body] = rows.filter((r) => r.length > 1);
  return body.map((r) => Object.fromEntries(head.map((h, i) => [h, r[i]])));
}

const totals = (rows, name, qty) => rows.reduce((m, r) => ({ ...m, [name(r)]: (m[name(r)] ?? 0) + Number(qty(r)) }), {});

test.describe('export', () => {
  const formats = [
    ['Export CSV', 'csv', (t) => parseCsv(t), (r) => r.Name, (r) => r.Quantity],
    ['Export JSON', 'json', (t) => JSON.parse(t), (r) => r.name, (r) => r.quantity],
  ];
  for (const [label, ext, parse, name, qty] of formats) {
    test(`${label} downloads exactly the owned cards and copy counts`, async ({ page, api }) => {
      const want = totals(await api.get('/api/collection'), (r) => r.name, (r) => r.quantity);
      expect(Object.keys(want)).toEqual(expect.arrayContaining(['Lightning Bolt', 'Black Bolt, Inhuman King']));
      await openSection(page, 'Collection Backup & Data');
      const dl = page.waitForEvent('download');
      await page.getByRole('button', { name: label }).click();
      const file = await dl;
      expect(file.suggestedFilename()).toBe(`scrybox_collection.${ext}`);
      const rows = parse(readFileSync(await file.path(), 'utf8'));
      expect(totals(rows, name, qty)).toEqual(want);
    });
  }
});
