import { test, expect } from '../fixtures/test.js';
import { CREDS } from '../fixtures/constants.js';
import { goTab } from '../fixtures/helpers.js';

async function submitLogin(page, password) {
  await page.goto('/');
  await page.getByPlaceholder(/username/i).fill(CREDS.username);
  await page.getByPlaceholder(/password/i).first().fill(password);
  await page.getByRole('button', { name: /^(log ?in|sign ?in)$/i }).click();
}

test.describe('auth', () => {
  test.use({ anonymous: true });

  test('login with the owner account, then log out @mobile', async ({ page, request }) => {
    await submitLogin(page, CREDS.password);
    await expect(page.getByRole('heading', { name: 'Dashboard', level: 2 })).toBeVisible();
    const token = await page.evaluate(() => localStorage.getItem('bindarr_token'));
    const me = () => request.get('/api/auth/me', { headers: { Authorization: `Bearer ${token}` } });
    expect((await me()).status()).toBe(200);

    await goTab(page, 'Settings');
    await page.getByRole('button', { name: 'Log Out' }).click();
    await expect(page.getByPlaceholder(/password/i).first()).toBeVisible();
    expect(await page.evaluate(() => localStorage.getItem('bindarr_token'))).toBeNull();
    // The server session is gone too, and a reload stays logged out.
    await expect.poll(async () => (await me()).status()).toBe(401);
    await page.reload();
    await expect(page.getByPlaceholder(/password/i).first()).toBeVisible();
  });

  test.describe('bad credentials', () => {
    // The 401 and Login.jsx's console.error(err) are the behaviour under test.
    test.use({ allowedConsoleError: /status of 401 .*\/api\/auth\/login$|^Error: Invalid username or password\b/ });

    test('a wrong password shows an error and stays on the login form', async ({ page }) => {
      const res = page.waitForResponse((r) => r.url().endsWith('/api/auth/login'));
      await submitLogin(page, 'definitely-wrong-password');
      expect((await res).status()).toBe(401);
      await expect(page.getByText(/invalid|incorrect|wrong/i)).toBeVisible();
      await expect(page.getByRole('heading', { name: 'Dashboard', level: 2 })).toHaveCount(0);
    });
  });
});
