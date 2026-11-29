import type { Page } from "@playwright/test";

import { captureLayoutThemes, expect, test } from "./fixtures";

/**
 * Canonical persisted inventory link from a resolved graph endpoint.
 *
 * The link is offered only after the canonical detail read confirms the concrete
 * row; aggregate selectors keep their resolved membership and never link to a
 * first member. The Dataflow URL travels as the validated return context.
 */

const DB = "db-primary-01";
const DB_ID = "00000000-0000-4000-8001-000000000002";
const VM = "app-node-02";
const VM_ID = "00000000-0000-4000-8001-000000000003";

async function selectNode(page: Page, label: string, identity: string) {
  const search = page.getByRole("textbox", { name: "Find node…" });
  await search.fill(label);
  const result = page.getByRole("button", { name: `${label} · ${identity}`, exact: true });
  await result.focus();
  await page.keyboard.press("Enter");
  const centre = page.getByRole("button", { name: `Highlight connections for ${label}` });
  await expect(centre).toHaveAttribute("aria-pressed", "true");
  return centre;
}

async function openPreview(page: Page, label: string) {
  const button = page.getByRole("button", { name: `Preview members of ${label}` });
  await button.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog", { name: label });
  await expect(dialog).toBeVisible();
  return dialog;
}

test("device and VM endpoints open their canonical card and Back restores the Dataflow URL", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP421_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();
  await selectNode(page, DB, DB_ID);
  const dataflowUrl = page.url();
  const dataflowPath = new URL(dataflowUrl).pathname + new URL(dataflowUrl).search + new URL(dataflowUrl).hash;
  expect(dataflowPath).toContain("focus=");

  const dialog = await openPreview(page, DB);
  const link = dialog.getByRole("link", { name: `Open the inventory record for ${DB}` });
  await expect(link).toHaveAttribute("href", new RegExp(`^/inventory/resources/Devices/${DB_ID}\\?return=`));
  await expect(link).toHaveAttribute("href", new RegExp(`return=${encodeURIComponent(dataflowPath)}`));
  await captureLayoutThemes(page, proof, "preview-inventory-link-1440");

  await link.focus();
  await expect(link).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(new RegExp(`^.*/inventory/resources/Devices/${DB_ID}`));
  await expect(page.getByRole("heading", { level: 1, name: DB })).toBeVisible();
  await captureLayoutThemes(page, proof, "inventory-detail-1440");

  const back = page.getByRole("link", { name: "Back" });
  await back.focus();
  await expect(back).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(dataflowUrl);
  await expect(page.getByRole("button", { name: `Highlight connections for ${DB}` })).toHaveAttribute("aria-pressed", "true");

  // The same typed owner maps a VM to the VM entity route.
  await selectNode(page, VM, VM_ID);
  const vmDialog = await openPreview(page, VM);
  await expect(vmDialog.getByRole("link", { name: `Open the inventory record for ${VM}` }))
    .toHaveAttribute("href", new RegExp(`^/inventory/resources/Virtual%20Machines/${VM_ID}\\?return=`));
});

test("an aggregate selector keeps its membership and offers no object link", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP421_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  await expect(page.getByRole("region", { name: "Topology", exact: true })).toBeVisible();
  await selectNode(page, "Web fleet", "addrgroup-web-0000-0000-000000000001");
  const dialog = await openPreview(page, "Web fleet");
  await expect(dialog.getByText("This selector is an aggregate; it does not link to a single member's inventory card. Resolved membership is shown below.")).toBeVisible();
  await expect(dialog.getByRole("link", { name: /Open the inventory record/ })).toHaveCount(0);
  await expect(dialog.getByRole("list", { name: "Web fleet member hosts" })).toContainText("web-prod-01");
  await captureLayoutThemes(page, proof, "preview-aggregate-1440");
});

test("a forbidden or deleted row supplies neither a link nor a confirmed name", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP421_PROOF_DIR ?? testInfo.outputDir;

  await page.addInitScript(({ dbId }) => {
    const native = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      const request = input instanceof Request ? input.clone() : new Request(input, init);
      if (new URL(request.url).pathname === `/api/v1/inventory/devices/${dbId}`) {
        return Response.json({ detail: "Device not found" }, { status: 404 });
      }
      return native(input, init);
    };
  }, { dbId: DB_ID });

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  await expect(page.getByRole("region", { name: "Topology", exact: true })).toBeVisible();
  await selectNode(page, DB, DB_ID);
  const previewButton = page.getByRole("button", { name: `Preview members of ${DB}` });
  await previewButton.focus();
  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog", { name: "Inventory endpoint" });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText("This inventory record is not available to the current session.")).toBeVisible();
  await expect(dialog.getByRole("link", { name: /Open the inventory record/ })).toHaveCount(0);
  await expect(dialog.getByText(DB)).toHaveCount(0);
  await expect(dialog.getByRole("list", { name: /member hosts/ })).toHaveCount(0);
  await captureLayoutThemes(page, proof, "preview-inventory-denied-1440");
});

test("narrow 390 keeps the link and the Back return keyboard operable", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 390, height: 760 });
  const proof = process.env.PIP421_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  await expect(page.getByRole("region", { name: "Topology", exact: true })).toBeVisible();
  await selectNode(page, DB, DB_ID);
  const dataflowUrl = page.url();
  const dialog = await openPreview(page, DB);
  const link = dialog.getByRole("link", { name: `Open the inventory record for ${DB}` });
  await expect(link).toBeVisible();
  await captureLayoutThemes(page, proof, "preview-inventory-link-390");

  await link.focus();
  await expect(link).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("heading", { level: 1, name: DB })).toBeVisible();
  const back = page.getByRole("link", { name: "Back" });
  await back.focus();
  await expect(back).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(dataflowUrl);
  await expect(page.getByRole("button", { name: `Highlight connections for ${DB}` })).toHaveAttribute("aria-pressed", "true");
});
