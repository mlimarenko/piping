import { captureLayoutThemes, expect, expectRoutedPage, test } from "./fixtures";
import type { Page } from "@playwright/test";

for (const width of [1440, 2000]) {
  test(`session width is user-controlled and table columns remain reachable at ${width}px`, async ({ appPage: page }) => {
    await page.setViewportSize({ width, height: 900 });
    await page.goto("/connections");
    await expectRoutedPage(page);
    const connect = page.getByTestId(/^quick-access-/).first();
    await connect.click();
    await page.getByRole("menuitem").filter({ hasText: /SSH/ }).first().click();
    const workspace = page.getByTestId("session-workspace");
    await expect(workspace).toBeVisible();
    const dockRight = workspace.getByRole("button", { name: /dock.*right|справа/i });
    if (await dockRight.count()) await dockRight.first().click();
    const resize = workspace.getByRole("slider", { name: /session panel size|размер панели сессий/i });
    await expect(resize).toBeVisible();
    const viewer = workspace.locator("[data-session-pane-viewer]").first();
    const node = await viewer.elementHandle();
    await resize.press("Home");
    await expect(resize).toHaveAttribute("aria-valuenow", "320");
    await expect.poll(async () => Math.round((await workspace.boundingBox())!.width)).toBe(320);
    expect(await viewer.evaluate((element, original) => element === original, node)).toBe(true);
    await resize.press("ArrowLeft");
    await expect.poll(async () => Math.round((await workspace.boundingBox())!.width)).toBe(340);
    await captureLayoutThemes(page, process.env.PWA108_PROOF_DIR, `tree-with-small-session-${width}`);

    await page.getByRole("button", { name: /^web-prod-01/ }).first().click();
    const inspector = page.getByRole("complementary", { name: /selected target details|сведения о выбранной цели/i });
    await expect(inspector).toBeVisible();
    const pin = inspector.getByRole("button", { name: /^pin details$|^закрепить сведения$/i });
    if (await pin.count()) await pin.click();
    await resize.press("End");
    const catalogueSearch = page.getByPlaceholder(/search targets|поиск целей/i);
    await expect.poll(async () => (await catalogueSearch.boundingBox())!.width).toBeGreaterThan(120);
    await expect.poll(async () => {
      const session = (await workspace.boundingBox())!;
      return session.x - (await page.locator("#main-content").boundingBox())!.x - 12;
    }).toBeGreaterThanOrEqual(239.5);
    await resize.press("Home");

    await page.getByRole("button", { name: /catalogue view and actions|вид.*действия.*каталог/i }).click();
    await page.getByRole("menuitem", { name: /^(table|таблица)$/i }).click();
    const table = page.locator('[data-table-id="connections.targets.desktop"]');
    await expect(table.getByRole("columnheader", { name: /^name|^имя/i })).toBeVisible();
    await expect(table.getByRole("columnheader", { name: /^status|^статус/i })).toBeInViewport();
    const scroll = table.locator("[data-table-scroll-viewport]");
    await scroll.evaluate(element => { element.scrollLeft = element.scrollWidth; });
    await expect(table.getByRole("columnheader", { name: /primary ip|основной ip/i })).toBeInViewport();
    await captureLayoutThemes(page, process.env.PWA108_PROOF_DIR, `table-with-small-session-${width}`);
    await workspace.getByRole("button", { name: /session tools|инструменты сессии/i }).first().click();
    await page.getByRole("menuitem", { name: /dock.*bottom|снизу/i }).click();
    await resize.press("Home");
    await expect(resize).toHaveAttribute("aria-valuenow", "140");
    await expect.poll(async () => Math.round((await workspace.boundingBox())!.height)).toBe(140);
    expect(await viewer.evaluate((element, original) => element === original, node)).toBe(true);
  });
}

test("compact tree launch controls remain accessible on a phone", async ({ appPage: page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.goto("/connections");
  await expectRoutedPage(page);
  await page.getByRole("button", { name: /catalogue view and actions|вид.*действия.*каталог/i }).click();
  await page.getByRole("menuitem", { name: /^(tree|дерево)$/i }).click();
  await expect(page.getByRole("menu")).toBeHidden();
  await expect(page.getByTestId(/^quick-access-/).first()).toBeVisible();
  await page.getByTestId(/^quick-access-/).first().click();
  await expect(page.getByRole("menu")).toBeVisible();
  await page.getByRole("menuitem").first().focus();
  await page.keyboard.press("Escape");
  await expect(page.getByRole("menu")).toBeHidden();
  await captureLayoutThemes(page, process.env.PWA108_PROOF_DIR, "tree-mobile");
});

/**
 * The demo backend exposes at most two launch accounts per target, so demo data
 * alone cannot produce a long quick menu. This widens one real launch-options
 * response to 22 accounts; prefix, tree, prefetch, menu rendering and launch
 * handling all stay on the product path.
 */
async function expandLaunchAccounts(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const nativeFetch = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const response = await nativeFetch(input, init);
      const url = new URL(input instanceof Request ? input.url : String(input), location.origin);
      if (!/\/api\/v1\/connections\/targets\/[^/]+\/launch-options$/.test(url.pathname) || !response.ok) return response;
      const payload = await response.json();
      payload.protocols = [{
        protocol: "ssh",
        render: "auto",
        accounts: Array.from({ length: 22 }, (_, index) => ({
          entry_id: `fixture-${index + 1}`,
          kind: "shared",
          label: `Fixture ${index + 1}`,
          username: `fixture_${index + 1}`,
          source: {},
          is_default: false,
          requires_input: false,
          username_only: false,
        })),
      }];
      return Response.json(payload);
    };
  });
}

for (const [width, height, lang] of [[1440, 900, "en"], [390, 660, "ru"]] as const) {
  test(`long quick menu stays inside the viewport at ${width}x${height}`, async ({ appPage: page }) => {
    await page.setViewportSize({ width, height });
    await expandLaunchAccounts(page);
    await page.goto(`/connections?view=tree&lang=${lang}`);
    await expectRoutedPage(page);
    const trigger = page.getByTestId(/^quick-access-/).first();
    await trigger.scrollIntoViewIfNeeded();
    await trigger.click();
    const menu = page.getByRole("menu");
    await expect(menu).toBeVisible();
    const items = menu.getByRole("menuitem");
    await expect(items).toHaveCount(22);

    const box = (await menu.boundingBox())!;
    expect(box.y).toBeGreaterThanOrEqual(0);
    expect(box.y + box.height).toBeLessThanOrEqual(height + 1);
    const scroll = await menu.evaluate(element => ({ client: element.clientHeight, total: element.scrollHeight }));
    expect(scroll.total).toBeGreaterThan(scroll.client);

    const anchor = (await trigger.boundingBox())!;
    await page.mouse.move(anchor.x + anchor.width / 2, anchor.y + anchor.height / 2);
    await page.mouse.move(box.x + Math.min(40, box.width / 2), Math.max(10, Math.min(height - 20, box.y + box.height / 2)), { steps: 20 });
    await page.mouse.wheel(0, 2400);
    await expect.poll(() => menu.evaluate(element => Math.round(element.scrollTop))).toBeGreaterThanOrEqual(scroll.total - scroll.client - 2);
    const last = items.last();
    expect(await last.evaluate(element => {
      const rect = element.getBoundingClientRect();
      return rect.top >= 0 && rect.bottom <= innerHeight
        && element.contains(document.elementFromPoint(rect.x + rect.width / 2, rect.y + rect.height / 2));
    })).toBe(true);

    await page.keyboard.press("ArrowDown");
    await expect(items.first()).toBeFocused();
    await page.keyboard.press("End");
    await expect(last).toBeFocused();
    await captureLayoutThemes(page, process.env.PWA108_PROOF_DIR, `long-quick-menu-${width}`);
    await page.keyboard.press("Escape");
    await expect(menu).toBeHidden();
    await expect(trigger).toBeFocused();
  });
}
