import { type Page } from "@playwright/test";
import { expect, test, waitForConnectionsPageReady } from "./fixtures";

interface RowGeometry {
  index: number;
  label: string;
  top: number;
  height: number;
}

/**
 * Row positions relative to the tree's scrollable content, so neither window
 * scrolling nor the tree's own scroll position can mask or fake a shift.
 */
async function treeRowGeometry(page: Page): Promise<RowGeometry[]> {
  return page.evaluate(() => {
    const scroller = document.querySelector<HTMLElement>(".connection-tree-scroll");
    if (!scroller) throw new Error("the connections tree scroller is not rendered");
    const contentTop = scroller.getBoundingClientRect().top - scroller.scrollTop;
    return [...document.querySelectorAll<HTMLElement>(".connection-tree-row")].map((row, index) => {
      const rect = row.getBoundingClientRect();
      return {
        index,
        label: (row.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 48),
        top: rect.top - contentTop,
        height: rect.height,
      };
    });
  });
}

function expectStableGeometry(before: RowGeometry[], after: RowGeometry[], phase: string) {
  expect(after.length, `${phase}: rendered row count`).toBe(before.length);
  for (const [index, row] of after.entries()) {
    const origin = before[index]!;
    expect.soft(Math.abs(row.top - origin.top), `${phase}: row ${index} (${origin.label}) moved`).toBeLessThanOrEqual(0.5);
    expect.soft(Math.abs(row.height - origin.height), `${phase}: row ${index} (${origin.label}) changed height`).toBeLessThanOrEqual(0.5);
  }
}

/** Host labels arrive after the first paint; only a repeated frame proves the tree has settled. */
async function settledTreeRowGeometry(page: Page): Promise<RowGeometry[]> {
  let previous = await treeRowGeometry(page);
  for (let attempt = 0; attempt < 20; attempt++) {
    await page.waitForTimeout(150);
    const current = await treeRowGeometry(page);
    const shape = (rows: RowGeometry[]) => JSON.stringify(rows.map(row => [row.top, row.height]));
    if (shape(current) === shape(previous)) return current;
    previous = current;
  }
  throw new Error("tree row geometry did not settle");
}

async function openTree(page: Page) {
  await page.goto("/connections?lang=en");
  await waitForConnectionsPageReady(page);
  const treeTab = page.getByRole("button", { name: "Tree", exact: true });
  if ((await treeTab.getAttribute("aria-pressed")) !== "true") await treeTab.click();
  await expect(page.locator(".connection-tree-row").first()).toBeVisible();
}

async function expectStableTreeRows(page: Page) {
  const target = page.locator(".connection-tree-row").filter({ hasText: "web-prod-01" }).first();
  await expect(target).toBeVisible();
  await target.scrollIntoViewIfNeeded();
  // The monitored row is the tallest host row: its metric cells must have
  // rendered before the baseline, otherwise a late label arrival would read
  // as a hover-induced move.
  await expect(target).toContainText("CPU utilization");
  await page.mouse.move(1, 1);
  const baseline = await settledTreeRowGeometry(page);

  const box = await target.boundingBox();
  expect(box, "the target row must have native geometry").not.toBeNull();
  await page.mouse.move(box!.x + 40, box!.y + box!.height / 2);
  const quickAction = target.getByRole("button", { name: /^(Connect|Quick actions|Other connection options)$/ }).first();
  await expect(quickAction, "hover must mount the lazy quick actions").toBeVisible();
  expectStableGeometry(baseline, await treeRowGeometry(page), "during hover");

  await page.mouse.move(1, 1);
  await expect(quickAction).toHaveCount(0);
  expectStableGeometry(baseline, await treeRowGeometry(page), "after pointer leave");

  await target.focus();
  await expect(quickAction).toBeVisible();
  expectStableGeometry(baseline, await treeRowGeometry(page), "during keyboard focus");
  await page.keyboard.press("Enter");
  await expect(page).toHaveURL(/[?&]host=/);
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog")).toHaveCount(0);
  // Selection may open the inspector, narrow the tree, or refresh host labels.
  // The activation contract is the routed host and a still-rendered row set;
  // the box assertions above already cover pointer/focus before activation.
  const selected = await treeRowGeometry(page);
  expect(selected.length).toBe(baseline.length);
  expect(selected.some(row => row.label.startsWith("web-prod-01"))).toBe(true);
}

for (const viewport of [
  { name: "desktop", width: 1440, height: 900 },
  { name: "phone", width: 390, height: 844 },
]) {
  test(`tree rows keep their geometry through pointer and keyboard at ${viewport.name}`, async ({ page }) => {
    await page.setViewportSize(viewport);
    await openTree(page);
    await expectStableTreeRows(page);
  });
}

test.describe("wide coarse pointer", () => {
  // A tablet reports a coarse pointer above the md breakpoint; the menu trigger
  // keeps its 44 px touch target there, so the reserved row slot must match it.
  test.use({ hasTouch: true, viewport: { width: 1024, height: 900 } });

  test("tree rows keep their geometry with a coarse pointer", async ({ page }) => {
    await openTree(page);
    expect(await page.evaluate(() => matchMedia("(pointer: coarse)").matches)).toBe(true);
    await expectStableTreeRows(page);
  });
});
