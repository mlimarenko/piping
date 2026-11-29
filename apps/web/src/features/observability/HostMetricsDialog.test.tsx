import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";
import "@/shared/i18n";
import { INSPECTOR_LATEST_KEY, INSPECTOR_PREVIEW_KEY } from "./keys";

const api = vi.hoisted(() => ({
  getConnectionTargetObservability: vi.fn(),
  getLatestMetrics: vi.fn(),
}));
vi.mock("@/features/observability/api", () => api);
vi.mock("@/features/observability/MetricHistoryChart", () => ({
  default: () => <div>History chart</div>,
}));

import HostMetricsDialog from "./HostMetricsDialog";
import { metricRequestKey } from "./metricHelpers";

const host = { id: "host-1", name: "edge-01" };
const cpu = { name: "cpu", label: "CPU", query: "cpu_q", source_type: "prometheus", value_type: "number", options: {} };
const disk = { name: "disk", label: "Disk", query: "disk_q", source_type: "prometheus", value_type: "number", options: {} };
const response = {
  targets_count: 0,
  groups: [],
  target: { metrics: [cpu, disk], inspector_metrics: [cpu], scrapes: [],
    metric_sources: [{ source_type: "prometheus" }] },
};
const latest = (query: string, value: string) => ({
  configured: true,
  items: [{
    ...(query === "cpu_q" ? cpu : disk),
    query,
    value,
    status: "success",
    error: null,
  }],
});

describe("HostMetricsDialog", () => {
  beforeEach(() => {
    api.getConnectionTargetObservability.mockReset();
    api.getLatestMetrics.mockReset();
  });

  it("shows cached inspector values immediately, then loads only the selected additional metric", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    client.setQueryData([...INSPECTOR_PREVIEW_KEY, host.id], response);
    client.setQueryData([...INSPECTOR_LATEST_KEY, host.id, metricRequestKey(cpu)], latest("cpu_q", "42"));
    api.getLatestMetrics.mockResolvedValue(latest("disk_q", "7"));
    render(<QueryClientProvider client={client}>
      <HostMetricsDialog host={host} open onOpenChange={() => {}} />
    </QueryClientProvider>);

    expect(screen.getByText("CPU")).toBeInTheDocument();
    expect(screen.getByText("42")).toBeInTheDocument();
    expect(screen.getByText("Disk")).toBeInTheDocument();
    expect(api.getLatestMetrics).not.toHaveBeenCalled();
    expect(api.getConnectionTargetObservability).not.toHaveBeenCalled();
    expect(screen.queryByText("cpu_q")).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: /Disk/ }));
    expect(await screen.findByText("disk_q")).toBeInTheDocument();
    expect(await screen.findByText("7")).toBeInTheDocument();
    expect(screen.getByText("History chart")).toBeInTheDocument();
    expect(api.getLatestMetrics).toHaveBeenCalledTimes(1);
    expect(api.getLatestMetrics.mock.calls[0]?.[0]).toEqual([disk]);
  });

  it("loads the default subset without cache and refreshes it on demand", async () => {
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    api.getConnectionTargetObservability.mockResolvedValue(response);
    api.getLatestMetrics.mockResolvedValue(latest("cpu_q", "42"));
    render(<QueryClientProvider client={client}>
      <HostMetricsDialog host={host} open onOpenChange={() => {}} />
    </QueryClientProvider>);
    expect(await screen.findByText("42")).toBeInTheDocument();
    expect(api.getLatestMetrics.mock.calls[0]?.[0]).toEqual([cpu]);
    fireEvent.click(screen.getByRole("button", { name: /refresh/i }));
    await waitFor(() => expect(api.getLatestMetrics).toHaveBeenCalledTimes(2));
  });
});
