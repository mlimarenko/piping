import type { Page } from "@playwright/test";

import { captureLayoutThemes, expect, test } from "./fixtures";

/**
 * Read-only endpoint resolution from the selected topology node.
 *
 * The graph keeps its aggregate node and the flow drilldown; the explicit
 * preview action renders the existing resolver-backed member list. The spec
 * checks two different authorized selectors, the requested/applied address
 * mode, the absence of flow ports, a late response for a previous selector,
 * a denied response and an empty builtin endpoint.
 */

const DATABASE = "db-primary-01";
const RANGE = "198.51.100.0/24";
const WEB_GROUP = "Web fleet";
const INTERNET = "Internet / any IP";
const DB_ID = "00000000-0000-4000-8001-000000000002";
const RANGE_ID = "ip-range-demo-0000-0000-000000000001";

async function selectNode(page: Page, label: string, identity: string) {
  const search = page.getByRole("textbox", { name: "Find node…" });
  await search.fill(label);
  const result = page.getByRole("button", { name: `${label} · ${identity}`, exact: true });
  await result.focus();
  await page.keyboard.press("Enter");
  const centre = page.getByRole("button", { name: `Highlight connections for ${label}` });
  await expect(centre).toHaveAttribute("aria-pressed", "true");
  await expect(centre).toBeFocused();
  return centre;
}

async function openPreview(page: Page, label: string) {
  const button = page.getByRole("button", { name: `Preview members of ${label}` });
  await button.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog", { name: label });
  await expect(dialog).toBeVisible();
  return { button, dialog };
}

test("selected node opens the existing read-only resolution for two selectors", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP420_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();
  const centre = await selectNode(page, DATABASE, DB_ID);

  // The flow drilldown keeps its transport intent; the preview must not claim it as a listener port.
  await expect(topology.getByRole("button", { name: /^Inspect / }).first()).toContainText("5432");
  await captureLayoutThemes(page, proof, "topology-preview-action-1440");

  const { button, dialog } = await openPreview(page, DATABASE);
  await expect(dialog.getByText("Device · db-primary-01")).toBeVisible();
  await expect(dialog.getByText("Requested address mode")).toBeVisible();
  await expect(dialog.getByText("Applied address mode")).toBeVisible();
  const members = dialog.getByRole("list", { name: "db-primary-01 member hosts" });
  await expect(members).toContainText("db-primary-01");
  await expect(members).toContainText("192.0.2.21/32 · Default VRF");
  await expect(dialog).not.toContainText("5432");
  await expect(dialog.getByRole("button", { name: /Save|Edit|Disable|Delete/ })).toHaveCount(0);
  await captureLayoutThemes(page, proof, "preview-device-1440");

  await dialog.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(button).toBeFocused();
  await expect(centre).toHaveAttribute("aria-pressed", "true");

  // A second authorized selector with the summary-first resolution shape.
  await selectNode(page, RANGE, RANGE_ID);
  const rangePreview = await openPreview(page, RANGE);
  await expect(rangePreview.dialog.getByText("IP range", { exact: true })).toBeVisible();
  await expect(rangePreview.dialog.getByText("198.51.100.0/24 · Default VRF")).toBeVisible();
  await expect(rangePreview.dialog.getByRole("list", { name: /member hosts/ })).toHaveCount(0);
  await captureLayoutThemes(page, proof, "preview-range-1440");
  await rangePreview.dialog.press("Escape");
  await expect(rangePreview.dialog).toHaveCount(0);
  await expect(rangePreview.button).toBeFocused();
});

test("late, denied and empty resolutions stay inside their own preview", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP420_PROOF_DIR ?? testInfo.outputDir;

  // Client-lane simulation of the resolver's existing responses: a slow answer
  // for one selector and a denial for another. No product authority is faked.
  await page.addInitScript(({ dbId, rangeId }) => {
    const native = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const request = input instanceof Request ? input.clone() : new Request(input, init);
      if (new URL(request.url).pathname.endsWith("/inventory/dataflows/endpoint-resolution")) {
        const body = await request.clone().json().catch(() => ({})) as { object_id?: string };
        if (body.object_id === rangeId) return Response.json({ detail: "forbidden" }, { status: 403 });
        if (body.object_id === dbId) await new Promise(resolve => setTimeout(resolve, 900));
      }
      return native(input, init);
    };
  }, { dbId: DB_ID, rangeId: RANGE_ID });

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();

  await selectNode(page, DATABASE, DB_ID);
  const slow = await openPreview(page, DATABASE);
  await expect(slow.dialog.getByText("Resolving inventory members and addresses…")).toBeVisible();
  await slow.dialog.getByRole("button", { name: "Close" }).click();
  await expect(slow.dialog).toHaveCount(0);

  await selectNode(page, WEB_GROUP, "addrgroup-web-0000-0000-000000000001");
  const group = await openPreview(page, WEB_GROUP);
  await expect(group.dialog.getByRole("list", { name: "Web fleet member hosts" })).toContainText("web-prod-01");
  await page.waitForResponse(response => response.url().endsWith("/endpoint-resolution") && response.status() === 200);
  await expect(group.dialog).not.toContainText("db-primary-01");
  await expect(group.dialog.getByRole("list", { name: "Web fleet member hosts" })).toContainText("web-prod-01");
  await group.dialog.getByRole("button", { name: "Close" }).click();
  await expect(group.dialog).toHaveCount(0);

  await selectNode(page, RANGE, RANGE_ID);
  const denied = await openPreview(page, RANGE);
  await expect(denied.dialog.getByRole("alert")).toContainText("Could not resolve this endpoint");
  await expect(denied.dialog.getByRole("button", { name: "Retry" })).toBeVisible();
  await expect(denied.dialog.getByRole("list", { name: /member hosts/ })).toHaveCount(0);
  await captureLayoutThemes(page, proof, "preview-denied-1440");
  await denied.dialog.getByRole("button", { name: "Close" }).click();
  await expect(denied.dialog).toHaveCount(0);

  await selectNode(page, INTERNET, "internet");
  const empty = await openPreview(page, INTERNET);
  await expect(empty.dialog.getByText("IP wildcard, not an inventory group. No concrete member hosts.")).toBeVisible();
  await captureLayoutThemes(page, proof, "preview-internet-1440");
  await empty.dialog.getByRole("button", { name: "Close" }).click();
  await expect(empty.dialog).toHaveCount(0);
  await expect(empty.button).toBeFocused();
});

test("a reopened same-scope preview rechecks and masks the retained rows", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP420_PROOF_DIR ?? testInfo.outputDir;

  // The first explicit open resolves normally; the second is a current denial.
  // Client-lane simulation only: the server remains the authority.
  await page.addInitScript(({ dbId }) => {
    const native = window.fetch.bind(window);
    let dbCalls = 0;
    window.fetch = async (input, init) => {
      const request = input instanceof Request ? input.clone() : new Request(input, init);
      if (new URL(request.url).pathname.endsWith("/inventory/dataflows/endpoint-resolution")) {
        const body = await request.clone().json().catch(() => ({})) as { object_id?: string };
        if (body.object_id === dbId) {
          dbCalls += 1;
          if (dbCalls > 1) {
            await new Promise(resolve => setTimeout(resolve, 800));
            return Response.json({ detail: "not found" }, { status: 404 });
          }
        }
      }
      return native(input, init);
    };
  }, { dbId: DB_ID });

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  await expect(page.getByRole("region", { name: "Topology", exact: true })).toBeVisible();
  await selectNode(page, DATABASE, DB_ID);

  const first = await openPreview(page, DATABASE);
  await expect(first.dialog.getByRole("list", { name: "db-primary-01 member hosts" })).toContainText("192.0.2.21/32");
  await first.dialog.press("Escape");
  await expect(first.dialog).toHaveCount(0);

  const { button, dialog } = await openPreview(page, DATABASE);
  // The retained 30-second result is not presented as this open's authorization.
  await expect(dialog.getByText("Resolving inventory members and addresses…")).toBeVisible();
  await expect(dialog.getByRole("list", { name: "db-primary-01 member hosts" })).toHaveCount(0);
  await expect(dialog.getByText("192.0.2.21/32 · Default VRF")).toHaveCount(0);
  await expect(dialog.getByRole("alert")).toContainText("Could not resolve this endpoint");
  await expect(dialog.getByRole("list", { name: "db-primary-01 member hosts" })).toHaveCount(0);
  await captureLayoutThemes(page, proof, "preview-reopen-denied-1440");

  await dialog.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(button).toBeFocused();
});

test("narrow 390 keeps the preview readable and returns keyboard focus", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 390, height: 760 });
  const proof = process.env.PIP420_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();
  const centre = await selectNode(page, DATABASE, DB_ID);
  await expect(topology.getByRole("button", { name: /^Preview members of / })).toBeVisible();
  await captureLayoutThemes(page, proof, "topology-preview-action-390");

  const { button, dialog } = await openPreview(page, DATABASE);
  await expect(dialog.getByText("Device · db-primary-01")).toBeVisible();
  await expect(dialog.getByRole("list", { name: "db-primary-01 member hosts" })).toContainText("192.0.2.21/32");
  const overflow = await dialog.evaluate(element => element.scrollWidth - element.clientWidth);
  expect(overflow).toBeLessThanOrEqual(1);
  await captureLayoutThemes(page, proof, "preview-narrow-390");

  await dialog.press("Escape");
  await expect(dialog).toHaveCount(0);
  await expect(button).toBeFocused();
  await expect(centre).toHaveAttribute("aria-pressed", "true");
});
