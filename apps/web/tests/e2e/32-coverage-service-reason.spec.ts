import type { Page } from "@playwright/test";
import { mkdir } from "node:fs/promises";
import { expect, expectRoutedPage, test } from "./fixtures";

/**
 * Rendered proof of the `no_metrics_port` contract addition.
 *
 * Three synthetic candidates are served at the browser boundary (the same
 * `window.fetch` seam `observability-workflow.spec.ts` uses): a service whose
 * assignment declares no metrics port, an IP address in the same state, and a
 * device. Shipped demo data stays untouched — this is product-test data shaped
 * like the API contract, not a claim that real service discovery was exercised.
 */
const SERVICE_ID = "5f0f0f0e-0000-4000-8000-00000000c001";
const DEVICE_ID = "5f0f0f0e-0000-4000-8000-00000000c002";
const IP_ID = "5f0f0f0e-0000-4000-8000-00000000c003";

const coverageResponse = {
  hosts: [
    {
      host_id: SERVICE_ID,
      host_name: "postgres.service",
      kind: "service",
      status: "active",
      state: "no_scrape",
      reason: "no_metrics_port",
      scrapes: 0,
      targets: [],
    },
    {
      host_id: IP_ID,
      host_name: "db.example",
      kind: "ip_address",
      status: "active",
      state: "no_scrape",
      reason: "no_metrics_port",
      scrapes: 0,
      targets: [],
    },
    {
      host_id: DEVICE_ID,
      host_name: "db-01",
      kind: "device",
      status: "active",
      state: "covered",
      reason: null,
      scrapes: 1,
      targets: [],
    },
  ],
  totals: { hosts_total: 3, covered: 1, no_scrape: 2, duplicate: 0, filtered: 0 },
  assignments: [],
  duplicates: [],
  total: 3,
  limit: 50,
  offset: 0,
};

const previewResponse = {
  hosts: [],
  groups: [],
  targets_count: 0,
  groups_count: 0,
  total: 0,
  limit: 20,
  offset: 0,
  scan_limit: 100_000,
  complete: true,
  matched_hosts: 4,
  reason_totals: {
    no_assignment: 0,
    disabled_assignment: 0,
    status_filtered: 0,
    site_status_filtered: 0,
    no_target: 0,
    no_metrics_port: 4,
  },
};

const proofDir = process.env.PIP425_PROOF_DIR;

async function snapshot(page: Page, name: string, fullPage = true): Promise<void> {
  if (!proofDir) return;
  await mkdir(proofDir, { recursive: true });
  await page.screenshot({ path: `${proofDir}/${name}.png`, fullPage, animations: "disabled" });
}

const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900 },
  { name: "narrow", width: 390, height: 844 },
] as const;

interface IpRequestWindow extends Window {
  __pip424IpRequests?: string[];
}

const IP_PAGE = {
  items: [
    {
      id: IP_ID,
      address: "192.0.2.10/24",
      dns_name: "db.example",
      status: "active",
      description: "",
      vrf_name: "vrf-blue",
    },
  ],
  total: 1,
  limit: 50,
  offset: 0,
};

for (const viewport of VIEWPORTS) {
  test(`selects an IP address scope from bounded inventory search (${viewport.name})`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await page.addInitScript(
      ({ ipPage }) => {
        const requests: string[] = [];
        (window as unknown as IpRequestWindow).__pip424IpRequests = requests;
        const original = window.fetch.bind(window);
        window.fetch = async (input, init) => {
          const request = new Request(input, init);
          const url = new URL(request.url);
          if (request.method === "GET" && url.pathname === "/api/v1/inventory/ip-addresses") {
            requests.push(url.search);
            return Response.json(ipPage);
          }
          return original(input, init);
        };
      },
      { ipPage: IP_PAGE },
    );

    await page.goto("/observability");
    await expectRoutedPage(page);

    // The shared scope hook must not download the IP catalogue on render.
    expect(
      await page.evaluate(() => (window as IpRequestWindow).__pip424IpRequests ?? []),
    ).toEqual([]);

    await page.getByRole("button", { name: /^add assignments$/i }).click();
    const dialog = page.getByRole("dialog");
    await expect(dialog).toBeVisible();
    await dialog.getByRole("combobox", { name: /^scope$/i }).click();
    await page.getByRole("option", { name: "IP address" }).click();

    await dialog.getByRole("combobox", { name: /^target/i }).click();
    await expect(dialog.getByText("192.0.2.10/24", { exact: true })).toBeVisible();
    await expect(dialog.getByText(/vrf-blue/i)).toBeVisible();

    const opened = await page.evaluate(
      () => (window as IpRequestWindow).__pip424IpRequests ?? [],
    );
    expect(opened.length).toBeGreaterThan(0);
    for (const query of opened) {
      const params = new URLSearchParams(query);
      expect(params.get("limit")).toBe("50");
      expect(params.get("offset")).toBe("0");
      expect(params.get("search")).toBeNull();
    }

    await dialog.getByPlaceholder("Search IP addresses…").fill("192.0.2");
    await expect
      .poll(async () =>
        page.evaluate(
          () =>
            (window as IpRequestWindow).__pip424IpRequests?.some(
              (query) => new URLSearchParams(query).get("search") === "192.0.2",
            ) ?? false,
        ),
      )
      .toBe(true);

    await dialog.getByText("192.0.2.10/24", { exact: true }).click();
    await expect(dialog.getByRole("combobox", { name: /^target/i })).toContainText(
      "192.0.2.10/24",
    );
    await expect(dialog.getByRole("combobox", { name: /^target/i })).toContainText("vrf-blue");
    await dialog.getByRole("combobox", { name: /^target/i }).scrollIntoViewIfNeeded();
    await snapshot(page, `ip-scope-picker-${viewport.name}`, false);
  });
}

for (const viewport of VIEWPORTS) {
  test(`shows the no_metrics_port reason with service and IP inventory links (${viewport.name})`, async ({
    page,
  }) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await page.addInitScript(
      ({ coverage, preview }) => {
        const original = window.fetch.bind(window);
        window.fetch = async (input, init) => {
          const request = new Request(input, init);
          const url = new URL(request.url);
          if (request.method === "GET" && url.pathname === "/api/v1/monitoring/coverage") {
            return Response.json(coverage);
          }
          if (request.method === "GET" && url.pathname === "/api/v1/monitoring/sd/preview") {
            return Response.json(preview);
          }
          return original(input, init);
        };
      },
      { coverage: coverageResponse, preview: previewResponse },
    );

    await page.goto("/observability?tab=coverage");
    await expectRoutedPage(page);

    const service = page.getByRole("link", { name: /postgres\.service/i });
    await expect(service).toBeVisible();
    await expect(service).toHaveAttribute("href", `/inventory/resources/Services/${SERVICE_ID}`);
    await expect(service).toContainText("Service");
    const address = page.getByRole("link", { name: /db\.example/i });
    await expect(address).toBeVisible();
    await expect(address).toHaveAttribute("href", `/inventory/resources/IP%20Addresses/${IP_ID}`);
    await expect(address).toContainText("IP address");
    await expect(page.getByRole("link", { name: /^db-01/i })).toHaveAttribute(
      "href",
      `/inventory/resources/Devices/${DEVICE_ID}`,
    );
    if (viewport.width >= 768) {
      // The reason column is a wide-viewport column by design.
      await expect(
        page.getByText("The assignment declares no metrics port for this target.").first(),
      ).toBeVisible();
    }
    await snapshot(page, `coverage-service-${viewport.name}`);

    await page.goto("/observability?tab=collector");
    await expectRoutedPage(page);
    await page.getByRole("button", { name: /load sample/i }).click();
    const reason = page.getByRole("link", {
      name: /declares no metrics port for this target.*4/i,
    });
    await expect(reason).toBeVisible();
    await expect(reason).toHaveAttribute("href", "/observability?tab=coverage");
    await expect(reason).toContainText("4");
    // The panel lives in an inner scroll container, so bring it into the
    // viewport before the capture proves the label rather than a hidden node.
    await reason.scrollIntoViewIfNeeded();
    await expect(reason).toBeInViewport();
    await snapshot(page, `preview-reason-${viewport.name}`, false);
  });
}
