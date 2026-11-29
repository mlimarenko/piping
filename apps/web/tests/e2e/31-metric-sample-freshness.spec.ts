import type { Locator, Page } from "@playwright/test";

import { captureLayoutThemes, expect, test, waitForConnectionsPageReady } from "./fixtures";

/**
 * Per-metric sample clock in the host inspector.
 *
 * Runs against the demo build (MSW fixtures in `src/demo/handlers.ts`): the
 * synthetic target reports a fresh Zabbix sample, one past its 300s freshness
 * policy, a real zero, a configured metric without a current value, and a
 * Prometheus sample that has no native measurement clock. No customer system,
 * backend or credential is involved.
 */
async function openInspectorMetrics(page: Page): Promise<Locator> {
  await page.getByRole("button", { name: /^web-prod-01/ }).first().click();
  const toggle = page
    .getByRole("button", { name: /^(Selected metrics|Выбранные метрики)$/i })
    .first();
  await expect(toggle).toBeVisible();
  // Wide viewports render the inspector as a complementary pane, narrow ones as
  // a modal dialog; both host the same sections.
  const inspector = page
    .getByRole("complementary", { name: /^web-prod-01$/ })
    .or(page.getByRole("dialog", { name: /^web-prod-01$/ }))
    .first();
  await expect(inspector).toBeVisible();
  if ((await toggle.getAttribute("aria-expanded")) !== "true") await toggle.click();
  await expect(toggle).toHaveAttribute("aria-expanded", "true");
  return inspector;
}

function metricRow(inspector: Locator, label: string): Locator {
  return inspector.locator("div.group.relative").filter({ hasText: label }).first();
}

for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 760 }]) {
  test(`metric rows state source time and freshness at ${viewport.width}px`, async ({ appPage: page }, testInfo) => {
    const proof = testInfo.outputDir;
    await page.setViewportSize(viewport);
    const inspector = await openInspectorMetrics(page);

    const cpu = metricRow(inspector, "CPU utilization");
    await expect(cpu.getByTestId("metric-sample-metadata")).toHaveText(/Fresh/);
    await expect(cpu.locator("time")).toHaveCount(1);

    const memory = metricRow(inspector, "Available memory");
    await expect(memory.getByTestId("metric-sample-metadata")).toHaveText(/Stale/);

    const backlog = metricRow(inspector, "Queue backlog");
    await expect(backlog.getByTestId("metric-sample-metadata")).toHaveText(/Fresh/);
    await expect(backlog.getByText("0", { exact: true })).toBeVisible();

    // Configured, but the source has no current value: a dash, never a zero.
    const ping = metricRow(inspector, "Agent ping");
    await expect(ping.getByTestId("metric-sample-metadata")).toHaveText(/No data/);
    await expect(ping.getByText("—", { exact: true })).toBeVisible();

    // Prometheus query time is not a native sample clock.
    const network = metricRow(inspector, "Network receive");
    await expect(network.getByTestId("metric-sample-metadata")).toHaveText(/Freshness unknown/);
    await expect(network.locator("time")).toHaveCount(0);

    // The caret affordance stays reachable from the keyboard without hover.
    const override = cpu.getByRole("button", {
      name: /Override metric for this host|Переопределить метрику/i,
    }).first();
    await expect(override).toBeVisible();
    await override.focus();
    await expect(override).toBeFocused();

    const overflow = await inspector.evaluate((element) => ({
      pane: element.scrollWidth - element.clientWidth,
      lines: Array.from(element.querySelectorAll("[data-testid='metric-sample-metadata']"))
        .some((line) => line.scrollWidth > line.clientWidth + 1),
    }));
    expect(overflow.pane, "the inspector pane must not scroll horizontally").toBeLessThanOrEqual(1);
    expect(overflow.lines, "a metadata line must not overflow its row").toBe(false);

    await captureLayoutThemes(page, proof, `metric-freshness-${viewport.width}`);
    // The pane scrolls internally, so capture the lower rows that carry the
    // no-data and no-native-clock states separately.
    await network.scrollIntoViewIfNeeded();
    if (proof) {
      await page.screenshot({
        path: `${proof}/metric-freshness-${viewport.width}-scrolled.png`,
        animations: "disabled",
      });
    }
  });
}

test("renders the Russian freshness vocabulary", async ({ appPage: page }, testInfo) => {
  const proof = testInfo.outputDir;
  await page.evaluate(() => window.localStorage.setItem("i18nextLng", "ru"));
  await page.reload();
  await waitForConnectionsPageReady(page);
  const inspector = await openInspectorMetrics(page);

  await expect(metricRow(inspector, "CPU utilization").getByTestId("metric-sample-metadata"))
    .toHaveText(/Актуально/);
  await expect(metricRow(inspector, "Available memory").getByTestId("metric-sample-metadata"))
    .toHaveText(/Устарело/);
  await expect(metricRow(inspector, "Agent ping").getByTestId("metric-sample-metadata"))
    .toHaveText(/Нет данных/);
  await expect(metricRow(inspector, "Network receive").getByTestId("metric-sample-metadata"))
    .toHaveText(/Актуальность неизвестна/);

  if (proof) {
    await page.evaluate(() => {
      document.documentElement.classList.remove("light", "dark");
      document.documentElement.classList.add("light");
    });
    await page.screenshot({ path: `${proof}/metric-freshness-ru-light.png`, animations: "disabled" });
  }
});
