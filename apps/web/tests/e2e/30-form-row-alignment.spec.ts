import { captureLayoutThemes, expect, expectRoutedPage, test } from "./fixtures";

const editors = [
  ["site", "/inventory/resources/Sites/new"],
  ["device", "/inventory/resources/Devices/new"],
  ["application", "/inventory/dataflows/applications/new"],
  ["dataflow", "/inventory/dataflows/new"],
  ["query-source", "/observability/sources/new"],
  ["alert-source", "/observability/alert-sources/new"],
  ["project", "/playbooks/projects/new"],
  ["schedule", "/playbooks/schedules/new"],
  ["execution-environment", "/playbooks/settings/execution-environments/new"],
  ["sync-mapping", "/inventory/sync/mappings/new"],
] as const;

for (const [name, route] of editors) {
  for (const width of [1280, 390]) {
    test(`${name} form shares row geometry at ${width}px`, async ({ appPage: page }) => {
      await page.setViewportSize({ width, height: 1000 });
      await page.goto(route);
      await expectRoutedPage(page);
      await expect(page.locator('[data-slot="form-grid"]').first()).toBeVisible();
      await expect(page.locator('[data-slot="form-field"]').first()).toBeVisible();
      const result = await page.evaluate(() => {
        const bands: { routeLabel: string; positions: number[] }[] = [];
        const overflow: string[] = [];
        const grids = [...document.querySelectorAll<HTMLElement>('[data-slot="form-grid"]')];
        for (const grid of grids) {
          const rows = new Map<number, { label: string; control: number }[]>();
          for (const field of [...grid.children]) {
            if (!(field instanceof HTMLElement) || field.dataset.slot !== "form-field") continue;
            const bounds = field.getBoundingClientRect();
            if (!bounds.width || !bounds.height) continue;
            const control = field.querySelector<HTMLElement>(':scope > [data-slot="form-field-control"]');
            if (!control) throw new Error("A direct field is missing its shared control track");
            const key = Math.round(bounds.y);
            const row = rows.get(key) ?? [];
            row.push({ label: field.querySelector("label")?.textContent ?? "group", control: control.getBoundingClientRect().y });
            rows.set(key, row);
            if (field.scrollWidth > field.clientWidth + 1) overflow.push(field.querySelector("label")?.textContent ?? "group");
          }
          for (const row of rows.values()) {
            bands.push({ routeLabel: row.map(item => item.label).join(" / "), positions: row.map(item => item.control) });
          }
        }
        return { gridCount: grids.length, bands, overflow, documentOverflow: document.documentElement.scrollWidth - document.documentElement.clientWidth };
      });
      expect(result.gridCount).toBeGreaterThan(0);
      expect(result.bands.length).toBeGreaterThan(0);
      for (const band of result.bands) {
        expect(Math.max(...band.positions) - Math.min(...band.positions), band.routeLabel).toBeLessThanOrEqual(1);
      }
      expect(result.overflow).toEqual([]);
      expect(result.documentOverflow).toBeLessThanOrEqual(1);
      await captureLayoutThemes(page, process.env.PIPING_LAYOUT_ARTIFACT_DIR, `${name}-${width}`);
    });
  }
}
