import { expect, test, type Locator, type Page } from "@playwright/test";
import en from "../../src/shared/i18n/locales/en";
import ru from "../../src/shared/i18n/locales/ru";
import type { components } from "../../src/shared/api/schema.gen";

const actorId = "71000000-0000-4000-8000-000000000001";
const targetId = "72000000-0000-4000-8000-000000000001";
const actorName = "Synthetic audit operator";
const targetName = "Synthetic SSH baseline";
const actions = [
  "playbook.project.created",
  "admin.backup.exported",
  "inventory.sites.notes.consolidated",
  "future.widget.something",
];

type AuditEvent = components["schemas"]["AuditEventResponse"];

const events: AuditEvent[] = actions.map((action, index) => ({
  id: `73000000-0000-4000-8000-00000000000${index + 1}`,
  created_at: new Date(Date.now() - index * 60_000).toISOString(),
  event_type: action,
  actor_id: actorId,
  actor_kind: "user",
  actor: { id: actorId, kind: "user", label: actorName },
  target_id: targetId,
  target_type: "connection_config:record",
  target: { id: targetId, kind: "connection_config:record", label: targetName },
  context: { outcome: "succeeded", display: { actor: actorName, target: targetName } },
  metadata: {},
}));

async function installFixture(page: Page, language: "en" | "ru") {
  await page.addInitScript(({ language, events, actorId, targetId, actorName, targetName, actions }) => {
    Object.defineProperty(navigator, "language", { value: language });
    Object.defineProperty(navigator, "languages", { value: [language] });
    const fixture = { denied: false, calls: [] as string[] };
    Object.assign(window, { auditFixture: fixture });
    const original = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const url = new URL(input instanceof Request ? input.url : String(input), location.href);
      if (!url.pathname.startsWith("/api/v1/audit/")) return original(input, init);
      fixture.calls.push(url.pathname + url.search);
      if (url.pathname !== "/api/v1/audit/events" && fixture.denied) {
        return Response.json({ code: "FORBIDDEN", error: "Forbidden" }, { status: 403 });
      }
      const query = url.searchParams;
      const search = (query.get("search") ?? "").toLowerCase();
      if (url.pathname === "/api/v1/audit/actors") {
        return Response.json({ items: actorName.toLowerCase().includes(search)
          ? [{ id: actorId, label: actorName, secondary: "user" }] : [] });
      }
      if (url.pathname === "/api/v1/audit/targets") {
        return Response.json({ items: targetName.toLowerCase().includes(search)
          ? [{ id: targetId, target_type: "connection_config:record", kind: "connection_config:record", label: targetName, secondary: null }] : [] });
      }
      if (url.pathname === "/api/v1/audit/event-types") return Response.json({ items: actions });
      if (url.pathname === "/api/v1/audit/events") {
        let items = events;
        for (const key of ["actor_id", "event_type", "target_type", "target_id"] as const) {
          const values = query.get(key)?.split(",");
          if (values) items = items.filter(event => values.includes(event[key] ?? ""));
        }
        const offset = Number(query.get("offset") ?? 0);
        const limit = Number(query.get("limit") ?? 25);
        return Response.json({ items: items.slice(offset, offset + limit), total: items.length, limit, offset });
      }
      return original(input, init);
    };
  }, { language, events, actorId, targetId, actorName, targetName, actions });
}

function funnel(page: Page, column: string) {
  return page.locator(`[data-column-filter-table-id="audit.log"][data-column-filter-trigger][data-column-filter-key="${column}"]`);
}

function menu(page: Page, column: string) {
  return page.locator(`[data-column-filter-table-id="audit.log"][data-column-filter-content][data-column-filter-key="${column}"]`);
}

async function expectWithinViewport(page: Page, element: Locator) {
  await expect(element).toBeVisible();
  const box = await element.boundingBox();
  expect(box).not.toBeNull();
  const viewport = page.viewportSize()!;
  expect(box!.x).toBeGreaterThanOrEqual(-1);
  expect(box!.y).toBeGreaterThanOrEqual(-1);
  expect(box!.x + box!.width).toBeLessThanOrEqual(viewport.width + 1);
  expect(box!.y + box!.height).toBeLessThanOrEqual(viewport.height + 1);
}

async function lastFeedQuery(page: Page) {
  return page.evaluate(() => {
    const fixture = (window as unknown as { auditFixture: { calls: string[] } }).auditFixture;
    return fixture.calls.filter(path => path.startsWith("/api/v1/audit/events?")).at(-1) ?? "";
  });
}

for (const variant of [
  { width: 1440, height: 1000, language: "en", theme: "light" },
  { width: 1440, height: 1000, language: "en", theme: "dark" },
  { width: 390, height: 844, language: "ru", theme: "light" },
  { width: 390, height: 844, language: "ru", theme: "dark" },
] as const) {
  test(`audit column filters ${variant.language} ${variant.width} ${variant.theme}`, async ({ page }, info) => {
    const strings = variant.language === "ru" ? ru : en;
    await page.setViewportSize({ width: variant.width, height: variant.height });
    await page.emulateMedia({ colorScheme: variant.theme });
    await installFixture(page, variant.language);
    await page.goto("/audit-logs");
    await expect(page.getByRole("heading", { level: 1, name: strings.auditLog.title })).toBeVisible();
    await expect(page.locator("html")).toHaveClass(new RegExp(`\\b${variant.theme}\\b`));
    await expect(page.getByRole("row").filter({ hasText: actorName })).toHaveCount(events.length);
    await page.screenshot({ path: info.outputPath("audit-overview.png"), animations: "disabled" });

    const actorTrigger = funnel(page, "actor");
    await actorTrigger.click();
    const actorMenu = menu(page, "actor");
    await expectWithinViewport(page, actorMenu);
    const actorSearch = actorMenu.getByRole("combobox");
    await expect(actorSearch).toBeFocused();
    await actorSearch.fill("audit operator");
    await expect(actorMenu.getByRole("option", { name: new RegExp(actorName) })).toBeVisible();
    await page.screenshot({ path: info.outputPath("audit-initiator.png"), animations: "disabled" });
    await actorSearch.press("ArrowDown");
    await actorSearch.press("Enter");
    await expect(actorMenu).toHaveCount(0);
    await expect(actorTrigger).toBeFocused();
    await expect.poll(() => lastFeedQuery(page)).toContain(`actor_id=${actorId}`);
    await expect(actorTrigger).toHaveAttribute("data-column-filter-selected-count", "1");
    await page.getByRole("button", { name: strings.auditLog.clearFilters, exact: true }).click();
    await expect(actorTrigger).toHaveAttribute("data-column-filter-selected-count", "0");

    await funnel(page, "target").click();
    const targetMenu = menu(page, "target");
    await expectWithinViewport(page, targetMenu);
    await targetMenu.getByPlaceholder(strings.auditLog.targetSearchPlaceholder).fill("SSH baseline");
    const target = targetMenu.getByRole("option", { name: new RegExp(targetName) });
    await expect(target).toBeVisible();
    await page.screenshot({ path: info.outputPath("audit-target.png"), animations: "disabled" });
    await target.click();
    await expect.poll(() => lastFeedQuery(page)).toContain(`target_id=${targetId}`);
    await page.keyboard.press("Escape");
    await expect(targetMenu).toHaveCount(0);
    await page.getByRole("button", { name: strings.auditLog.clearFilters, exact: true }).click();

    await funnel(page, "action").click();
    const actionMenu = menu(page, "action");
    await expectWithinViewport(page, actionMenu);
    await expect(actionMenu.getByRole("option", { name: strings.auditLog.events.playbook_project_created.action, exact: true })).toBeVisible();
    await expect(actionMenu.getByRole("option", { name: strings.auditLog.events.admin_backup_exported.action, exact: true })).toBeVisible();
    await expect(actionMenu.getByRole("option", { name: strings.auditLog.events.inventory_sites_notes_consolidated.action, exact: true })).toBeVisible();
    await page.screenshot({ path: info.outputPath("audit-actions.png"), animations: "disabled" });
    await actionMenu.getByRole("combobox").fill("future.widget");
    await expect(actionMenu.getByRole("option")).toHaveCount(1);
    await expect(actionMenu.getByRole("option")).toContainText("future.widget.something");
    await actionMenu.getByRole("option").click();
    await expect.poll(() => lastFeedQuery(page)).toContain("event_type=future.widget.something");
    await page.keyboard.press("Escape");
    await expect(actionMenu).toHaveCount(0);
    await expect(funnel(page, "action")).toBeFocused();
    await page.getByRole("button", { name: strings.auditLog.clearFilters, exact: true }).click();

    await funnel(page, "timestamp").click();
    const timeMenu = menu(page, "timestamp");
    await expectWithinViewport(page, timeMenu);
    await timeMenu.getByRole("button", { name: strings.auditLog.presets.last24h, exact: true }).click();
    await expect.poll(() => lastFeedQuery(page)).toContain("created_from=");
    await page.screenshot({ path: info.outputPath("audit-time.png"), animations: "disabled" });
    await page.keyboard.press("Escape");
    await page.getByRole("button", { name: strings.auditLog.clearFilters, exact: true }).click();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth + 1)).toBe(true);
  });
}

test("audit catalogs mask cached options after denied reads", async ({ page }, info) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await page.emulateMedia({ colorScheme: "dark" });
  await page.clock.install();
  await installFixture(page, "ru");
  await page.goto("/audit-logs");
  for (const column of ["actor", "target", "action"]) {
    await funnel(page, column).click();
    await expect(menu(page, column).getByRole("option").first()).toBeVisible();
    await page.keyboard.press("Escape");
  }
  await page.evaluate(() => {
    (window as unknown as { auditFixture: { denied: boolean } }).auditFixture.denied = true;
  });
  // The app's query cache stays fresh for 30 seconds. Advance its clock so the
  // next mount actually requests the denied catalog rather than reusing it.
  await page.clock.fastForward(30_001);
  for (const column of ["actor", "target", "action"]) {
    await funnel(page, column).click();
    const catalog = menu(page, column);
    await expect(catalog.getByRole("alert")).toHaveText(ru.auditLog.lookupUnavailable);
    await expect(catalog.getByRole("option")).toHaveCount(0);
    await expectWithinViewport(page, catalog);
    await page.screenshot({ path: info.outputPath(`audit-${column}-denied.png`), animations: "disabled" });
    if (column === "action") {
      await page.evaluate(() => {
        (window as unknown as { auditFixture: { denied: boolean } }).auditFixture.denied = false;
      });
      await catalog.getByRole("button", { name: ru.retry, exact: true }).click();
      await expect(catalog.getByRole("option").first()).toBeVisible();
      await expect(catalog.getByRole("alert")).toHaveCount(0);
    }
    await page.keyboard.press("Escape");
  }
});
