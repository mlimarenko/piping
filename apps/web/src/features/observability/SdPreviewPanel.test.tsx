import { fireEvent, screen, within } from "@testing-library/react";
import { render } from "@/test/pageChrome";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router";
import { beforeEach, expect, it, vi } from "vitest";
import "@/shared/i18n";
import SdPreviewPanel from "./SdPreviewPanel";
import type * as Api from "./api";
import type { ServiceDiscoveryPreviewResponse } from "./api";

const api = vi.hoisted(() => ({ getServiceDiscoveryPreview: vi.fn() }));
vi.mock("./api", async (original) => ({ ...(await original<typeof Api>()), ...api }));
vi.mock("@/shared/hooks/useTablePageSize", () => ({
  useTablePageSize: () => ({ value: 2, setValue: vi.fn(), isLoading: false }),
}));

const NO_REASONS = {
  no_assignment: 0,
  disabled_assignment: 0,
  status_filtered: 0,
  site_status_filtered: 0,
  no_target: 0,
  no_metrics_port: 0,
};

function host(id: string, name: string) {
  return {
    host_id: id,
    host_name: name,
    host_address: `10.0.0.${id.length}`,
    kind: "device",
    inspector_metrics: [],
    metric_sources: [],
    metrics: [],
    scrapes: [],
  };
}

function preview(
  overrides: Partial<ServiceDiscoveryPreviewResponse> = {},
): ServiceDiscoveryPreviewResponse {
  return {
    groups: [],
    groups_count: 0,
    hosts: [],
    targets_count: 0,
    total: 0,
    limit: 2,
    offset: 0,
    scan_limit: 100_000,
    complete: true,
    matched_hosts: 0,
    reason_totals: NO_REASONS,
    ...overrides,
  };
}

const FIRST_PAGE = preview({
  groups: [{ labels: { piping_site: "ams", job: "node" }, targets: ["10.0.0.1:9100"] }],
  groups_count: 1,
  hosts: [host("host-1", "db-01"), host("host-2", "db-02")],
  targets_count: 1,
  total: 3,
  offset: 0,
  complete: false,
  matched_hosts: 3,
});

const SECOND_PAGE = preview({
  groups: [{ labels: { piping_site: "fra", job: "node" }, targets: ["10.0.0.3:9100"] }],
  groups_count: 1,
  hosts: [host("host-3", "db-03")],
  targets_count: 1,
  total: 3,
  offset: 2,
  complete: false,
  matched_hosts: 3,
});

function mount() {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={client}>
      <MemoryRouter>
        <SdPreviewPanel />
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  vi.clearAllMocks();
  api.getServiceDiscoveryPreview.mockResolvedValue(FIRST_PAGE);
});

it("pages the preview on the server and never presents the previous page as current", async () => {
  api.getServiceDiscoveryPreview.mockImplementation(
    ({ offset }: { offset: number }) => Promise.resolve(offset === 0 ? FIRST_PAGE : SECOND_PAGE),
  );
  mount();

  fireEvent.click(screen.getByRole("button", { name: /load sample/i }));
  expect(await screen.findByText("ams")).toBeVisible();
  expect(screen.queryByText("fra")).not.toBeInTheDocument();

  fireEvent.click(screen.getByRole("button", { name: "Next page" }));
  expect(await screen.findByText("fra")).toBeVisible();
  expect(screen.queryByText("ams")).not.toBeInTheDocument();
  expect(api.getServiceDiscoveryPreview).toHaveBeenLastCalledWith({ limit: 2, offset: 2 });
});

it("labels page-local counts against the exact eligible total", async () => {
  api.getServiceDiscoveryPreview.mockResolvedValue({
    ...FIRST_PAGE,
    groups_count: 2,
    groups: [
      { labels: { piping_site: "ams", job: "node" }, targets: ["10.0.0.1:9100", "10.0.0.1:9256"] },
      { labels: { piping_site: "fra", job: "node" }, targets: ["10.0.0.3:9100"] },
    ],
    targets_count: 3,
    total: 137,
    complete: false,
    matched_hosts: 140,
  });
  mount();

  fireEvent.click(screen.getByRole("button", { name: /load sample/i }));

  expect(await screen.findByText("Hosts on this page")).toBeVisible();
  expect(screen.getByText("Eligible hosts")).toBeVisible();
  expect(screen.getByText("137")).toBeVisible();
  expect(screen.getByText("One page of 137 eligible hosts. This is not the full list.")).toBeVisible();
  expect(screen.getByText("140 visible hosts matched the filters.")).toBeVisible();
  expect(screen.queryByText(/All 137 eligible hosts are on this page/)).not.toBeInTheDocument();
});

it("claims completeness only when the page holds every eligible host", async () => {
  api.getServiceDiscoveryPreview.mockResolvedValue({
    ...FIRST_PAGE,
    total: 2,
    complete: true,
    matched_hosts: 2,
  });
  mount();

  fireEvent.click(screen.getByRole("button", { name: /load sample/i }));

  expect(await screen.findByText("All 2 eligible hosts are on this page.")).toBeVisible();
  expect(screen.queryByText(/This is not the full list/)).not.toBeInTheDocument();
});

it("links each canonical exclusion reason to the coverage explanation", async () => {
  api.getServiceDiscoveryPreview.mockResolvedValue({
    ...FIRST_PAGE,
    reason_totals: { ...NO_REASONS, no_assignment: 3, status_filtered: 2, no_metrics_port: 4 },
    matched_hosts: 9,
  });
  mount();

  fireEvent.click(screen.getByRole("button", { name: /load sample/i }));

  const noAssignment = await screen.findByRole("link", {
    name: /No enabled assignment matches this object/i,
  });
  expect(noAssignment).toHaveAttribute("href", "/observability?tab=coverage");
  expect(noAssignment).toHaveTextContent("3");
  const filtered = screen.getByRole("link", {
    name: /Excluded by the discovery status filter/i,
  });
  expect(filtered).toHaveAttribute("href", "/observability?tab=coverage");
  const noMetricsPort = screen.getByRole("link", {
    name: /declares no metrics port for this target/i,
  });
  expect(noMetricsPort).toHaveAttribute("href", "/observability?tab=coverage");
  expect(noMetricsPort).toHaveTextContent("4");
  expect(screen.queryByRole("link", { name: /disabled assignment/i })).not.toBeInTheDocument();
});

it("keeps the last sample visible and marks it stale when a refresh fails", async () => {
  mount();
  fireEvent.click(screen.getByRole("button", { name: /load sample/i }));
  expect(await screen.findByText("ams")).toBeVisible();

  api.getServiceDiscoveryPreview.mockRejectedValueOnce(new Error("private backend detail"));
  fireEvent.click(screen.getByRole("button", { name: "Retry" }));

  expect(await screen.findByText("Showing the last successful sample")).toBeVisible();
  expect(screen.getByText("ams")).toBeVisible();
  expect(screen.queryByText("private backend detail")).not.toBeInTheDocument();
  const banner = screen.getByRole("alert");
  expect(within(banner).getByRole("button", { name: "Retry" })).toBeEnabled();
});

it("keeps the machine collector endpoint independent of the preview page", () => {
  const { container } = mount();

  const endpoint = container.querySelector("code");
  expect(endpoint?.textContent).toMatch(/\/api\/v1\/monitoring\/sd$/);
  expect(endpoint?.textContent).not.toContain("/preview");
  expect(api.getServiceDiscoveryPreview).not.toHaveBeenCalled();
});
