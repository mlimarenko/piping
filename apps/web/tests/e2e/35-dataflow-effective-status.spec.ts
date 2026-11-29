import { mkdir, writeFile } from "node:fs/promises";
import type { Locator, Page } from "@playwright/test";

import { apiRequest, captureLayoutThemes, expect, test } from "./fixtures";

/**
 * Effective flow status on the Dataflow graph.
 *
 * The demo seed already contains flows whose own `status` is `active` or
 * `draft` while the paused ancestor group makes `effective_status` `disabled`
 * (`Legacy replication`). This spec asserts that the graph, the bucket
 * controls, the matrix and the drilldown all read the effective status, that
 * the single filtered-results legend is the only status legend, and that a real
 * refetch keeps them in agreement. It also measures the compact swatch geometry
 * and its rendered contrast, because a scaled-down 24x12 viewBox turned the
 * dash encoding into dots on the 6px-high counter.
 */

const LEGACY_GROUP = "group-legacy-0000-0000-0000-000000000003";
const DATABASE = "db-primary-01";
const DATABASE_ID = "00000000-0000-4000-8001-000000000002";

interface SwatchSample {
  label: string;
  color: string;
  background: string;
  ratio: number;
  labelRatio: number;
  width: number;
  height: number;
  scale: number;
  dash: string;
}

async function selectDatabase(page: Page) {
  const search = page.getByRole("textbox", { name: "Find node…" });
  await search.fill(DATABASE);
  const result = page.getByRole("button", { name: `${DATABASE} · ${DATABASE_ID}`, exact: true });
  await result.focus();
  await page.keyboard.press("Enter");
  await expect(page.getByRole("button", { name: `Highlight connections for ${DATABASE}` })).toHaveAttribute("aria-pressed", "true");
}

/** Measurements are proof artefacts next to the screenshots, never repository files. */
async function recordProof(directory: string | undefined, name: string, value: unknown) {
  if (!directory) return;
  await mkdir(directory, { recursive: true });
  await writeFile(`${directory}/${name}.json`, JSON.stringify(value, null, 2));
}

async function setTheme(page: Page, theme: "light" | "dark") {
  await page.evaluate(value => {
    document.documentElement.classList.remove("light", "dark");
    document.documentElement.classList.add(value);
  }, theme);
}

/**
 * Measure one rendered swatch: its own stroke colour, the composited background
 * behind it (ancestor fills plus the absolutely positioned Matrix shade), the
 * screen scale, and the WCAG non-text contrast ratio.
 */
async function measureSwatch(page: Page, svg: Locator, label: string): Promise<SwatchSample> {
  return svg.evaluate((element, name) => {
    const root = element as SVGSVGElement;
    const path = root.querySelector("path")!;
    const style = getComputedStyle(path);
    const parse = (value: string) => {
      const numbers = value.match(/[\d.]+/g)?.map(Number) ?? [];
      const [r = 0, g = 0, b = 0] = numbers;
      const a = numbers.length > 3 ? numbers[3]! : 1;
      return { r, g, b, a };
    };
    const over = (foreground: { r: number; g: number; b: number; a: number }, background: { r: number; g: number; b: number }) => ({
      r: foreground.r * foreground.a + background.r * (1 - foreground.a),
      g: foreground.g * foreground.a + background.g * (1 - foreground.a),
      b: foreground.b * foreground.a + background.b * (1 - foreground.a),
    });
    const chain: Element[] = [];
    for (let node: Element | null = root; node; node = node.parentElement) chain.unshift(node);
    let background = { r: 255, g: 255, b: 255 };
    for (const node of chain) {
      const computed = getComputedStyle(node);
      const own = parse(computed.backgroundColor);
      if (own.a > 0) background = over(own, background);
      for (const child of Array.from(node.children)) {
        if (child === root || child.contains(root) || child.tagName.toLowerCase() === "svg") continue;
        const childStyle = getComputedStyle(child);
        if (childStyle.position !== "absolute" && childStyle.position !== "fixed") continue;
        const layer = parse(childStyle.backgroundColor);
        if (layer.a === 0) continue;
        background = over({ ...layer, a: layer.a * Number(childStyle.opacity) }, background);
      }
    }
    const color = parse(style.color);
    const channel = (value: number) => {
      const s = value / 255;
      return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
    };
    const luminance = (value: { r: number; g: number; b: number }) => 0.2126 * channel(value.r) + 0.7152 * channel(value.g) + 0.0722 * channel(value.b);
    const backgroundLuminance = luminance(background);
    const contrast = (foreground: ReturnType<typeof parse>) => {
      const foregroundLuminance = luminance(foreground);
      return (Math.max(foregroundLuminance, backgroundLuminance) + 0.05)
        / (Math.min(foregroundLuminance, backgroundLuminance) + 0.05);
    };
    const box = root.getBoundingClientRect();
    const matrix = root.getScreenCTM();
    return {
      label: name,
      color: `rgb(${Math.round(color.r)} ${Math.round(color.g)} ${Math.round(color.b)})`,
      background: `rgb(${Math.round(background.r)} ${Math.round(background.g)} ${Math.round(background.b)})`,
      ratio: contrast(color),
      labelRatio: contrast(parse(getComputedStyle(root.parentElement ?? root).color)),
      width: Math.round(box.width * 10) / 10,
      height: Math.round(box.height * 10) / 10,
      scale: Number((matrix?.a ?? 0).toFixed(2)),
      dash: style.strokeDasharray,
    };
  }, label);
}

function expectCompactEncoding(sample: SwatchSample) {
  expect(sample.width, JSON.stringify(sample)).toBe(24);
  expect(sample.height, JSON.stringify(sample)).toBe(6);
  expect(sample.scale, JSON.stringify(sample)).toBe(1);
  expect(sample.ratio, JSON.stringify(sample)).toBeGreaterThanOrEqual(3);
}

test("graph, legend and drilldown use effective status and survive a real refetch", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  const proof = process.env.PIP416_PROOF_DIR ?? testInfo.outputDir;

  // The rendered scenario exists in the API the page reads, not only in a unit fixture.
  const seeded = await apiRequest(page, "GET", "/api/v1/inventory/dataflows", { params: { limit: 100 } });
  expect(seeded.ok()).toBe(true);
  const { items } = (await seeded.json()) as { items: Array<Record<string, unknown>> };
  expect(items).toContainEqual(expect.objectContaining({
    name: "Legacy replication 1", status: "active", effective_status: "disabled", blocked_by_group_id: LEGACY_GROUP,
  }));

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();
  await selectDatabase(page);

  const mixed = topology.getByRole("button", {
    name: "Internal flow: db-primary-01 · 4 flows · Mixed statuses: Active 1, Draft 1, Disabled 2",
  });
  await expect(mixed).toBeVisible();
  await expect(mixed.locator("path")).toHaveAttribute("stroke-dasharray", "7 3 2 3");
  // One legend only: the filtered-results summary owned by the page, not a
  // second "Status" list that counts incident flows from other pages.
  const legend = page.locator('dl[aria-label="Status"]');
  await expect(legend).toHaveCount(1);
  await expect(legend).toContainText(/Active\s*11/);
  await expect(legend).toContainText(/Draft\s*11/);
  await expect(legend).toContainText(/Disabled\s*2/);

  const measured: SwatchSample[] = [];
  for (const theme of ["light", "dark"] as const) {
    await setTheme(page, theme);
    measured.push(await measureSwatch(page, mixed.locator("svg"), `bucket-unselected-${theme}`));
    for (const [index, status] of ["active", "draft", "disabled", "mixed"].entries()) {
      measured.push(await measureSwatch(page, legend.locator("svg").nth(index), `legend-${status}-${theme}`));
    }
  }
  for (const sample of measured) expectCompactEncoding(sample);

  await setTheme(page, "light");
  await mixed.click();
  const bucket = topology.getByRole("region", { name: "Flows", exact: true });
  await expect(bucket.getByRole("button", { name: "Inspect Legacy replication 1" })).toContainText("Disabled");
  await expect(bucket.getByRole("button", { name: "Inspect Legacy replication 1" })).toContainText("5432");
  await expect(bucket.getByRole("button", { name: "Inspect Database health check 1" })).toContainText("Active");
  await expect(bucket.getByRole("button", { name: "Inspect Database health check 2" })).toContainText("Draft");

  const selected: SwatchSample[] = [];
  for (const theme of ["light", "dark"] as const) {
    await setTheme(page, theme);
    selected.push(await measureSwatch(page, mixed.locator("svg"), `bucket-selected-${theme}`));
  }
  for (const sample of selected) expectCompactEncoding(sample);
  await recordProof(proof, "swatch-contrast-1440", { measured, selected });
  await testInfo.attach("swatch-contrast.json", { body: JSON.stringify({ measured, selected }, null, 2), contentType: "application/json" });
  await topology.scrollIntoViewIfNeeded();
  await captureLayoutThemes(page, proof, "topology-selected-bucket-1440");

  await setTheme(page, "light");
  await bucket.getByRole("button", { name: "Inspect Legacy replication 1" }).click();
  const detail = page.getByRole("dialog", { name: "Legacy replication 1" });
  await expect(detail.getByText("Disabled", { exact: true })).toBeVisible();
  await expect(detail.getByText("Blocked by group: Paused legacy")).toBeVisible();
  await detail.getByRole("button", { name: "Close" }).click();
  await expect(detail).toHaveCount(0);

  // Real refetch: disable one active flow through the product action, which
  // invalidates the dataflow query the graph reads.
  await page.getByRole("link", { name: "List", exact: true }).click();
  await expect(page).toHaveURL(/view=list/);
  await page.getByRole("table").getByRole("button", { name: "Actions for Database health check 1", exact: true }).click();
  await page.getByRole("menuitem", { name: "Disable", exact: true }).click();
  await expect(page.getByRole("button", { name: /^Select row .*Inspect Database health check 1/ })).toContainText("Disabled");

  await page.getByRole("link", { name: "Topology", exact: true }).click();
  await expect(topology).toBeVisible();
  await selectDatabase(page);
  const afterRefetch = topology.getByRole("button", {
    name: "Internal flow: db-primary-01 · 4 flows · Mixed statuses: Draft 1, Disabled 3",
  });
  await expect(afterRefetch).toBeVisible();
  await expect(mixed).toHaveCount(0);
  await expect(legend).toContainText(/Active\s*10/);
  await expect(legend).toContainText(/Draft\s*11/);
  await expect(legend).toContainText(/Disabled\s*3/);
  await topology.scrollIntoViewIfNeeded();
  await captureLayoutThemes(page, proof, "topology-after-refetch-1440");

  // The matrix cell counts the same flows with the same effective statuses.
  await page.getByRole("link", { name: "Matrix", exact: true }).click();
  const matrix = page.getByRole("region", { name: "Matrix", exact: true });
  await expect(matrix).toBeVisible();
  const filled = matrix.getByRole("button", { name: "Device → Device: 6 flows · Mixed statuses: Active 1, Draft 2, Disabled 3" });
  await expect(filled).toBeVisible();
  await expect(matrix.getByRole("button", { name: "Virtual machine → Device: 4 flows · Mixed statuses: Active 2, Draft 2" })).toBeVisible();
  const shaded: SwatchSample[] = [];
  for (const theme of ["light", "dark"] as const) {
    await setTheme(page, theme);
    shaded.push(await measureSwatch(page, filled.locator("svg"), `matrix-filled-${theme}`));
  }
  for (const sample of shaded) {
    expectCompactEncoding(sample);
    expect(sample.labelRatio, JSON.stringify(sample)).toBeGreaterThanOrEqual(4.5);
  }
  await recordProof(proof, "matrix-swatch-contrast-1440", shaded);
  await testInfo.attach("matrix-swatch-contrast.json", { body: JSON.stringify(shaded, null, 2), contentType: "application/json" });
  await captureLayoutThemes(page, proof, "matrix-after-refetch-1440");

  await page.setViewportSize({ width: 390, height: 760 });
  await expect(filled).toBeVisible();
  await filled.scrollIntoViewIfNeeded();
  await setTheme(page, "dark");
  const compactMatrix = await measureSwatch(page, filled.locator("svg"), "matrix-filled-dark-390");
  expectCompactEncoding(compactMatrix);
  expect(compactMatrix.labelRatio, JSON.stringify(compactMatrix)).toBeGreaterThanOrEqual(4.5);
  await recordProof(proof, "matrix-count-contrast-390", compactMatrix);
  await captureLayoutThemes(page, proof, "matrix-count-390");
});

test("constrained viewport keeps status readable and the graph keyboard operable", async ({ appPage: page }, testInfo) => {
  await page.setViewportSize({ width: 390, height: 760 });
  const proof = process.env.PIP416_PROOF_DIR ?? testInfo.outputDir;

  await page.goto("/inventory/dataflows?lang=en&view=topology");
  const topology = page.getByRole("region", { name: "Topology", exact: true });
  await expect(topology).toBeVisible();
  await selectDatabase(page);

  // Narrow layout is a readable stack: no scaled SVG, but the same status data.
  const canvas = topology.getByRole("region", { name: "Scrollable connection topology" });
  await expect(canvas.locator("marker")).toHaveCount(0);
  const mixed = topology.getByRole("button", {
    name: "Internal flow: db-primary-01 · 4 flows · Mixed statuses: Active 1, Draft 1, Disabled 2",
  });
  await expect(mixed).toBeVisible();
  await expect(mixed.locator("path")).toHaveAttribute("stroke-dasharray", "7 3 2 3");
  await expect(topology.getByRole("button", { name: "app-node-02 → db-primary-01: 2 flows · Mixed statuses: Active 1, Draft 1" })).toBeVisible();

  const measured: SwatchSample[] = [];
  for (const theme of ["light", "dark"] as const) {
    await setTheme(page, theme);
    measured.push(await measureSwatch(page, mixed.locator("svg"), `narrow-bucket-${theme}`));
  }
  for (const sample of measured) expectCompactEncoding(sample);
  await recordProof(proof, "narrow-swatch-contrast-390", measured);
  await testInfo.attach("narrow-swatch-contrast.json", { body: JSON.stringify(measured, null, 2), contentType: "application/json" });
  await setTheme(page, "light");

  // Keyboard: the bucket opens from Enter, then the canvas keeps focus and its
  // own zoom/reset keys work without a pointer.
  await mixed.focus();
  await page.keyboard.press("Enter");
  const bucket = topology.getByRole("region", { name: "Flows", exact: true });
  await expect(bucket.getByRole("button", { name: "Inspect Legacy replication 1" })).toContainText("Disabled");
  await expect(bucket.getByRole("button", { name: "Inspect Legacy replication 1" })).toContainText("5432");
  await captureLayoutThemes(page, proof, "topology-narrow-390");

  await canvas.focus();
  await expect(canvas).toBeFocused();
  await page.keyboard.press("=");
  await expect(topology.locator("output").first()).toHaveText("150%");
  await page.keyboard.press("0");
  await expect(topology.locator("output").first()).toHaveText("100%");
});
