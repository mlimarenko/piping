import type { ReactNode } from "react";
import { AllPermissions } from "@/test/permissions";
import { PermissionsContext } from "@/shared/auth/permissionsContext";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import "@/shared/i18n";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type * as ApiModule from "./api";
import type {
  ConnectionTargetObservabilityResponse,
  LatestMetricsResponse,
  MonitoringMetricDescriptor,
} from "./api";

const apiMock = vi.hoisted(() => ({
  getConnectionTargetObservability: vi.fn(),
  getLatestMetrics: vi.fn(),
  getMetricHistory: vi.fn(),
  listMetricQueryHostOverrides: vi.fn(),
  deleteMetricQueryHostOverride: vi.fn(),
  createMetricQueryHostOverride: vi.fn(),
  updateMetricQueryHostOverride: vi.fn(),
}));

vi.mock("@/features/observability/api", async () => {
  const actual = await vi.importActual<typeof ApiModule>("@/features/observability/api");
  return {
    ...actual,
    getConnectionTargetObservability: apiMock.getConnectionTargetObservability,
    getLatestMetrics: apiMock.getLatestMetrics,
    getMetricHistory: apiMock.getMetricHistory,
    listMetricQueryHostOverrides: apiMock.listMetricQueryHostOverrides,
    deleteMetricQueryHostOverride: apiMock.deleteMetricQueryHostOverride,
    createMetricQueryHostOverride: apiMock.createMetricQueryHostOverride,
    updateMetricQueryHostOverride: apiMock.updateMetricQueryHostOverride,
  };
});

import HostMetricsPreviewSection from "./HostMetricsPreviewSection";
import { INSPECTOR_LATEST_KEY } from "./keys";
import { MonitoringDisplayPolicyContext } from "./monitoringDisplayPolicy";

const HOST = { id: "11111111-1111-1111-1111-111111111111", name: "edge-01" };

function descriptor(over: Partial<MonitoringMetricDescriptor>): MonitoringMetricDescriptor {
  return {
    name: over.name ?? "metric",
    label: over.label ?? "Metric",
    query: over.query ?? "metric_q",
    unit: null,
    value_type: "number",
    widget_type: "stat",
    source_type: "prometheus",
    query_type: "promql",
    options: {},
    show_in_list: false,
    list_render: "auto",
    ...over,
  };
}

function obsResponse(metrics: MonitoringMetricDescriptor[]): ConnectionTargetObservabilityResponse {
  return {
    groups: [],
    targets_count: 1,
    target: {
      host_address: "10.0.0.1",
      host_id: HOST.id,
      host_name: HOST.name,
      kind: "device",
      metrics,
      inspector_metrics: metrics,
      metric_sources: [{ source_type: "prometheus", source_id: null, weight: 0 } as never],
      scrapes: [],
    },
  };
}

function latestResponse(metrics: MonitoringMetricDescriptor[]): LatestMetricsResponse {
  return {
    configured: true,
    items: metrics.map((m) => ({
      metric_query_id: m.metric_query_id,
      query: m.query,
      query_type: m.query_type,
      executed_query: m.query,
      name: m.name,
      label: m.label ?? m.name,
      unit: m.unit ?? null,
      value_type: m.value_type ?? null,
      widget_type: m.widget_type ?? null,
      source_type: m.source_type ?? "prometheus",
      status: "success",
      value: {
        status: "success",
        data: { resultType: "vector", result: [{ metric: {}, value: [1, "1"] }] },
      },
      error: null,
      // Prometheus-style fixture: no source measurement clock.
      observed_at: null,
      expires_at: null,
    })),
  };
}

function Wrapper({ children }: { children: ReactNode }) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return <QueryClientProvider client={client}><AllPermissions>{children}</AllPermissions></QueryClientProvider>;
}

describe("HostMetricsPreviewSection category groups", () => {
  beforeEach(() => {
    apiMock.getConnectionTargetObservability.mockReset();
    apiMock.getLatestMetrics.mockReset();
    apiMock.getMetricHistory.mockReset();
    apiMock.getMetricHistory.mockResolvedValue({ configured: true, query: "", series: [] });
    apiMock.listMetricQueryHostOverrides.mockReset();
    apiMock.deleteMetricQueryHostOverride.mockReset();
    apiMock.createMetricQueryHostOverride.mockReset();
    apiMock.updateMetricQueryHostOverride.mockReset();
    window.localStorage.clear();
  });

  afterEach(() => {
    window.localStorage.clear();
  });

  it("does not add a success summary above four available metric rows", async () => {
    const metrics = ["CPU", "RAM", "Disk", "Load"].map((label) =>
      descriptor({ name: label, label, query: label.toLowerCase() }),
    );
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse(metrics));
    render(<Wrapper><HostMetricsPreviewSection host={HOST} kind="device" /></Wrapper>);

    for (const metric of metrics) expect(await screen.findByText(metric.label!)).toBeInTheDocument();
    expect(screen.queryByText("OK")).not.toBeInTheDocument();
    expect(screen.queryByText(/4\s*\/\s*4 metrics OK/)).not.toBeInTheDocument();
  });

  it("keeps a stale-data notice when a refresh fails after a normal sample", async () => {
    const metric = descriptor({ name: "cpu", label: "CPU", query: "cpu_q" });
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse([metric]));
    apiMock.getLatestMetrics.mockResolvedValueOnce(latestResponse([metric])).mockRejectedValue(new Error("Read failed"));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    render(
      <QueryClientProvider client={client}>
        <AllPermissions><HostMetricsPreviewSection host={HOST} kind="device" /></AllPermissions>
      </QueryClientProvider>,
    );
    expect(await screen.findByText("CPU")).toBeInTheDocument();
    await act(() => client.refetchQueries({ queryKey: [...INSPECTOR_LATEST_KEY, HOST.id] }));

    expect(await screen.findByText("Stale data")).toBeInTheDocument();
    expect(screen.getByText("CPU")).toBeInTheDocument();
    expect(screen.queryByText(/metrics OK/)).not.toBeInTheDocument();
  });

  it("copies the formatted visible metric value, not its query", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const metric = descriptor({ name: "cpu", label: "CPU", query: "cpu_q", unit: "%" });
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse([metric]));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse([metric]));
    render(<Wrapper><HostMetricsPreviewSection host={HOST} kind="device" /></Wrapper>);
    fireEvent.click(await screen.findByRole("button", { name: /copy.*CPU/i }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("1%"));
    vi.unstubAllGlobals();
  });

  it("lets a delete-only operator reach Revert without offering Save", async () => {
    const metric = descriptor({ name: "cpu", label: "CPU", query: "cpu_q", metric_query_id: "metric-query" });
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse([metric]));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse([metric]));
    apiMock.listMetricQueryHostOverrides.mockResolvedValue({ items: [{
      id: "existing-override", host_id: HOST.id, metric_query_id: "metric-query",
      label_override: "Host CPU", unit_override: null, options_override: {},
      created_at: "2026-01-01T00:00:00Z", updated_at: "2026-01-01T00:00:00Z",
    }] });
    apiMock.deleteMetricQueryHostOverride.mockResolvedValue(undefined);
    const client = new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } });
    render(<QueryClientProvider client={client}>
      <PermissionsContext.Provider value={{ roles: [], isAdmin: false,
        can: action => action === "READ" || action === "DELETE", canAny: () => false, hasRole: () => false, userId: null, scopeKey: "test:read-delete" }}>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </PermissionsContext.Provider>
    </QueryClientProvider>);
    await screen.findByText("CPU");
    fireEvent.click(await screen.findByRole("button", { name: /Override metric for this host/i }, { timeout: 1000 }));
    const revert = await screen.findByRole("button", { name: /revert/i }, { timeout: 1000 });
    expect(revert).toBeEnabled();
    expect(screen.queryByRole("button", { name: /^Save$/ })).not.toBeInTheDocument();
    fireEvent.click(revert);
    fireEvent.click(screen.getByRole("button", { name: /click again to confirm/i }));
    await waitFor(() => expect(apiMock.deleteMetricQueryHostOverride).toHaveBeenCalledTimes(1));
    expect(apiMock.createMetricQueryHostOverride).not.toHaveBeenCalled();
    expect(apiMock.updateMetricQueryHostOverride).not.toHaveBeenCalled();
  });

  it.each([
    ["profile", true, true],
    ["profile", false, false],
    ["availability", false, true],
  ] as const)("keeps the inspector separate from the availability list in %s with no-data=%s", async (presentation, showNoData, showsMissing) => {
    const valued = descriptor({ name: "cpu", label: "CPU", query: "cpu_q" });
    const missing = descriptor({ name: "mem", label: "Memory", query: "mem_q" });
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse([valued, missing]));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse([valued]));

    render(
      <MonitoringDisplayPolicyContext.Provider value={{ presentation, showNoData, summaryMetrics: null }}>
        <Wrapper><HostMetricsPreviewSection host={HOST} kind="device" /></Wrapper>
      </MonitoringDisplayPolicyContext.Provider>,
    );
    expect(await screen.findByText("CPU")).toBeInTheDocument();
    if (showsMissing) expect(screen.getByText("Memory")).toBeInTheDocument();
    else expect(screen.queryByText("Memory")).not.toBeInTheDocument();
  });

  it("keeps same-text provider and selector metrics separate in cards and requests", async () => {
    const metrics = [
      descriptor({ name: "first", label: "First metric", query: "shared", source_type: "zabbix", query_type: "zabbix_item_key", metric_query_id: "metric-first" }),
      descriptor({ name: "second", label: "Second metric", query: "shared", source_type: "zabbix", query_type: "zabbix_item_name", metric_query_id: "metric-second" }),
    ];
    const observability = obsResponse(metrics);
    observability.target.metric_sources = [{ source_type: "zabbix", source_id: null, weight: 0 } as never];
    apiMock.getConnectionTargetObservability.mockResolvedValue(observability);
    const latest = latestResponse(metrics);
    latest.items[0]!.value = { provider: "zabbix", value: "12" };
    latest.items[1]!.value = { provider: "zabbix", value: "97" };
    apiMock.getLatestMetrics.mockResolvedValue(latest);
    render(<HostMetricsPreviewSection host={HOST} />, { wrapper: Wrapper });
    expect(await screen.findByText("12")).toBeInTheDocument();
    expect(screen.getByText("97")).toBeInTheDocument();
    expect(screen.getByText("First metric")).toBeInTheDocument();
    expect(screen.getByText("Second metric")).toBeInTheDocument();
    expect(apiMock.getLatestMetrics.mock.calls[0]?.[0]).toEqual(metrics);
  });

  it("groups metrics by category, persists fold state in localStorage by kind, and restores it on remount", async () => {
    const metrics = [
      descriptor({ name: "cpu", label: "CPU", query: "cpu_q", category: "Compute" }),
      descriptor({ name: "mem", label: "Memory", query: "mem_q", category: "Compute" }),
      descriptor({ name: "net", label: "Network", query: "net_q", category: "Network" }),
    ];
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse(metrics));

    const { unmount } = render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );

    // Both groups + their metrics should be visible by default.
    expect(await screen.findByRole("button", { name: /Compute/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Network\b/, expanded: true })).toBeInTheDocument();
    expect(screen.getByText("CPU")).toBeInTheDocument();
    expect(screen.getByText("Memory")).toBeInTheDocument();
    // "Network" is both a group title and a metric label here — disambiguate
    // with a query that returns the metric row regardless of the group.
    expect(screen.getAllByText("Network").length).toBeGreaterThanOrEqual(2);

    // Collapse the Compute group. Its two metric rows must hide; the Network
    // group stays expanded.
    const computeHeader = screen.getByRole("button", { name: /Compute/ });
    expect(computeHeader).toHaveAttribute("aria-expanded", "true");
    fireEvent.click(computeHeader);
    expect(computeHeader).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByText("CPU")).not.toBeInTheDocument();
    expect(screen.queryByText("Memory")).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: /^Network\b/, expanded: true })).toBeInTheDocument();

    // The collapsed state lands in localStorage keyed by the host kind, so a
    // device inspector and a VM inspector keep separate preferences.
    const stored = JSON.parse(window.localStorage.getItem("obs:inspector:groups:device") ?? "{}");
    expect(stored).toEqual({ Compute: true });

    // Re-mount: the persisted fold state is restored.
    unmount();
    render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );
    expect(await screen.findByRole("button", { name: /Compute/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Compute/ })).toHaveAttribute(
      "aria-expanded",
      "false",
    );
    expect(screen.queryByText("CPU")).not.toBeInTheDocument();

    // A VM inspector for the same host honours its own bucket (untouched →
    // expanded by default). The previous render is still mounted; the new
    // VM tree must produce its own Compute button that is expanded even
    // though the device bucket recorded a collapse.
    render(
      <Wrapper>
        <HostMetricsPreviewSection
          host={{ id: "22222222-2222-2222-2222-222222222222", name: "vm-1" }}
          kind="vm"
        />
      </Wrapper>,
    );
    await waitFor(() =>
      expect(screen.getAllByRole("button", { name: /Compute/ }).length).toBe(2),
    );
    const [, vmComputeHeader] = screen.getAllByRole("button", { name: /Compute/ });
    expect(vmComputeHeader).toHaveAttribute("aria-expanded", "true");
  });

  it("renders the flat list (no group shell) when there is only one category", async () => {
    const metrics = [
      descriptor({ name: "cpu", label: "CPU", query: "cpu_q", category: "Compute" }),
      descriptor({ name: "mem", label: "Memory", query: "mem_q", category: "Compute" }),
    ];
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse(metrics));

    render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );

    // Metric labels render at the row level, no group header / collapse button.
    expect(await screen.findByText("CPU")).toBeInTheDocument();
    expect(screen.getByText("Memory")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Compute/ })).not.toBeInTheDocument();
  });

  it("re-syncs collapse state when the host kind changes in place (no remount)", async () => {
    const metrics = [
      descriptor({ name: "cpu", label: "CPU", query: "cpu_q", category: "Compute" }),
      descriptor({ name: "net", label: "Network", query: "net_q", category: "Network" }),
    ];
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse(metrics));
    // Seed the VM bucket with a pre-existing collapse so we can prove the
    // switch reads from the new key, not the device key.
    window.localStorage.setItem(
      "obs:inspector:groups:vm",
      JSON.stringify({ Compute: true }),
    );

    const { rerender } = render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );

    await waitFor(() =>
      expect(screen.getByRole("button", { name: /Compute/ })).toHaveAttribute(
        "aria-expanded",
        "true",
      ),
    );

    // Same instance switches from a device to a VM (e.g. selection moved).
    // The collapse state must come from the VM bucket, not the device bucket.
    rerender(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="vm" />
      </Wrapper>,
    );

    await waitFor(() =>
      expect(screen.getByRole("button", { name: /Compute/ })).toHaveAttribute(
        "aria-expanded",
        "false",
      ),
    );
  });

  it("renders the flat list when every metric is uncategorized", async () => {
    const metrics = [
      descriptor({ name: "cpu", label: "CPU", query: "cpu_q" }),
      descriptor({ name: "mem", label: "Memory", query: "mem_q", category: null }),
    ];
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse(metrics));

    render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );

    expect(await screen.findByText("CPU")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Other/ })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Прочее/ })).not.toBeInTheDocument();
  });

  it("keeps configured metrics visible in descriptor order when the source has no current value", async () => {
    const metrics = [
      descriptor({ name: "cpu", label: "CPU utilization", query: "cpu_q", metric_query_id: "metric-cpu" }),
      descriptor({ name: "agent.ping", label: "Agent ping", query: "agent_ping_q", metric_query_id: "metric-ping" }),
      descriptor({ name: "mem", label: "Memory", query: "mem_q", metric_query_id: "metric-mem" }),
    ];
    apiMock.getConnectionTargetObservability.mockResolvedValue(obsResponse(metrics));
    // The source reports samples for two of the three configured metrics only.
    apiMock.getLatestMetrics.mockResolvedValue(latestResponse([metrics[0]!, metrics[2]!]));

    render(
      <Wrapper>
        <HostMetricsPreviewSection host={HOST} kind="device" />
      </Wrapper>,
    );

    expect(await screen.findByText("CPU utilization")).toBeInTheDocument();
    const rows = screen.getAllByText(/^(CPU utilization|Agent ping|Memory)$/);
    expect(rows.map((row) => row.textContent)).toEqual(["CPU utilization", "Agent ping", "Memory"]);
    expect(screen.getByText("No data")).toBeInTheDocument();
  });
});
