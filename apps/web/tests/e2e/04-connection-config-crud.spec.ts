import { apiRequest, captureLayoutThemes, expect, test, expectRoutedPage } from "./fixtures";

for (const width of [1280, 900, 390]) {
  test(`credential fields share label and control geometry at ${width}px`, async ({ appPage: page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await page.goto("/connections/config/new");
    await expectRoutedPage(page);
    const username = page.getByRole("textbox", { name: /^(username|пользователь)$/i });
    const password = page.getByRole("textbox", { name: /^(password|пароль)$/i });
    await expect(username).toBeVisible();
    await expect(password).toBeVisible();
    const measure = (element: HTMLElement) => {
      const label = document.querySelector(`label[for="${CSS.escape(element.id)}"]`)!;
      const control = element.getBoundingClientRect();
      const heading = label.getBoundingClientRect();
      return { x: control.x, y: control.y, height: control.height, labelY: heading.y, gap: control.top - heading.bottom };
    };
    const user = await username.evaluate(measure);
    const secret = await password.evaluate(measure);
    expect(Math.abs(user.height - secret.height)).toBeLessThanOrEqual(1);
    expect(Math.abs(user.gap - secret.gap)).toBeLessThanOrEqual(1);
    if (Math.abs(user.x - secret.x) > 1) {
      expect(Math.abs(user.y - secret.y)).toBeLessThanOrEqual(1);
      expect(Math.abs(user.labelY - secret.labelY)).toBeLessThanOrEqual(1);
    } else {
      expect(secret.y).toBeGreaterThan(user.y + user.height);
    }
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    await username.scrollIntoViewIfNeeded();
    await password.scrollIntoViewIfNeeded();
    await captureLayoutThemes(page, process.env.PIPING_LAYOUT_ARTIFACT_DIR, `credential-fields-${width}`);
  });
}

test.describe("connection-config CRUD", () => {
  test("creates, edits and deletes a connection configuration through its pages", async ({ appPage: page }) => {
    const recordName = `e2e-connconf-${Date.now()}`;
    await page.goto("/connections/config");
    await expectRoutedPage(page);
    await page.getByRole("link", { name: /create configuration|создать конфигурацию/i }).click();
    await expect(page).toHaveURL(/\/connections\/config\/new$/);
    await page.getByRole("textbox", { name: /^Name|^Название/i }).fill(recordName);
    await expect(page.getByRole("textbox", { name: /^Name|^Название/i })).toHaveValue(recordName);
    await page.getByRole("button", { name: /create configuration|создать конфигурацию/i }).click();
    await expect(page).toHaveURL(/\/connections\/config\/[^/]+\?tab=assignments$/, { timeout: 10_000 });

    const header = page.locator('[data-slot="app-header"]');
    await header.getByRole("link", { name: /^(edit|изменить|редактировать)$/i }).click();
    await expect(page).toHaveURL(/\/connections\/config\/[^/]+\/edit$/);
    await page.getByRole("textbox", { name: /^Name|^Название/i }).fill(`${recordName}-edited`);
    await page.getByRole("button", { name: /save changes|сохранить изменения/i }).click();
    await expect(page).toHaveURL(/\/connections\/config\/[^/]+$/, { timeout: 10_000 });
    await expect(page.getByRole("heading", { name: `${recordName}-edited`, exact: true })).toBeVisible();
    const readback = await apiRequest(page, "GET", "/api/v1/connection-config/records", { params: { limit: 1000, offset: 0 } });
    expect(readback.ok(), await readback.text()).toBeTruthy();
    const created = await readback.json() as { items: { name: string }[] };
    expect(created.items.map(item => item.name)).toContain(`${recordName}-edited`);

    await header.getByRole("button", { name: /^(delete|удалить)$/i }).click();
    const confirm = page.getByRole("alertdialog");
    await expect(confirm).toBeVisible();
    await confirm.getByRole("button", { name: /^(delete|удалить)$/i }).click();
    await expect(page).toHaveURL(/\/connections\/config$/, { timeout: 10_000 });
    const listing = await apiRequest(page, "GET", "/api/v1/connection-config/records", { params: { limit: 1000, offset: 0 } });
    expect(listing.ok(), await listing.text()).toBeTruthy();
    const remaining = await listing.json() as { items: { name: string }[] };
    const names = remaining.items.map(item => item.name);
    expect(names).not.toContain(recordName);
    expect(names).not.toContain(`${recordName}-edited`);
  });
});
