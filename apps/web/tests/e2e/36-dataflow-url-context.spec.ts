import type { Page } from "@playwright/test";

import { captureLayoutThemes, expect, test } from "./fixtures";

/**
 * Dataflow topology context lives in the URL.
 *
 * The graph focus, neighbour page and existing filters are typed route
 * parameters, so searching for a node, inspecting one of its flows, then going
 * Back or reloading returns the same permitted centre. An endpoint that is
 * deleted, filtered out or not authorized is dropped only after the authorized
 * result has resolved.
 */

const TOPOLOGY = "Topology";
const DATABASE = "db-primary-01";

async function focusDatabase(page: Page) {
  const search = page.getByRole("textbox", { name: "Find node…" });
  await search.fill(DATABASE);
  const result = page.getByRole("button", { name: /^db-primary-01 · / });
  await result.focus();
  await page.keyboard.press("Enter");
  const centre = page.getByRole("button", { name: `Highlight connections for ${DATABASE}` });
  await expect(centre).toHaveAttribute("aria-pressed", "true");
  await expect(centre).toBeFocused();
  return centre;
}

test("focus, inspect, Back, Forward and reload keep the permitted topology context", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP419_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: TOPOLOGY, exact: true });
  await expect(topology).toBeVisible();
  const centre = await focusDatabase(page);
  const focusedUrl = page.url();
  expect(focusedUrl).toContain("focus=");
  expect(focusedUrl).toContain("view=topology");
  await focusDatabase(page);
  expect(page.url()).toBe(focusedUrl);
  await captureLayoutThemes(page, proof, "topology-focused-1440");

  const bucket = topology.getByRole("button", { name: "Internal flow: db-primary-01 · 4 flows · Mixed statuses: Active 1, Draft 1, Disabled 2" });
  await bucket.click();
  const opener = topology.getByRole("button", { name: "Inspect Legacy replication 1" });
  await opener.click();
  const detail = page.getByRole("dialog", { name: "Legacy replication 1" });
  await expect(detail).toBeVisible();
  expect(page.url()).toContain("flow=");

  // Back closes the inspector, restores the opener and keeps the focused centre.
  await page.goBack();
  await expect(detail).toHaveCount(0);
  await expect(opener).toBeFocused();
  expect(page.url()).toBe(focusedUrl);
  await expect(centre).toHaveAttribute("aria-pressed", "true");

  // Forward reopens the same flow; Back returns to the same permitted context.
  await page.goForward();
  await expect(detail).toBeVisible();
  await page.goBack();
  await expect(detail).toHaveCount(0);
  expect(page.url()).toBe(focusedUrl);

  // Reload keeps the URL-owned centre instead of resetting to the default one.
  await page.reload();
  await expect(topology).toBeVisible();
  await expect(page.getByRole("button", { name: `Highlight connections for ${DATABASE}` })).toHaveAttribute("aria-pressed", "true");
  expect(page.url()).toContain("focus=");
  await captureLayoutThemes(page, proof, "topology-reloaded-1440");

  // A real refetch after the selection must not replace or clear it.
  await page.getByRole("link", { name: "List", exact: true }).click();
  await page.getByRole("table").getByRole("button", { name: "Actions for Database health check 1", exact: true }).click();
  await page.getByRole("menuitem", { name: "Disable", exact: true }).click();
  await expect(page.getByRole("button", { name: /^Select row .*Inspect Database health check 1/ })).toContainText("Disabled");
  await page.getByRole("link", { name: TOPOLOGY, exact: true }).click();
  await expect(topology).toBeVisible();
  await expect(page.getByRole("button", { name: `Highlight connections for ${DATABASE}` })).toHaveAttribute("aria-pressed", "true");
  expect(page.url()).toBe(focusedUrl);
});

test("an unauthorized or deleted focus settles safely on the resolved result", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP419_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology&focus=deleted-endpoint");
  const topology = page.getByRole("region", { name: TOPOLOGY, exact: true });
  await expect(topology).toBeVisible();
  await expect(page.getByText("The focused endpoint is not in this result. Showing the most connected endpoint.")).toBeVisible();
  await expect(page).not.toHaveURL(/[?&]focus=/);
  // The default centre is a real authorized node, never the vanished identity.
  const pressed = topology.getByRole("button", { name: /^Highlight connections for / }).and(page.locator('[aria-pressed="true"]'));
  await expect(pressed).toHaveCount(1);
  await captureLayoutThemes(page, proof, "topology-unavailable-focus-1440");
});

test("the narrow stack keeps the restored focus and keyboard path usable", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 390, height: 760 });
  const proof = process.env.PIP419_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: TOPOLOGY, exact: true });
  await expect(topology).toBeVisible();
  const centre = await focusDatabase(page);
  // Narrow layout is a readable stack, not a scaled canvas.
  await expect(topology.getByRole("region", { name: "Scrollable connection topology" }).locator("marker")).toHaveCount(0);

  await topology.getByRole("button", { name: "Internal flow: db-primary-01 · 4 flows · Mixed statuses: Active 1, Draft 1, Disabled 2" }).click();
  const opener = topology.getByRole("button", { name: "Inspect Legacy replication 1" });
  await opener.click();
  const detail = page.getByRole("dialog", { name: "Legacy replication 1" });
  await expect(detail).toBeVisible();
  await page.goBack();
  await expect(detail).toHaveCount(0);
  await expect(opener).toBeFocused();
  await expect(centre).toHaveAttribute("aria-pressed", "true");

  await page.reload();
  await expect(topology).toBeVisible();
  await expect(page.getByRole("button", { name: `Highlight connections for ${DATABASE}` })).toHaveAttribute("aria-pressed", "true");
  const toolbarButtons = ["Previous neighbors", "More neighbors", "Zoom out", "Zoom in", "Fit", "Reset topology"];
  for (const width of [390, 320]) {
    await page.setViewportSize({ width, height: 760 });
    const bounds = (await topology.boundingBox())!;
    const boxes = await Promise.all(toolbarButtons.map(async name => {
      const button = topology.getByRole("button", { name, exact: true });
      await expect(button).toBeVisible();
      return (await button.boundingBox())!;
    }));
    for (const [index, box] of boxes.entries()) {
      expect(box.x, toolbarButtons[index]).toBeGreaterThanOrEqual(bounds.x - 1);
      expect(box.x + box.width, toolbarButtons[index]).toBeLessThanOrEqual(bounds.x + bounds.width + 1);
      for (const other of boxes.slice(index + 1)) {
        const overlaps = box.x < other.x + other.width && box.x + box.width > other.x
          && box.y < other.y + other.height && box.y + box.height > other.y;
        expect(overlaps, toolbarButtons[index]).toBe(false);
      }
    }
  }
  await page.setViewportSize({ width: 390, height: 760 });
  await captureLayoutThemes(page, proof, "topology-focus-narrow-390");
});
