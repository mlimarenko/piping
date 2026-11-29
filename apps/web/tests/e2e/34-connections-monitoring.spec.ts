import type { Page } from "@playwright/test";
import { captureLayoutThemes, expect, test } from "./fixtures";

const PROOF_DIR = process.env.PIP672_PROOF_DIR;

function treeRow(page: Page, name: string) {
  return page.getByText(name, { exact: true }).first().locator("xpath=ancestor::div[@role='button'][1]");
}

function tableRow(page: Page, name: string) {
  return page.locator('tr[role="button"]').filter({ hasText: name }).first();
}

function card(page: Page, name: string) {
  return page.locator('[data-slot="surface-card"]').filter({ hasText: name }).first();
}

async function switchView(page: Page, view: "Tree" | "Cards" | "Table") {
  await page.getByRole("group", { name: /Workspace view/i })
    .getByRole("button", { name: view, exact: true })
    .click();
}

async function expectNoDocumentOverflow(page: Page) {
  const width = await page.evaluate(() => ({
    client: document.documentElement.clientWidth,
    scroll: document.documentElement.scrollWidth,
  }));
  expect(width.scroll).toBeLessThanOrEqual(width.client + 1);
}

for (const viewport of [
  { name: "desktop", width: 1440, height: 1000 },
  { name: "mobile", width: 390, height: 844 },
] as const) {
  test.describe(`connections monitoring presentation ${viewport.name}`, () => {
    test.beforeEach(async ({ page }) => {
      await page.setViewportSize({ width: viewport.width, height: viewport.height });
    });

    test("tree keeps inventory only for unconfigured targets and per-metric states for configured ones", async ({ appPage: page }) => {
      await page.goto("/connections?view=tree");
      const web = treeRow(page, "web-prod-01");
      await expect(web).toBeVisible();
      await expect(web.getByRole("img", { name: /Inventory: Active/i })).toBeVisible();
      await expect(web.getByRole("group", { name: /Metrics/i })).toBeVisible();
      await expect(web.getByLabel(/CPU utilization/)).toBeVisible();
      await expect(web.getByLabel(/Network receive/)).toBeVisible();
      await expect(web.getByText("Unknown", { exact: true })).toHaveCount(0);

      // Configured but no cached values: every chosen metric stays visible and
      // honest, including its own no-data label, rather than collapsing to one
      // anonymous chip or becoming down/zero.
      const db = treeRow(page, "db-primary-01");
      await expect(db.getByLabel(/CPU utilization.*no data/i)).toBeVisible();
      await expect(db.getByLabel(/Available memory.*no data/i)).toBeVisible();
      await expect(db.getByText("Unknown", { exact: true })).toHaveCount(0);
      await expect(db.getByText("Down", { exact: true })).toHaveCount(0);

      // No monitoring configuration and no source resolution both render nothing.
      const jump = treeRow(page, "win-rdp-jump");
      await expect(jump.getByRole("group", { name: /Metrics/i })).toHaveCount(0);
      await expect(jump.getByText(/No data|Unknown/)).toHaveCount(0);

      const router = treeRow(page, "edge-router-01");
      await expect(router.getByRole("group", { name: /Metrics/i })).toHaveCount(0);

      // Many selected metrics stay reachable in saved order.
      const appNode = treeRow(page, "app-node-02");
      await expect(appNode.getByLabel(/CPU utilization/)).toBeVisible();
      await expect(appNode.getByText(/HTTP API p99 request rate \(5m window\)/)).toBeVisible();
      await expect(appNode.getByLabel(/GC pause p99/)).toBeVisible();
      await expectNoDocumentOverflow(page);
      await captureLayoutThemes(page, PROOF_DIR, `connections-tree-monitoring-${viewport.name}`);
    });

    test("table separates inventory status and hides the monitoring column when nothing on the page is configured", async ({ appPage: page }) => {
      await page.goto("/connections");
      await switchView(page, "Table");
      const webRow = tableRow(page, "web-prod-01");
      await expect(webRow).toBeVisible();
      await expect(page.getByRole("columnheader", { name: "Inventory status" })).toBeVisible();
      await expect(page.getByRole("columnheader", { name: "Monitoring" })).toBeVisible();
      await expect(webRow.getByLabel(/CPU utilization/)).toBeVisible();
      await expect(webRow.getByText("Unknown", { exact: true })).toHaveCount(0);

      const dbRow = tableRow(page, "db-primary-01");
      await expect(dbRow.getByLabel(/CPU utilization.*no data/i)).toBeVisible();
      await expectNoDocumentOverflow(page);
      await captureLayoutThemes(page, PROOF_DIR, `connections-table-monitoring-${viewport.name}`);
      if (viewport.name === "mobile") {
        // The shared table keeps its established horizontal column viewport;
        // capture the monitoring column at the 390px layout too.
        await page.getByRole("columnheader", { name: "Monitoring" }).scrollIntoViewIfNeeded();
        await captureLayoutThemes(page, PROOF_DIR, `connections-table-monitoring-${viewport.name}-metrics`);
      }

      const search = page.getByRole("textbox").first();
      await search.fill("win-rdp-jump");
      const jumpRow = tableRow(page, "win-rdp-jump");
      await expect(jumpRow).toBeVisible();
      await expect(page.getByRole("columnheader", { name: "Monitoring" })).toHaveCount(0);
      await expect(jumpRow.getByText(/Unknown|No data/)).toHaveCount(0);
      await search.clear();
    });

    test("cards use one compact metric region and keep unconfigured cards clean", async ({ appPage: page }) => {
      await page.goto("/connections");
      await switchView(page, "Cards");
      const search = page.getByRole("textbox").first();
      await search.fill("web-prod-01");
      const web = card(page, "web-prod-01");
      await expect(web).toBeVisible();
      await expect(web.getByText("Inventory", { exact: true })).toBeVisible();
      await expect(web.getByLabel(/CPU utilization/)).toBeVisible();
      await expect(web.getByLabel(/Network receive/)).toBeVisible();
      await expect(web.getByText("Unknown", { exact: true })).toHaveCount(0);
      await captureLayoutThemes(page, PROOF_DIR, `connections-cards-configured-${viewport.name}`);

      await search.fill("win-rdp-jump");
      const jump = card(page, "win-rdp-jump");
      await expect(jump).toBeVisible();
      await expect(jump.getByRole("group", { name: /Metrics/i })).toHaveCount(0);
      await expect(jump.getByText(/No data|Unknown/)).toHaveCount(0);
      await expectNoDocumentOverflow(page);
      await captureLayoutThemes(page, PROOF_DIR, `connections-cards-monitoring-${viewport.name}`);
    });

    test("monitoring trigger is keyboard reachable", async ({ appPage: page }) => {
      await page.goto("/connections?view=tree");
      const web = treeRow(page, "web-prod-01");
      const trigger = web.getByRole("group", { name: /Metrics/i });
      await trigger.focus();
      await expect(trigger).toBeFocused();
      await expect(trigger).toHaveAttribute("tabindex", "0");
      await page.keyboard.press("Escape");
    });
  });
}

test("a denied configuration read masks monitoring while inventory stays readable", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto("/connections?view=tree");
  const web = treeRow(page, "web-prod-01");
  await expect(web.getByRole("group", { name: /Metrics/i })).toBeVisible();

  // Simulate a permission revocation observed by the next metadata read. The
  // existing host-labels cache may still hold the previous scope's values; the
  // configured gate must not let them reappear.
  await page.addInitScript(() => {
    const original = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), location.href);
      if (url.pathname === "/api/v1/monitoring/host-selections") {
        return new Response(JSON.stringify({ message: "Access denied" }), {
          status: 403,
          headers: { "content-type": "application/json" },
        });
      }
      return original(input, init);
    };
  });
  await page.reload();
  const deniedWeb = treeRow(page, "web-prod-01");
  await expect(deniedWeb).toBeVisible();
  await expect(deniedWeb.getByRole("group", { name: /Metrics/i })).toHaveCount(0);
  await expect(deniedWeb.getByText(/CPU utilization|Unknown|No data/)).toHaveCount(0);
  await expect(page.getByText("Unknown", { exact: true })).toHaveCount(0);
});

test("a selection change reaches the cached Connections page without reload", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto("/connections?view=tree");
  const web = treeRow(page, "web-prod-01");
  await expect(web.getByLabel(/CPU utilization/)).toBeVisible();

  // SPA route to the existing metric-set owner through the Connections settings
  // menu, toggle the CPU row out of the list, then return by history so the
  // Connections component remounts against its cached queries.
  await page.getByRole("button", { name: /Catalogue view and actions|Вид и действия каталога/i }).click();
  await page.getByRole("menuitem", { name: /Monitoring metric setup|Настройка метрик мониторинга/i }).click();
  await expect(page).toHaveURL(/observability/);
  await page.getByText("Host vitals", { exact: true }).first().click();
  await page.getByRole("link", { name: /^Edit$/i }).click();
  await expect(page.getByRole("heading", { name: /Edit metric set/i })).toBeVisible();
  const itemList = page.getByRole("list", { name: /Metrics in this set/i });
  const cpuItem = itemList.getByRole("listitem").filter({ hasText: "CPU utilization" });
  await cpuItem.getByRole("button", { name: /Move metric down/i }).click();
  const networkItem = itemList.getByRole("listitem").filter({ hasText: "Network receive" });
  await networkItem.getByRole("switch", { name: "Show in list" }).click();
  await expect(networkItem.getByRole("switch", { name: "Show in list" })).not.toBeChecked();

  await page.goBack();
  await page.goBack();
  await page.goBack();
  await expect(page).toHaveURL(/connections/);
  const cachedWeb = treeRow(page, "web-prod-01");
  await expect(cachedWeb.getByLabel(/Available memory/)).toBeVisible();
  await expect(cachedWeb.getByLabel(/CPU utilization/)).toBeVisible();
  await expect(cachedWeb.getByLabel(/Network receive/)).toHaveCount(0);
  const visibleMetricLabels = await cachedWeb.locator("[aria-label]").evaluateAll((nodes) =>
    nodes
      .map((node) => node.getAttribute("aria-label") ?? "")
      .filter((label) => /^(Available memory|CPU utilization|Network receive):/.test(label)),
  );
  expect(visibleMetricLabels).toEqual([
    expect.stringMatching(/^Available memory:/),
    expect.stringMatching(/^CPU utilization:/),
  ]);
});

test("metric selection and order are reachable from Connections and persist through the existing set owner", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 1000 });
  await page.goto("/connections?view=tree");
  await page.getByRole("button", { name: /Catalogue view and actions|Вид и действия каталога/i }).click();
  const setup = page.getByRole("menuitem", { name: /Monitoring metric setup|Настройка метрик мониторинга/i });
  await expect(setup).toBeVisible();
  await page.keyboard.press("Escape");

  await page.goto("/observability/sets/ms-0000-0000-0000-000000000001/edit");
  await expect(page.getByRole("heading", { name: /Edit metric set|Редактировать набор/i })).toBeVisible();
  const itemList = page.getByRole("list", { name: /Metrics in this set/i });
  const firstItem = itemList.getByRole("listitem").filter({ hasText: "CPU utilization" });
  await expect(firstItem).toBeVisible();
  const moveDown = firstItem.getByRole("button", { name: /Move metric down|Переместить метрику ниже/i });
  await moveDown.focus();
  await expect(moveDown).toBeFocused();
  await moveDown.press("Enter");

  // The refetch after the persisted row updates proves the order survived the
  // existing set owner; the exact write payload is pinned by the unit test.
  await expect(itemList.getByRole("listitem").first()).toContainText("Available memory");
  await expect(itemList.getByRole("listitem").first().getByText("0")).toBeVisible();
  await captureLayoutThemes(page, PROOF_DIR, "metric-set-reorder");
});
