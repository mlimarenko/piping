import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { AllPermissions } from "@/test/permissions";
import CoverageScreen from "./CoverageScreen";
import type * as Api from "./api";
import type { MonitoringCoverageResponse } from "./api";

const api = vi.hoisted(() => ({ getMonitoringCoverage: vi.fn() }));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));
vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 3, setValue: vi.fn(), isLoading: false }),
}));

const coveredHost: MonitoringCoverageResponse["hosts"][number] = {
  host_id: "host-1",
  host_name: "db-01",
  kind: "device",
  status: "active",
  state: "covered",
  reason: null,
  scrapes: 1,
  targets: [
    {
      assignment_id: "assignment-1",
      assignment_name: "Node Exporter — Linux servers",
      exporter_slug: "node",
      assignment_scope_type: "role",
      assignment_scope_id: "role-1",
      job: "node",
      target: "10.0.0.10:9100",
      labels: { __scheme__: "http", __metrics_path__: "/metrics", piping_job: "node" },
    },
  ],
};

const duplicateHost: MonitoringCoverageResponse["hosts"][number] = {
  host_id: "host-2",
  host_name: "router-01",
  kind: "virtual_machine",
  status: "active",
  state: "duplicate",
  reason: null,
  scrapes: 2,
  targets: [],
};

const noScrapeHost: MonitoringCoverageResponse["hosts"][number] = {
  host_id: "host-3",
  host_name: "legacy-01",
  kind: "device",
  status: "active",
  state: "no_scrape",
  reason: "no_assignment",
  scrapes: 0,
  targets: [],
};

const filteredHost: MonitoringCoverageResponse["hosts"][number] = {
  host_id: "host-4",
  host_name: "retired-01",
  kind: "device",
  status: "retired",
  state: "filtered",
  reason: "status_filtered",
  scrapes: 0,
  targets: [],
};

const coverage: MonitoringCoverageResponse = {
  hosts: [coveredHost, duplicateHost, noScrapeHost, filteredHost],
  totals: { hosts_total: 4, covered: 1, no_scrape: 1, duplicate: 1, filtered: 1 },
  assignments: [],
  duplicates: [],
  total: 4,
  limit: 3,
  offset: 0,
};

/** Server pages this fixture; the page is chosen by the request, not the UI. */
const FLEET_PAGES = [
  [coveredHost, duplicateHost, noScrapeHost],
  [filteredHost],
];

function mount() {
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  return render(
    <QueryClientProvider client={client}>
      <AllPermissions>
        <MemoryRouter>
          <CoverageScreen />
        </MemoryRouter>
      </AllPermissions>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getMonitoringCoverage.mockImplementation(({ state, offset }: { state?: string; offset: number }) => {
    if (state === "duplicate") {
      return Promise.resolve({ ...coverage, hosts: [duplicateHost], total: 1, offset: 0 });
    }
    const page = offset === 0 ? FLEET_PAGES[0] : FLEET_PAGES[1];
    return Promise.resolve({ ...coverage, hosts: page ?? [], offset });
  });
});

it("shows every active host with state, reason and the assignment behind a target", async () => {
  mount();

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(screen.getByText("router-01")).toBeVisible();
  expect(screen.getByText(/no enabled assignment matches this object/i)).toBeVisible();
  expect(
    screen.getByText("node · Node Exporter — Linux servers · 10.0.0.10:9100"),
  ).toBeVisible();
  expect(api.getMonitoringCoverage).toHaveBeenLastCalledWith(
    expect.objectContaining({ limit: 3, offset: 0 }),
  );
});

it("pages the host list on the server so the second page is real", async () => {
  mount();

  expect(await screen.findByText("db-01")).toBeVisible();
  expect(screen.queryByText("retired-01")).not.toBeInTheDocument();

  fireEvent.click(screen.getByRole("button", { name: "Next page" }));

  expect(await screen.findByText("retired-01")).toBeVisible();
  expect(screen.queryByText("db-01")).not.toBeInTheDocument();
  expect(api.getMonitoringCoverage).toHaveBeenLastCalledWith(
    expect.objectContaining({ limit: 3, offset: 3 }),
  );
});

it("filters by coverage state on the server and resets the offset", async () => {
  mount();

  expect(await screen.findByText("db-01")).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: "Next page" }));
  expect(await screen.findByText("retired-01")).toBeVisible();

  fireEvent.click(screen.getByRole("button", { name: /duplicate target/i }));

  await waitFor(() =>
    expect(api.getMonitoringCoverage).toHaveBeenLastCalledWith(
      expect.objectContaining({ state: "duplicate", offset: 0 }),
    ),
  );
  expect(await screen.findByText("router-01")).toBeVisible();
  expect(screen.queryByText("db-01")).not.toBeInTheDocument();
  // Fleet totals keep counting every visible host, not the filtered page.
  const activeHosts = screen.getByRole("button", { name: /active hosts/i });
  expect(within(activeHosts).getByText("4")).toBeVisible();
});

it("links each host to the inventory page of its kind", async () => {
  mount();

  expect(await screen.findByRole("link", { name: /db-01/i })).toHaveAttribute(
    "href",
    "/inventory/resources/Devices/host-1",
  );
  expect(screen.getByRole("link", { name: /router-01/i })).toHaveAttribute(
    "href",
    "/inventory/resources/Virtual%20Machines/host-2",
  );
});

it("routes a service row to Services and leaves an unknown kind unlinked", async () => {
  api.getMonitoringCoverage.mockResolvedValue({
    ...coverage,
    hosts: [
      {
        ...noScrapeHost,
        host_id: "9f5c0f4e-0000-4000-8000-00000000c001",
        host_name: "postgres.service",
        kind: "service",
        reason: "no_metrics_port",
      },
      { ...noScrapeHost, host_id: "host-9", host_name: "mystery-01", kind: "container" },
    ],
    total: 2,
  });
  mount();

  const service = await screen.findByRole("link", { name: /postgres\.service/i });
  expect(service).toHaveAttribute(
    "href",
    "/inventory/resources/Services/9f5c0f4e-0000-4000-8000-00000000c001",
  );
  expect(service).toHaveTextContent("Service");
  expect(service).not.toHaveTextContent("Device");
  expect(screen.getByText(/declares no metrics port for this target/i)).toBeVisible();

  // An unknown kind keeps its row readable but never inherits a device href.
  expect(screen.getByText("mystery-01")).toBeVisible();
  expect(screen.queryByRole("link", { name: /mystery-01/i })).not.toBeInTheDocument();
});

it("routes an IP address row to IP Addresses and labels the kind", async () => {
  api.getMonitoringCoverage.mockResolvedValue({
    ...coverage,
    hosts: [
      {
        ...noScrapeHost,
        host_id: "9f5c0f4e-0000-4000-8000-00000000c002",
        host_name: "db.example",
        kind: "ip_address",
        reason: "no_metrics_port",
      },
      { ...noScrapeHost, host_id: "host-10", host_name: "mystery-02", kind: "container" },
    ],
    total: 2,
  });
  mount();

  const address = await screen.findByRole("link", { name: /db\.example/i });
  expect(address).toHaveAttribute(
    "href",
    "/inventory/resources/IP%20Addresses/9f5c0f4e-0000-4000-8000-00000000c002",
  );
  expect(address).toHaveTextContent("IP address");
  expect(screen.getByText(/declares no metrics port for this target/i)).toBeVisible();

  // An unknown kind never borrows the address or device route.
  expect(screen.getByText("mystery-02")).toBeVisible();
  expect(screen.queryByRole("link", { name: /mystery-02/i })).not.toBeInTheDocument();
});

it("offers a retry when coverage cannot be read", async () => {
  api.getMonitoringCoverage.mockRejectedValueOnce(new Error("boom"));
  mount();

  expect(await screen.findByText(/could not load host coverage/i)).toBeVisible();
  fireEvent.click(screen.getByRole("button", { name: /retry/i }));
  await waitFor(() => expect(api.getMonitoringCoverage).toHaveBeenCalledTimes(2));
  expect(await screen.findByText("db-01")).toBeVisible();
});
