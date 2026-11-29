import type { Page } from "@playwright/test";
import { expect, test } from "./fixtures";

/**
 * Focused rendered QA for the destination gaps closed after the general
 * GlobalSearch acceptance:
 * - a list-only automation hit seeds the canonical list search and reveals the
 *   matching row;
 * - a service-principal hit opens the read-only settings list, never an editor;
 * - a component-port hit resolves to its read-only identity detail, never the
 *   generic Devices list.
 *
 * The existing 22-case `global-search.spec.ts` stays the general acceptance and
 * is not repeated here.
 */

async function openSearch(page: Page) {
  await page.getByRole("button", { name: "Search portal" }).click();
  const dialog = page.getByRole("dialog", { name: "Search portal" });
  await expect(dialog).toBeVisible();
  return { dialog, input: dialog.getByRole("combobox", { name: "Search portal" }) };
}

test.describe("search destination follow-up", () => {
  test("a target-set hit seeds the canonical list and reveals the record", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/connections");
    const { dialog, input } = await openSearch(page);
    await input.fill("Synthetic demo targets");
    const link = dialog.getByRole("link", { name: "Synthetic demo targets", exact: true });
    await expect(link).toBeVisible();
    await link.click();

    await expect(page).toHaveURL(/\/playbooks\/settings\/target-sets\?search=Synthetic\+demo\+targets/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    const search = page.getByRole("textbox", { name: /Search target sets/i }).first();
    await expect(search).toHaveValue("Synthetic demo targets");
    await expect(page.getByText("Synthetic demo targets", { exact: true }).first()).toBeVisible();
    await expect(page.getByText("Active hosts with an address", { exact: true })).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("destination-target-set-seeded-desktop.png"), fullPage: true, animations: "disabled" });

    await page.setViewportSize({ width: 390, height: 844 });
    await page.reload();
    await expect(search).toHaveValue("Synthetic demo targets");
    await expect(page.getByText("Active hosts with an address", { exact: true })).toHaveCount(0);
    const documentWidth = await page.evaluate(() => [document.documentElement.clientWidth, document.documentElement.scrollWidth]);
    expect(documentWidth[1]!).toBeLessThanOrEqual(documentWidth[0]! + 1);
    await page.screenshot({ path: test.info().outputPath("destination-target-set-seeded-narrow.png"), fullPage: true, animations: "disabled" });
  });

  test("a service-principal hit opens the read-only list with its name seeded", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/connections");
    const { dialog, input } = await openSearch(page);
    await input.fill("Synthetic demo runner");
    const link = dialog.getByRole("link", { name: "Synthetic demo runner", exact: true });
    await expect(link).toBeVisible();
    // READY, not merely "Searching…": the result row is present and the loading
    // status has cleared before the hit is followed.
    await expect(dialog.getByText("Searching…")).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("service-principal-search-ready-desktop.png"), animations: "disabled" });
    await link.click();

    await expect(page).toHaveURL(/\/playbooks\/settings\/service-principals\?search=Synthetic\+demo\+runner/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    const search = page.getByRole("textbox", { name: /Search service principals/i }).first();
    await expect(search).toHaveValue("Synthetic demo runner");
    const main = page.locator("#main-content");
    await expect(main.getByText("Synthetic demo runner", { exact: true }).first()).toBeVisible();
    await expect(main.getByText("Active", { exact: true })).toBeVisible();
    // The seed narrowed the real list: the other demo principals are filtered out.
    await expect(main.getByText("Nightly inventory sync")).toHaveCount(0);
    await expect(main.getByText("1–1 of 1")).toBeVisible();
    // The session is the demo administrator: even here the list exposes no
    // create, edit, revoke, delegation or credential action.
    for (const action of ["create", "edit", "revoke", "delete", "delegate", "rotate", "credential", "secret"]) {
      await expect(main.getByRole("button", { name: new RegExp(action, "i") })).toHaveCount(0);
      await expect(main.getByRole("link", { name: new RegExp(action, "i") })).toHaveCount(0);
    }
    await page.screenshot({ path: test.info().outputPath("service-principal-seeded-tab-desktop.png"), fullPage: true, animations: "disabled" });

    await page.setViewportSize({ width: 390, height: 844 });
    await page.reload();
    await expect(search).toHaveValue("Synthetic demo runner");
    await expect(main.getByText("Synthetic demo runner", { exact: true }).first()).toBeVisible();
    await expect(main.getByText("Nightly inventory sync")).toHaveCount(0);
    await expect(main.getByText("1–1 of 1")).toBeVisible();
    const documentWidth = await page.evaluate(() => [document.documentElement.clientWidth, document.documentElement.scrollWidth]);
    expect(documentWidth[1]!).toBeLessThanOrEqual(documentWidth[0]! + 1);
    await page.screenshot({ path: test.info().outputPath("service-principal-seeded-tab-narrow.png"), fullPage: true, animations: "disabled" });
  });

  test("a component-port hit resolves to its read-only identity detail, not Devices", async ({ page }) => {
    await page.goto("/connections");
    const { dialog, input } = await openSearch(page);
    await input.fill("console");
    const link = dialog.getByRole("link", { name: "Console Port 1", exact: true });
    await expect(link).toBeVisible();
    const href = await link.getAttribute("href");
    expect(href).not.toBeNull();
    const resolved = new URL(href!, "http://127.0.0.1");
    expect(resolved.pathname).toBe(`/inventory/resources/${encodeURIComponent("Console Ports")}/demo-console-port-1`);
    expect(resolved.searchParams.get("return")).not.toBeNull();
    expect(href).not.toContain("entity=Devices");
  });

  test("sync hits open the exact provider, pinned mapping version and pull schedule", async ({ page }) => {
    const PROVIDER_ID = "7f1e1b2a-0000-4000-8000-000000000001";
    const MAPPING_REF = "7f1e1b2a-0000-4000-8000-000000000010:3";
    const SCHEDULE_ID = "7f1e1b2a-0000-4000-8000-000000000020";

    // Provider: the hit's label differs from the current name, so the seeded
    // list filter hides the row. Only the id lookup may open the inspector, and
    // the selected control must be that record.
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/connections");
    let search = await openSearch(page);
    await search.input.fill("Synthetic NetBox");
    const providerLink = search.dialog.getByRole("link", { name: "Synthetic NetBox", exact: true });
    await expect(providerLink).toBeVisible();
    await expect(search.dialog.getByText("Searching…")).toHaveCount(0);
    const providerHref = new URL(await providerLink.getAttribute("href") ?? "", "http://127.0.0.1");
    expect(providerHref.pathname).toBe("/inventory/sync");
    expect(providerHref.searchParams.get("provider")).toBe(PROVIDER_ID);
    expect(providerHref.searchParams.get("search")).toBe("Synthetic NetBox");
    await providerLink.click();

    await expect(page).toHaveURL(new RegExp(`/inventory/sync\\?provider=${PROVIDER_ID}&search=Synthetic\\+NetBox`));
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 3, name: "NetBox production" })).toBeVisible();
    await expect(page.locator(`#sync-provider-field-${PROVIDER_ID}-base_url`)).toHaveValue("https://netbox.demo.invalid");
    // The filtered list replaced the hit's row name; no other provider opened.
    await expect(page.getByRole("heading", { level: 3, name: "Printum NetBox" })).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("destination-sync-provider-desktop.png"), fullPage: true, animations: "disabled" });

    // Mapping: the resolver must carry the hit's canonical MappingRef, not the
    // logical id, and open the existing editor in readonly mode.
    search = await openSearch(page);
    await search.input.fill("Synthetic inventory pull");
    const mappingLink = search.dialog.getByRole("link", { name: "Synthetic inventory pull", exact: true });
    await expect(mappingLink).toBeVisible();
    await mappingLink.click();

    await expect(page).toHaveURL(new RegExp(`/inventory/sync/mappings/${MAPPING_REF}/readonly`));
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("heading", { level: 1, name: "Synthetic inventory pull v3" })).toBeVisible();
    await expect(page.getByText(PROVIDER_ID, { exact: true })).toBeVisible();
    await expect(page.getByText("Local inventory", { exact: true })).toBeVisible();
    await page.screenshot({ path: test.info().outputPath("destination-sync-mapping-desktop.png"), fullPage: true, animations: "disabled" });

    // Pull schedule: own id opens the read-only detail with its timing fields.
    search = await openSearch(page);
    await search.input.fill("Synthetic hourly pull");
    const scheduleLink = search.dialog.getByRole("link", { name: "Synthetic hourly pull", exact: true });
    await expect(scheduleLink).toBeVisible();
    await scheduleLink.click();

    await expect(page).toHaveURL(new RegExp(`/inventory/sync/pull-schedules/${SCHEDULE_ID}`));
    await expect(page.getByRole("heading", { level: 1, name: "Pull schedule" })).toBeVisible();
    await expect(page.getByText(SCHEDULE_ID, { exact: true })).toBeVisible();
    await expect(page.getByText("0 * * * *", { exact: true })).toBeVisible();
    await expect(page.getByText("Europe/Amsterdam", { exact: true })).toBeVisible();
    await expect(page.getByText("Enabled", { exact: true })).toBeVisible();
    // Read-only: no write control on the detail surface.
    await expect(page.getByRole("button", { name: /delete|edit|save|run|create|cancel|disable/i })).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("destination-sync-pull-schedule-desktop.png"), fullPage: true, animations: "disabled" });

    // Narrow viewport keeps the exact provider selection and does not overflow.
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto(`/inventory/sync?provider=${PROVIDER_ID}&search=Synthetic+NetBox`);
    await expect(page.getByRole("heading", { level: 3, name: "NetBox production" })).toBeVisible();
    await expect(page.locator(`#sync-provider-field-${PROVIDER_ID}-base_url`)).toHaveValue("https://netbox.demo.invalid");
    const documentWidth = await page.evaluate(() => [document.documentElement.clientWidth, document.documentElement.scrollWidth]);
    expect(documentWidth[1]!).toBeLessThanOrEqual(documentWidth[0]! + 1);
    await page.screenshot({ path: test.info().outputPath("destination-sync-provider-narrow.png"), fullPage: true, animations: "disabled" });
  });

  test("custom-field catalog hits name their tab and seed that list only", async ({ page }) => {
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.goto("/connections");

    // Definition hit: the definitions tab is selected from the URL and its list
    // shows the seeded row; no editor is opened by the hit.
    let { dialog, input } = await openSearch(page);
    await input.fill("asset_code");
    const definitionLink = dialog.getByRole("link", { name: "asset_code", exact: true });
    await expect(definitionLink).toBeVisible();
    await expect(dialog.getByText("Searching…")).toHaveCount(0);
    await expect(dialog.getByText("Definitions", { exact: true })).toBeVisible();
    await definitionLink.click();

    await expect(page).toHaveURL(/\/inventory\/custom-fields\?tab=definitions&search=asset_code$/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("tab", { name: /definitions/i })).toHaveAttribute("aria-selected", "true");
    const definitionSearch = page.getByPlaceholder(/search fields/i).first();
    await expect(definitionSearch).toHaveValue("asset_code");
    const main = page.locator("#main-content");
    await expect(main.getByText("Asset code", { exact: true }).first()).toBeVisible();
    await expect(main.getByText("asset_code", { exact: true }).first()).toBeVisible();
    // A hit reveals the row; it never opens the record for editing.
    await expect(page.getByTestId("entity-editor-page")).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("custom-field-search-definitions-desktop.png"), fullPage: true, animations: "disabled" });

    // Choice-set hit: the other catalog tab, its own filter, still no editor.
    ({ dialog, input } = await openSearch(page));
    await input.fill("Site locations");
    const choiceSetLink = dialog.getByRole("link", { name: "Site locations", exact: true });
    await expect(choiceSetLink).toBeVisible();
    await expect(dialog.getByText("Choice Sets", { exact: true })).toBeVisible();
    await choiceSetLink.click();

    await expect(page).toHaveURL(/\/inventory\/custom-fields\?tab=choice-sets&search=Site\+locations$/);
    await expect(page.getByRole("tab", { name: /choice sets/i })).toHaveAttribute("aria-selected", "true");
    const choiceSetSearch = page.getByPlaceholder(/search choice sets/i).first();
    await expect(choiceSetSearch).toHaveValue("Site locations");
    await expect(main.getByText("Site locations", { exact: true }).first()).toBeVisible();
    await expect(page.getByTestId("entity-editor-page")).toHaveCount(0);
    await page.screenshot({ path: test.info().outputPath("custom-field-search-choice-sets-desktop.png"), fullPage: true, animations: "disabled" });

    // Narrow: the same tab + seed survive a reload without horizontal overflow.
    await page.setViewportSize({ width: 390, height: 844 });
    await page.reload();
    await expect(page.getByRole("tab", { name: /choice sets/i })).toHaveAttribute("aria-selected", "true");
    await expect(choiceSetSearch).toHaveValue("Site locations");
    await expect(main.getByText("Site locations", { exact: true }).first()).toBeVisible();
    const documentWidth = await page.evaluate(() => [document.documentElement.clientWidth, document.documentElement.scrollWidth]);
    expect(documentWidth[1]!).toBeLessThanOrEqual(documentWidth[0]! + 1);
    await page.screenshot({ path: test.info().outputPath("custom-field-search-choice-sets-narrow.png"), fullPage: true, animations: "disabled" });
  });
});
