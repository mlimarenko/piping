import type { Locator, Page } from "@playwright/test";
import type { components } from "../../src/shared/api/schema.gen";
import { captureLayoutThemes, collectConsoleErrors, expect, test } from "./fixtures";

type CablingEndpointItem = components["schemas"]["CablingEndpointItem"];
type CablingTrace = components["schemas"]["CablingTrace"];

/**
 * Cabling workstation rendering of nullable reference names (PIP-368).
 *
 * This spec proves RENDERING only. Both cabling responses are answered by a
 * page-local `window.fetch` wrapper, so no backend read policy runs and nothing
 * here demonstrates real object-policy enforcement or role authorization. The
 * data keeps the three states the workstation must tell apart: a present
 * reference whose name the policy hides, an absent reference, and a readable
 * reference — plus a trace segment whose cable name is hidden.
 */

const SEARCH_PLACEHOLDER = "Search device, endpoint, cable, circuit...";
const RAIL_URL = "/inventory/resources?entity=cabling-workstation";

const ENDPOINTS = {
  items: [
    {
      endpoint: { kind: "power-outlet", id: "outlet-3", label: "pdu-b · outlet 03" },
      parent: { entity: "Devices", id: "pdu-2", label: null },
      location: {
        site: { entity: "Sites", id: "site-1", label: null },
        rack: { entity: "Racks", id: "rack-2", label: "AMS-R2" },
        location: null,
      },
      link_state: "cabled",
      trace_state: "complete",
      cable: { id: "cable-1", label: null, status: null, color: null },
      related_links: [{ entity: "Devices", id: "pdu-2", label: null }],
    },
    {
      endpoint: { kind: "power-outlet", id: "outlet-4", label: "pdu-c · outlet 04" },
      parent: null,
      location: { site: null, rack: null, location: null },
      link_state: "available",
      trace_state: "unsupported",
      cable: null,
      related_links: [],
    },
    {
      endpoint: { kind: "power-outlet", id: "outlet-1", label: "pdu-a · outlet 08" },
      parent: { entity: "Devices", id: "pdu-1", label: "pdu-a" },
      location: {
        site: { entity: "Sites", id: "site-1", label: "Amsterdam Edge" },
        rack: { entity: "Racks", id: "rack-1", label: "AMS-R1" },
        location: null,
      },
      link_state: "available",
      trace_state: "unsupported",
      cable: null,
      related_links: [{ entity: "Devices", id: "pdu-1", label: "pdu-a" }],
    },
  ] satisfies CablingEndpointItem[],
  total: 3,
  limit: 50,
  offset: 0,
};

const TRACES = {
  "outlet-3": {
    start: { kind: "power-outlet", id: "outlet-3", label: "pdu-b · outlet 03" },
    state: "complete",
    summary: { hop_count: 1, cable_count: 1, issue_count: 0 },
    segments: [
      {
        index: 0,
        traversal: "power-chain",
        from: { kind: "power-port", id: "pp-1", label: "pdu-a · port 1" },
        to: { kind: "power-outlet", id: "outlet-3", label: "pdu-b · outlet 03" },
        cable: { id: "cable-1", label: null, status: null, color: null },
        note: null,
      },
    ],
    issues: [],
    related_links: [{ entity: "Devices", id: "pdu-2", label: null }],
    generated_at: "2026-11-17T00:00:00Z",
  },
  "outlet-4": {
    start: { kind: "power-outlet", id: "outlet-4", label: "pdu-c · outlet 04" },
    state: "unsupported",
    summary: { hop_count: 0, cable_count: 0, issue_count: 1 },
    segments: [],
    issues: [
      {
        code: "unsupported-endpoint",
        endpoint: { kind: "power-outlet", id: "outlet-4", label: "pdu-c · outlet 04" },
        message: "Endpoint kind is indexed but not traversable.",
      },
    ],
    related_links: [],
    generated_at: "2026-11-17T00:00:00Z",
  },
} satisfies Record<string, CablingTrace>;

/** Page-local API stub; every other request still reaches the demo backend. */
async function stubCablingResponses(page: Page): Promise<void> {
  await page.addInitScript(
    ({ endpoints, traces }: { endpoints: typeof ENDPOINTS; traces: Record<string, CablingTrace> }) => {
      const original = window.fetch.bind(window);
      window.fetch = async (input, init) => {
        const url = new URL(input instanceof Request ? input.url : String(input), location.href);
        const method = init?.method ?? (input instanceof Request ? input.method : "GET");
        if (method === "GET" && url.pathname === "/api/v1/inventory/cabling/endpoints") {
          return Response.json(endpoints);
        }
        if (method === "GET" && url.pathname === "/api/v1/inventory/cabling/trace") {
          const trace = traces[url.searchParams.get("endpoint_id") ?? ""];
          if (trace) return Response.json(trace);
        }
        return original(input, init);
      };
    },
    { endpoints: ENDPOINTS, traces: TRACES },
  );
}

/** Value cell of one inspector field; `dt` labels are unique inside a scope. */
function inspectorValue(scope: Locator, label: string) {
  return scope.locator("dt", { hasText: label }).locator("xpath=..").locator("dd");
}

test("keeps hidden, absent and readable cabling references apart on desktop", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const getRuntimeErrors = collectConsoleErrors(page);
  await stubCablingResponses(page);
  await page.goto(RAIL_URL);
  await page.getByPlaceholder(SEARCH_PLACEHOLDER).fill("pdu");

  const rows = page.getByRole("listbox", { name: "Endpoint Finder" }).getByRole("option");
  await expect(rows).toHaveCount(3);
  const hiddenRow = rows.filter({ hasText: "pdu-b · outlet 03" });
  const absentRow = rows.filter({ hasText: "pdu-c · outlet 04" });
  const readableRow = rows.filter({ hasText: "pdu-a · outlet 08" });

  // Present reference, hidden name: not "no parent", and the location keeps the
  // slot order while marking only the unreadable site.
  await expect(hiddenRow).toHaveAttribute("aria-selected", "true");
  await expect(hiddenRow.getByText("Name unavailable", { exact: true })).toBeVisible();
  await expect(hiddenRow.getByText("Name unavailable / AMS-R2", { exact: true })).toBeVisible();
  // Absent reference keeps the genuine empty states.
  await expect(absentRow.getByText("No parent", { exact: true })).toBeVisible();
  await expect(absentRow.getByText("No location", { exact: true })).toBeVisible();
  await expect(absentRow.getByText("Name unavailable", { exact: true })).toHaveCount(0);
  // Readable reference renders its own names and no unavailable fallback.
  await expect(readableRow.getByText("pdu-a", { exact: true })).toBeVisible();
  await expect(readableRow.getByText("Amsterdam Edge / AMS-R1", { exact: true })).toBeVisible();
  await expect(readableRow.getByText("Name unavailable", { exact: true })).toHaveCount(0);

  const traceCard = page
    .locator('[data-slot="form-section"]')
    .filter({ has: page.locator('[data-slot="surface-card-title"]', { hasText: "Ordered Trace" }) });
  const segment = traceCard.getByRole("listitem");
  await expect(segment).toHaveCount(1);
  await expect(segment.getByText("Power chain")).toBeVisible();
  await expect(segment.getByText("pdu-a · port 1", { exact: true })).toBeVisible();
  await expect(segment.getByText("Name unavailable", { exact: true })).toBeVisible();

  const inspector = page
    .locator('[data-slot="form-section"]')
    .filter({ has: page.locator('[data-slot="surface-card-title"]', { hasText: "Inspector" }) });
  await expect(inspector).toBeVisible();
  await expect(inspectorValue(inspector, "Parent")).toHaveText("Name unavailable");
  await expect(inspectorValue(inspector, "Cable")).toHaveText("Name unavailable");
  await expect(inspectorValue(inspector, "Location")).toHaveText("Name unavailable / AMS-R2");

  await captureLayoutThemes(page, process.env.PIP368_PROOF_DIR, "cabling-hidden-labels-desktop");

  // At 1440 the inspector sits below the finder/trace row in the shell's own
  // scroll area, so capture it in place after scrolling it into view.
  await inspector.scrollIntoViewIfNeeded();
  await captureLayoutThemes(page, process.env.PIP368_PROOF_DIR, "cabling-hidden-labels-desktop-inspector");
  expect(getRuntimeErrors().filter((line) => line.startsWith("pageerror: "))).toEqual([]);

  // The related action keeps its structural target and a non-empty accessible
  // name, and stays keyboard operable.
  const hiddenRelated = inspector.getByRole("button", { name: "Name unavailable", exact: true });
  await expect(hiddenRelated).toHaveCount(1);
  await hiddenRelated.focus();
  await expect(hiddenRelated).toBeFocused();
  await hiddenRelated.press("Enter");
  await expect(page).toHaveURL(/\/inventory\/resources\/Devices\/pdu-2\/edit$/);
});

test("keeps the narrow inspector usable for a hidden cable reference", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  const getRuntimeErrors = collectConsoleErrors(page);
  await stubCablingResponses(page);
  await page.goto(RAIL_URL);
  await page.getByPlaceholder(SEARCH_PLACEHOLDER).fill("pdu");

  const rows = page.getByRole("listbox", { name: "Endpoint Finder" }).getByRole("option");
  await expect(rows).toHaveCount(3);
  const hiddenRow = rows.filter({ hasText: "pdu-b · outlet 03" });
  await expect(hiddenRow.getByText("Name unavailable", { exact: true })).toBeVisible();
  await expect(hiddenRow.getByText("Name unavailable / AMS-R2", { exact: true })).toBeVisible();
  await captureLayoutThemes(page, process.env.PIP368_PROOF_DIR, "cabling-hidden-labels-phone-finder");

  await hiddenRow.getByText("pdu-b · outlet 03", { exact: true }).click();
  const inspectorCard = page
    .locator('[data-slot="form-section"]')
    .filter({ has: page.locator('[data-slot="surface-card-title"]', { hasText: "Inspector" }) });
  await expect(inspectorCard).toBeHidden();

  const inspectorTrigger = page
    .getByRole("button", { name: "Inspect", exact: true })
    .and(page.locator('[aria-haspopup="dialog"]'));
  await expect(inspectorTrigger).toHaveCount(1);
  await inspectorTrigger.click();

  const sheet = page.getByRole("dialog", { name: "Inspector" });
  await expect(sheet).toBeVisible();
  await expect(sheet).toContainText("pdu-b · outlet 03");
  await expect(inspectorValue(sheet, "Parent")).toHaveText("Name unavailable");
  await expect(inspectorValue(sheet, "Cable")).toHaveText("Name unavailable");
  await expect(inspectorValue(sheet, "Location")).toHaveText("Name unavailable / AMS-R2");
  await expect(sheet.getByRole("button", { name: "Name unavailable", exact: true })).toHaveCount(1);
  await captureLayoutThemes(page, process.env.PIP368_PROOF_DIR, "cabling-hidden-labels-phone-inspector");

  await page.keyboard.press("Escape");
  await expect(sheet).toBeHidden();
  await expect(inspectorTrigger).toBeFocused();
  expect(getRuntimeErrors().filter((line) => line.startsWith("pageerror: "))).toEqual([]);
});
