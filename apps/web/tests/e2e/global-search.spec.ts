import { mkdir } from "node:fs/promises";

import type { Locator, Page } from "@playwright/test";

import { expect, test } from "./fixtures";

/**
 * The portal's single GlobalSearch dialog, against the demo build.
 *
 * Every assertion below is a rendered observation: the URL contract, the
 * outgoing request, the visible grouped results and the destination each row
 * resolves to. The fixtures are the contract-shaped synthetic rows in
 * `src/demo/handlers.ts` (`GET /api/v1/search`), never a second mock layer.
 */

const TRIGGER = "Search portal";
const DIALOG = "Search portal";

/** Page-level probe for the dialog's own network boundary and DOM history. */
type SearchProbeWindow = Window & {
  __searchRequests?: string[];
  __failSearch?: boolean;
  __rewriteSearch?: boolean;
  __staleSeen?: boolean;
};

const PROBE_SOURCE = () => {
  const scoped = window as unknown as SearchProbeWindow;
  scoped.__searchRequests = [];
  scoped.__staleSeen = false;
  const original = window.fetch.bind(window);
  window.fetch = (input: RequestInfo | URL, init?: RequestInit) => {
    const url = input instanceof Request ? input.url : new URL(String(input), window.location.href).href;
    if (!url.includes("/api/v1/search")) return original(input, init);
    scoped.__searchRequests?.push(url);
    if (scoped.__failSearch) {
      return Promise.resolve(
        new Response(JSON.stringify({ code: "INJECTED", message: "injected failure" }), {
          status: 500,
          headers: { "content-type": "application/json" },
        }),
      );
    }
    if (scoped.__rewriteSearch) {
      return Promise.resolve(
        new Response(JSON.stringify({
          categories: [{
            category: "inventory",
            status: "ok",
            total: 1,
            items: [{
              category: "inventory",
              identity: {
                kind: "inventory",
                object: { object_type: "dcim.unknownthing", object_id: "unknown-1", label: "Unknown object" },
                path: [],
                connection_target_id: null,
              },
              destination: { kind: "inventory_resource", entity: "dcim.unknownthing" },
              matches: [{ field: "name", label_key: "", label: null, value: "Unknown object", match_kind: "substring", source: "builtin" }],
            }],
          }],
          limit: 50,
          offset: 0,
        }), { status: 200, headers: { "content-type": "application/json" } }),
      );
    }
    return original(input, init);
  };
};

/** Record every DOM insert that shows the stale fixture row. */
const WATCH_STALE_SOURCE = () => {
  const scoped = window as unknown as SearchProbeWindow;
  const observer = new MutationObserver(() => {
    if (document.body.innerText.includes("Stale result")) scoped.__staleSeen = true;
  });
  observer.observe(document.body, { childList: true, subtree: true, characterData: true });
};

async function installProbe(page: Page, path = "/connections"): Promise<void> {
  await page.addInitScript(PROBE_SOURCE);
  await page.goto(path);
}

async function gotoApp(page: Page, path: string): Promise<void> {
  await page.goto(path);
  await expect(page.getByRole("button", { name: TRIGGER })).toHaveCount(1);
}

async function openSearch(page: Page): Promise<{ dialog: Locator; input: Locator }> {
  await page.getByRole("button", { name: TRIGGER }).click();
  const dialog = page.getByRole("dialog", { name: DIALOG });
  await expect(dialog).toBeVisible();
  const input = dialog.getByRole("combobox", { name: TRIGGER });
  await expect(input).toBeFocused();
  return { dialog, input };
}

async function typeQuery(input: Locator, query: string): Promise<void> {
  await input.fill(query);
  await expect(input).toHaveValue(query);
}

async function searchRequests(page: Page): Promise<URL[]> {
  const raw = await page.evaluate(() => (window as unknown as SearchProbeWindow).__searchRequests ?? []);
  return raw.map((url) => new URL(url));
}

async function lastRequest(page: Page): Promise<URL | null> {
  const urls = await searchRequests(page);
  return urls.at(-1) ?? null;
}

function paramsOf(url: URL): Record<string, string | null> {
  return {
    categories: url.searchParams.get("categories"),
    limit: url.searchParams.get("limit"),
    offset: url.searchParams.get("offset"),
    q: url.searchParams.get("q"),
    types: url.searchParams.get("types"),
  };
}

async function capture(page: Page, name: string): Promise<void> {
  // QA captures belong to the test's own Playwright output directory, which the
  // run cleans and the repository ignores.
  const directory = test.info().outputPath("screenshots");
  await mkdir(directory, { recursive: true });
  for (const theme of ["light", "dark"] as const) {
    await page.evaluate((value) => {
      document.documentElement.classList.remove("light", "dark");
      document.documentElement.classList.add(value);
    }, theme);
    await page.screenshot({ path: `${directory}/${name}-${theme}.png`, animations: "disabled" });
  }
  await page.evaluate(() => {
    document.documentElement.classList.remove("dark");
    document.documentElement.classList.add("light");
  });
}

function urlParams(page: Page): URLSearchParams {
  return new URL(page.url()).searchParams;
}

test.describe("global search surface", () => {
  test("every page renders exactly one trigger, one dialog and one input", async ({ appPage: page }) => {
    for (const path of ["/inventory/resources", "/connections"]) {
      await gotoApp(page, path);
      await expect(page.getByRole("button", { name: TRIGGER })).toHaveCount(1);
      const { dialog, input } = await openSearch(page);
      await expect(page.getByRole("dialog")).toHaveCount(1);
      // One search combobox; the object-type and filter-field selects are separate.
      await expect(dialog.getByRole("combobox", { name: TRIGGER })).toHaveCount(1);
      await expect(input).toHaveCount(1);
      await page.keyboard.press("Escape");
      await expect(dialog).toBeHidden();
      await expect(page.getByRole("dialog")).toHaveCount(0);
    }
  });

  test("the legacy inventory-only dialog and its URL shape are gone", async ({ appPage: page }) => {
    await gotoApp(page, "/connections?inventorySearchOpen=1&inventorySearchType=device&inventorySearch=router");
    await expect(page.getByRole("dialog")).toHaveCount(0);
    await expect(page.getByText("Search inventory", { exact: true })).toHaveCount(0);
    await expect(page.getByRole("combobox", { name: "Search inventory" })).toHaveCount(0);
    // An unknown legacy type key is not echoed back into the single dialog:
    await openSearch(page);
    await expect(page.getByRole("dialog")).toHaveCount(1);
    await expect(page.getByRole("dialog").getByRole("combobox", { name: "Object type" })).toHaveValue("");
  });

  test("requests the canonical endpoint contract, with types only for one selected inventory type", async ({ appPage: page }) => {
    await installProbe(page);
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "web");

    await expect.poll(async () => (await lastRequest(page))?.searchParams.get("q") ?? null, { timeout: 10_000 }).toBe("web");
    const first = await lastRequest(page);
    expect(first).not.toBeNull();
    expect(paramsOf(first!)).toEqual({
      categories: "inventory,access,integrations,automation,monitoring",
      limit: "50",
      offset: "0",
      q: "web",
      types: null,
    });

    const typeSelect = dialog.getByRole("combobox", { name: "Object type" });
    await typeSelect.selectOption("dcim.device");
    await expect.poll(async () => (await lastRequest(page))?.searchParams.get("types") ?? null, { timeout: 10_000 }).toBe("dcim.device");
    const typed = await lastRequest(page);
    expect(typed!.searchParams.get("q")).toBe("web");
    expect(typed!.searchParams.get("types")).toMatch(/^[a-z_]+\.[a-z_]+$/);

    await typeSelect.selectOption("");
    await expect.poll(async () => (await lastRequest(page))?.searchParams.has("types") ?? true, { timeout: 10_000 }).toBe(false);
    expect((await lastRequest(page))!.searchParams.get("q")).toBe("web");
  });

  test("renders groups in server order and does not re-filter rows locally", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "e");

    const headings = dialog.locator("[cmdk-group-heading]");
    await expect(headings.filter({ hasText: "Monitoring" })).toHaveCount(1);
    const visible = await headings.allTextContents();
    const core = visible.filter((text) =>
      ["Inventory", "Access", "Integrations", "Automation", "Monitoring"].includes(text.trim()),
    ).map((text) => text.trim());
    expect(core).toEqual(["Inventory", "Access", "Integrations", "Automation", "Monitoring"]);

    const access = dialog.locator("[cmdk-group-heading]", { hasText: "Access" }).locator("xpath=..");
    const accessLinks = await access.getByRole("link").allTextContents();
    expect(accessLinks).toEqual(["Ada Lovelace", "Network Operators", "Net Admin", "Allow NOC inventory read"]);

    // `shouldFilter={false}`: cmdk's own fuzzy pass would drop this row because
    // the query is not a subsequence of the item's stable value.
    await typeQuery(input, "Ada Lovelace");
    await expect(dialog.getByRole("link", { name: "Ada Lovelace", exact: true })).toBeVisible();
    await capture(page, "global-search-access");
  });

  test("an inventory hit links to the resource detail with a return target", async ({ appPage: page }) => {
    await gotoApp(page, "/inventory/resources");
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "edge-router-01");

    const link = dialog.getByRole("link", { name: "edge-router-01", exact: true });
    await expect(link).toBeVisible();
    await expect(dialog.getByText("Amsterdam Edge")).toBeVisible();
    await expect(dialog.getByText("Name: edge-router-01")).toBeVisible();

    const href = await link.getAttribute("href");
    expect(href).not.toBeNull();
    const resolved = new URL(href!, "http://127.0.0.1");
    expect(resolved.pathname).toBe("/inventory/resources/Devices/00000000-0000-4000-8001-000000000005");
    const returnTo = resolved.searchParams.get("return");
    expect(returnTo).toBe(new URL(page.url()).pathname + new URL(page.url()).search);
    await capture(page, "global-search-inventory");

    await link.click();
    await expect(page).toHaveURL(/\/inventory\/resources\/Devices\/00000000-0000-4000-8001-000000000005\?return=/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("heading").first()).toBeVisible();
  });

  const listCases = [
    { query: "Ada", label: "Ada Lovelace", path: "/access-control", params: { tab: "directory", section: "users", search: "Ada Lovelace" }, input: /Search users/i, shot: "global-search-access" },
    { query: "Allow", label: "Allow NOC inventory read", path: "/access-control", params: { tab: "access", search: "Allow NOC inventory read" }, input: /Search rules/i, shot: "global-search-policy" },
    { query: "Deploy", label: "Deploy notifier", path: "/administration/webhooks", params: { search: "Deploy notifier" }, input: /Search webhooks/i, shot: "global-search-integrations" },
    { query: "SSH", label: "SSH automation key", path: "/automation/secrets", params: { search: "SSH automation key" }, input: /Search by key or description/i, shot: "global-search-automation" },
  ] as const;

  for (const testCase of listCases) {
    test(`the ${testCase.label} hit seeds the canonical list search`, async ({ appPage: page }) => {
      await gotoApp(page, "/connections");
      const { dialog, input } = await openSearch(page);
      await typeQuery(input, testCase.query);
      const link = dialog.getByRole("link", { name: testCase.label, exact: true });
      await expect(link).toBeVisible();
      await capture(page, testCase.shot);
      await link.click();

      await expect(page).toHaveURL(new RegExp(`${testCase.path.replaceAll("/", "\\/")}\\?`));
      const params = urlParams(page);
      expect(params.get("tab")).toBe("tab" in testCase.params ? testCase.params.tab : null);
      expect(params.get("section")).toBe("section" in testCase.params ? testCase.params.section : null);
      expect(params.get("search")).toBe(testCase.params.search);
      expect(params.get("globalSearch")).toBeNull();
      await expect(page.getByTestId("page-not-found")).toHaveCount(0);
      await expect(page.getByRole("textbox", { name: testCase.input }).first()).toHaveValue(testCase.params.search);
    });
  }

  test("the automation project hit opens its project files route", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Edge");
    await dialog.getByRole("link", { name: "Edge rollout", exact: true }).click();
    await expect(page).toHaveURL(/\/playbooks\/projects\/demo-project-edge\/files$/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("heading").first()).toBeVisible();
  });

  test("the monitoring profile hit opens its profile route", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Juniper");
    await capture(page, "global-search-monitoring");
    await dialog.getByRole("link", { name: "Juniper health", exact: true }).click();
    await expect(page).toHaveURL(/\/observability\/profiles\/demo-profile-juniper$/);
    await expect(page.getByTestId("page-not-found")).toHaveCount(0);
    await expect(page.getByRole("heading").first()).toBeVisible();
  });

  test("a setting hit opens its catalog section and reveals the row", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Page size");
    const link = dialog.getByRole("link", { name: "Table page size", exact: true });
    await expect(link).toBeVisible();
    await link.click();

    await expect(page).toHaveURL(/\/user\/settings\?/);
    const params = urlParams(page);
    expect(params.get("section")).toBe("data");
    expect(params.get("setting")).toBe("table.page_size");
    const title = page.getByText("Table page size", { exact: true });
    await expect(title).toBeVisible();
    const focusedInsideRow = await title.evaluate((node) => {
      const active = document.activeElement;
      if (!active || active === document.body) return false;
      let candidate: HTMLElement | null = node.parentElement;
      while (candidate && candidate !== document.body) {
        if (candidate.contains(active)) return true;
        candidate = candidate.parentElement;
      }
      return false;
    });
    expect(focusedInsideRow, "?setting= must focus the named setting row").toBe(true);
  });

  test("Ctrl+K opens, Escape closes and returns focus to the previous element", async ({ appPage: page }) => {
    const anchor = page.getByRole("button", { name: /^web-prod-01/ }).first();
    await anchor.focus();
    await expect(anchor).toBeFocused();
    await page.keyboard.press("Control+k");
    const dialog = page.getByRole("dialog", { name: DIALOG });
    await expect(dialog).toBeVisible();
    await expect(dialog.getByRole("combobox", { name: TRIGGER })).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    await expect(anchor).toBeFocused();
  });

  test("arrows and Enter select the highlighted result", async ({ appPage: page }) => {
    await page.keyboard.press("Control+k");
    const dialog = page.getByRole("dialog", { name: DIALOG });
    const input = dialog.getByRole("combobox", { name: TRIGGER });
    await expect(input).toBeFocused();
    await typeQuery(input, "Deploy notifier");
    const results = dialog.getByRole("listbox").getByRole("option");
    await expect(results).toHaveCount(1);
    await expect(results.first()).toContainText("Deploy notifier");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("Enter");
    await expect(page).toHaveURL(/\/administration\/webhooks\?search=Deploy\+notifier$/);
  });

  test("Clear empties the query and drops the dialog filter keys", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Ada");
    await dialog.getByRole("button", { name: "Clear" }).click();
    await expect(input).toHaveValue("");
    const params = urlParams(page);
    for (const key of ["globalSearch", "globalSearchType", "globalSearchField", "globalSearchOperator", "globalSearchValue", "globalSearchOffset"]) {
      expect(params.get(key), `${key} must be removed by Clear`).toBeNull();
    }
    // The dialog itself stays open: closing is Escape/the close button, not Clear.
    expect(params.get("globalSearchOpen")).toBe("1");
    await expect(dialog).toBeVisible();
  });

  test("browser back restores the open dialog with its query", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Ada");
    await expect(dialog.getByRole("link", { name: "Ada Lovelace", exact: true })).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
    expect(urlParams(page).get("globalSearch")).toBeNull();

    await page.goBack();
    const restored = page.getByRole("dialog", { name: DIALOG });
    await expect(restored).toBeVisible();
    await expect(restored.getByRole("combobox", { name: TRIGGER })).toHaveValue("Ada");
    await expect(restored.getByRole("link", { name: "Ada Lovelace", exact: true })).toBeVisible();
  });

  test("a superseded slow response never replaces the current query", async ({ appPage: page }) => {
    await installProbe(page);
    await page.evaluate(WATCH_STALE_SOURCE);
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "slow");
    await expect(dialog.getByRole("status")).toHaveText(/Searching/);
    // The debounce fired: the request for `slow` is on the wire (900 ms fixture).
    await expect.poll(async () => (await lastRequest(page))?.searchParams.get("q") ?? null, { timeout: 10_000 }).toBe("slow");

    await typeQuery(input, "Ada");
    await expect(dialog.getByRole("link", { name: "Ada Lovelace", exact: true })).toBeVisible();
    // Keep watching past the stale fixture's 900 ms resolution window.
    await expect.poll(
      () => page.evaluate(() => (window as unknown as SearchProbeWindow).__staleSeen === true),
      { timeout: 1600, intervals: [200] },
    ).toBe(false);
    await expect(dialog.getByRole("link", { name: "Stale result", exact: true })).toHaveCount(0);
  });

  test("partial availability, per-category unavailable and successful empty stay distinct", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "unavailable");
    await expect(dialog.getByText("Some categories could not be searched.")).toBeVisible();
    const integrations = dialog.locator("[cmdk-group-heading]", { hasText: "Integrations" }).locator("xpath=..");
    await expect(integrations.getByText("This category is temporarily unavailable.")).toBeVisible();
    await expect(dialog.getByText("No results.", { exact: true })).toHaveCount(0);
    await capture(page, "global-search-partial");

    await typeQuery(input, "zzzz-no-hit");
    await expect(dialog.getByText("No results.", { exact: true })).toBeVisible();
    await expect(dialog.getByText("Some categories could not be searched.")).toHaveCount(0);
    await expect(dialog.locator("[cmdk-group-heading]")).toHaveCount(0);
  });

  test("a denied category is absent instead of empty", async ({ appPage: page }) => {
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "denied");
    await expect.poll(() => dialog.locator("[cmdk-group-heading]").count(), { timeout: 10_000 }).toBe(0);
    await expect(dialog.getByText("Access", { exact: true })).toHaveCount(0);
    await expect(dialog.getByText("No results.", { exact: true })).toBeVisible();
    await capture(page, "global-search-denied");
  });

  test("a failed request renders the error state, not an empty result, and retry recovers", async ({ appPage: page }) => {
    await installProbe(page);
    await page.evaluate(() => { (window as unknown as SearchProbeWindow).__failSearch = true; });
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "Ada");
    const alert = dialog.getByRole("alert");
    await expect(alert).toContainText("Search failed.");
    await expect(dialog.getByText("No results.", { exact: true })).toHaveCount(0);
    await expect(alert.getByText("Some categories could not be searched.")).toHaveCount(0);

    await page.evaluate(() => { (window as unknown as SearchProbeWindow).__failSearch = false; });
    await alert.getByRole("button", { name: "Retry" }).click();
    await expect(dialog.getByRole("link", { name: "Ada Lovelace", exact: true })).toBeVisible();
    await expect(dialog.getByRole("alert")).toHaveCount(0);
  });

  test("a result with no canonical destination renders an unavailable row", async ({ appPage: page }) => {
    await installProbe(page);
    await page.evaluate(() => { (window as unknown as SearchProbeWindow).__rewriteSearch = true; });
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "unknown");
    await expect(dialog.getByText("Unknown object", { exact: true })).toBeVisible();
    await expect(dialog.getByText("No canonical destination for this result.")).toBeVisible();
    await expect(dialog.getByRole("link", { name: "Unknown object", exact: true })).toHaveCount(0);
  });

  test("the narrow dialog fits the viewport and scrolls its list", async ({ appPage: page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await gotoApp(page, "/connections");
    const { dialog, input } = await openSearch(page);
    await typeQuery(input, "e");
    const listbox = dialog.getByRole("listbox");
    await expect(listbox).toBeVisible();
    await expect(dialog.locator("[cmdk-group-heading]").first()).toBeVisible();

    const geometry = await dialog.evaluate((element) => {
      const box = element.getBoundingClientRect();
      return {
        left: box.left,
        right: box.right,
        width: box.width,
        viewport: innerWidth,
        documentWidth: document.documentElement.clientWidth,
        documentScroll: document.documentElement.scrollWidth,
      };
    });
    expect(geometry.left).toBeGreaterThanOrEqual(0);
    expect(geometry.right).toBeLessThanOrEqual(geometry.viewport + 1);
    expect(geometry.documentScroll).toBeLessThanOrEqual(geometry.documentWidth + 1);

    const inputBox = await input.boundingBox();
    expect(inputBox).not.toBeNull();
    expect(inputBox!.x).toBeGreaterThanOrEqual(geometry.left);
    expect(inputBox!.x + inputBox!.width).toBeLessThanOrEqual(geometry.right + 1);

    const scroll = await listbox.evaluate((element) => ({
      client: element.clientHeight,
      total: element.scrollHeight,
      overflowY: getComputedStyle(element).overflowY,
    }));
    expect(scroll.total).toBeGreaterThan(scroll.client);
    expect(["auto", "scroll"]).toContain(scroll.overflowY);
    await listbox.evaluate((element) => { element.scrollTop = element.scrollHeight; });
    expect(await listbox.evaluate((element) => element.scrollTop)).toBeGreaterThan(0);

    await capture(page, "global-search-narrow-390");
  });
});
