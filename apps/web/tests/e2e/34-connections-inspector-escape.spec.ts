import type { Page } from "@playwright/test";
import { expect, test } from "./fixtures";

async function openTreeHost(page: Page, width: number) {
  await page.setViewportSize({ width, height: 1000 });
  await page.goto("/connections");
  await page.getByRole("button", { name: "Tree", exact: true }).click();
  await page.getByRole("button", { name: /^web-prod-01/ }).first().click();
}

test("mobile inspector dismisses with Escape after focus is ready", async ({ page }) => {
  await openTreeHost(page, 390);
  const dialog = page.getByRole("dialog", { name: "web-prod-01", exact: true });
  await expect(dialog).toBeFocused();
  await expect(page.locator('[data-slot="tooltip-content"]')).toHaveCount(0);
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
});

test("mobile inspector dismisses a nested tooltip before itself", async ({ page }) => {
  await openTreeHost(page, 390);
  const dialog = page.getByRole("dialog", { name: "web-prod-01", exact: true });
  await expect(dialog).toBeFocused();
  await dialog.getByRole("button", { name: "web-prod-01", exact: true }).focus();
  const tooltip = page.locator('[data-slot="tooltip-content"]');
  await expect(tooltip).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(tooltip).toHaveCount(0);
  await expect(dialog).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
});

test("mobile inspector Close remains available", async ({ page }) => {
  await openTreeHost(page, 390);
  const dialog = page.getByRole("dialog", { name: "web-prod-01", exact: true });
  await expect(dialog).toBeFocused();
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect(dialog).toBeHidden();
});

test("desktop inline inspector still handles scoped Escape", async ({ page }) => {
  await openTreeHost(page, 1440);
  const pane = page.getByRole("complementary", { name: "web-prod-01", exact: true });
  await expect(pane).toBeVisible();
  await pane.focus();
  await expect(pane).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(pane).toBeHidden();
});
