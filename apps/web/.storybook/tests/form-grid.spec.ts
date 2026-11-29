import { expect, test } from "@playwright/test";
import { mkdir } from "node:fs/promises";

for (const width of [1280, 900, 390]) {
  test(`shared field tracks preserve geometry and descriptions at ${width}px`, async ({ page }) => {
    await page.setViewportSize({ width, height: 1000 });
    await page.goto("/iframe.html?id=forms-formgrid--row-alignment&viewMode=story");
    await expect(page.getByLabel("Password", { exact: true })).toBeVisible({ timeout: 15_000 });
    const measure = () => [...document.querySelectorAll<HTMLElement>('[data-slot="form-grid"] > [data-slot="form-field"]')].map(field => {
      const children = [...field.children] as HTMLElement[];
      return {
        x: field.getBoundingClientRect().x,
        labelHeight: children[0]!.getBoundingClientRect().height,
        controlY: children[1]!.getBoundingClientRect().y,
        labelBottom: children[0]!.getBoundingClientRect().bottom,
        textTop: field.querySelector("label")?.getBoundingClientRect().top,
        gap: children[1]!.getBoundingClientRect().top - children[0]!.getBoundingClientRect().bottom,
      };
    });
    const before = await page.evaluate(measure);
    expect(before).toHaveLength(6);
    expect(before[0]!.labelHeight).toBeGreaterThan(32);
    for (let i = 0; i < before.length; i += 2) {
      const first = before[i]!;
      const second = before[i + 1]!;
      if (Math.abs(first.x - second.x) > 1) {
        expect(Math.abs(first.controlY - second.controlY)).toBeLessThanOrEqual(1);
        expect(Math.abs(first.labelBottom - second.labelBottom)).toBeLessThanOrEqual(1);
        if (first.textTop !== undefined && second.textTop !== undefined) expect(Math.abs(first.textTop - second.textTop)).toBeLessThanOrEqual(1);
      } else {
        expect(second.controlY).toBeGreaterThan(first.controlY);
      }
    }
    for (const item of before) expect(Math.abs(item.gap - 8)).toBeLessThanOrEqual(1);
    await page.getByRole("button", { name: "Toggle validation" }).click();
    await expect(page.getByRole("alert")).toBeVisible();
    await expect(page.getByLabel("Endpoint", { exact: true })).toHaveAttribute("aria-invalid", "true");
    await expect(page.getByLabel("Endpoint", { exact: true })).toHaveAccessibleDescription(/endpoint is unavailable/);
    const after = await page.evaluate(measure);
    for (let i = 0; i < (width >= 640 ? 4 : 3); i++) expect(Math.abs(after[i]!.controlY - before[i]!.controlY)).toBeLessThanOrEqual(1);
    if (width >= 640) expect(Math.abs(after[4]!.controlY - after[5]!.controlY)).toBeLessThanOrEqual(1);
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    const directory = process.env.PIPING_LAYOUT_ARTIFACT_DIR;
    if (directory) {
      await mkdir(directory, { recursive: true });
      for (const theme of ["light", "dark"]) {
        await page.evaluate(value => {
          document.documentElement.classList.remove("light", "dark");
          document.documentElement.classList.add(value);
        }, theme);
        await page.screenshot({ path: `${directory}/form-grid-${width}-${theme}.png`, fullPage: true });
      }
    }
  });
}
