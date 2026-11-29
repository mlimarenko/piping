import type { ReactNode } from "react";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import "@/shared/i18n";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type * as ApiModule from "./api";
import type { MetricHistoryResponse, MonitoringMetricDescriptor } from "./api";

const apiMock = vi.hoisted(() => ({
  getMetricHistory: vi.fn(),
}));

vi.mock("@/features/observability/api", async () => {
  const actual = await vi.importActual<typeof ApiModule>("@/features/observability/api");
  return {
    ...actual,
    getMetricHistory: apiMock.getMetricHistory,
  };
});

import { HostObservabilityCluster, HostObservabilityHoverCard, HoverMetricCard } from "./HostObservabilityHoverCard";
import type { HostLabelEntry, HostLabelMetric } from "./api";

function promValue(raw: string): unknown {
  return {
    status: "success",
    data: { resultType: "vector", result: [{ metric: {}, value: [1700000000, raw] }] },
  };
}

function historyResponse(points: unknown[]): MetricHistoryResponse {
  return { configured: true, query: "node_load1", series: [{ labels: {}, points }] };
}

const HOST_ID = "11111111-1111-1111-1111-111111111111";

function labelMetric(over: Partial<HostLabelMetric> = {}): HostLabelMetric {
  return {
    query: "node_load1",
    value: promValue("0.5"),
    label: "Load",
    // `stat` widget — without backfill this card has no sparkline. The mini
    // trend strip is the load-bearing assertion here.
    widget_type: "stat",
    unit: null,
    value_type: null,
    list_render: "value",
    options: {},
    semantic: null,
    ...over,
  };
}

function hostEntry(metrics: HostLabelMetric[]): HostLabelEntry {
  return {
    host_id: HOST_ID,
    stale: false,
    metrics,
    alerts: [],
    alerts_stale: false,
    alerts_updated_at: null,
  };
}

function Wrapper({ children }: { children: ReactNode }) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

describe("HostObservabilityHoverCard sparkline backfill", () => {
  it("shows alert freshness in the popover surface even without metrics or alerts", async () => {
    render(<Wrapper><HostObservabilityCluster entry={{ ...hostEntry([]), alerts_stale: true, alerts_updated_at: null }} /></Wrapper>);
    const badge = screen.getByLabelText(/alert data is unavailable or out of date/i);
    expect(badge).not.toHaveAttribute("title");
    fireEvent.focus(badge);
    expect(await screen.findByText(/alert data is unavailable or out of date/i)).toBeInTheDocument();
  });
  beforeEach(() => {
    apiMock.getMetricHistory.mockReset();
  });

  it("opens metric details from a keyboard-focusable cluster outside the row and closes on blur", async () => {
    apiMock.getMetricHistory.mockResolvedValue(historyResponse([]));
    render(
      <Wrapper>
        <div data-testid="host-row" style={{ contain: "layout paint" }}>
          <HostObservabilityCluster entry={hostEntry([labelMetric()])} />
        </div>
      </Wrapper>,
    );
    const trigger = screen.getByRole("group", { name: "Metrics" });
    expect(trigger).toHaveAttribute("tabindex", "0");
    expect(screen.getByLabelText(/^Load:/)).toBeVisible();
    expect(trigger.querySelector("[title]")).toBeNull();
    expect(trigger.querySelector("[data-state]")).toBeNull();
    fireEvent.focus(trigger);

    const heading = await screen.findByText("Metrics");
    expect(screen.getByTestId("host-row")).not.toContainElement(heading);
    expect(screen.queryByRole("tooltip")).not.toBeInTheDocument();
    await waitFor(() => expect(apiMock.getMetricHistory).toHaveBeenCalled());

    fireEvent.blur(trigger);
    await waitFor(() => expect(screen.queryByText("Metrics")).not.toBeInTheDocument());
  });

  it("preserves alert hover information and removes it when a row collapses", async () => {
    const entry = {
      ...hostEntry([]),
      alerts: [{ name: "Disk space low", severity: "warning", summary: "Free space below threshold" }],
    };
    const { rerender } = render(<Wrapper><HostObservabilityCluster entry={entry} /></Wrapper>);
    fireEvent.pointerEnter(screen.getByRole("group", { name: "Active alerts" }), { pointerType: "mouse" });
    expect(await screen.findByText("Free space below threshold")).toBeInTheDocument();
    rerender(<Wrapper><div>Collapsed group</div></Wrapper>);
    expect(screen.queryByText("Free space below threshold")).not.toBeInTheDocument();
  });

  it("keeps semantic availability out of the regular metric strip", () => {
    render(
      <Wrapper>
        <HostObservabilityCluster
          entry={hostEntry([
            labelMetric({
              query: "up{job=\"node\"}",
              label: "Up",
              value: promValue("1"),
              value_type: "state",
              semantic: "availability",
            }),
            labelMetric({ query: "node_load1", label: "Load" }),
          ])}
        />
      </Wrapper>,
    );

    expect(screen.queryByLabelText(/^Up:/)).not.toBeInTheDocument();
    expect(screen.getByLabelText(/^Load:/)).toBeInTheDocument();
  });

  it("queries metric history per metric and renders the mini trend strip beneath a stat card", async () => {
    apiMock.getMetricHistory.mockResolvedValue(
      historyResponse([
        [1700000000, "0.2"],
        [1700000060, "0.4"],
        [1700000120, "0.6"],
      ]),
    );

    render(
      <Wrapper>
        <HoverMetricCard hostId={HOST_ID} metric={labelMetric({
          metric_query_id: "metric-load", source_type: "zabbix", query_type: "zabbix_item_key",
        })} stale={false} />
      </Wrapper>,
    );

    await waitFor(() => expect(apiMock.getMetricHistory).toHaveBeenCalled());
    const [targetId, descriptor] = apiMock.getMetricHistory.mock.calls[0] as [string, MonitoringMetricDescriptor];
    expect(targetId).toBe(HOST_ID);
    expect(descriptor).toMatchObject({
      query: "node_load1", metric_query_id: "metric-load", source_type: "zabbix", query_type: "zabbix_item_key",
    });

    // The mini trend strip mounts beneath the value pill — even for a `stat`
    // widget type that has no built-in sparkline body. The label is the
    // translated `observability.metric.recentValues`, so the test asserts the
    // i18n thread-through too.
    expect(await screen.findByTestId("metric-mini-trend")).toBeInTheDocument();
    expect(screen.getByTestId("metric-mini-trend")).toHaveAttribute(
      "aria-label",
      "Recent values",
    );
  });

  it("silently degrades to a value-only card when the history endpoint errors", async () => {
    apiMock.getMetricHistory.mockRejectedValue(new Error("upstream down"));

    render(
      <Wrapper>
        <HoverMetricCard hostId={HOST_ID} metric={labelMetric()} stale={false} />
      </Wrapper>,
    );

    // The metric label still renders so the card stays useful even without a
    // backfilled trend.
    expect(screen.getByText(/Load/)).toBeInTheDocument();

    // No error chip is added in the hover card path — `metric-mini-trend`
    // must not appear when history could not be loaded.
    await waitFor(() => expect(apiMock.getMetricHistory).toHaveBeenCalled());
    expect(screen.queryByTestId("metric-mini-trend")).not.toBeInTheDocument();
  });

  it("skips the trend strip when the history response carries fewer than two points", async () => {
    apiMock.getMetricHistory.mockResolvedValue(
      historyResponse([[1700000000, "0.5"]]),
    );

    render(
      <Wrapper>
        <HoverMetricCard hostId={HOST_ID} metric={labelMetric()} stale={false} />
      </Wrapper>,
    );

    await waitFor(() => expect(apiMock.getMetricHistory).toHaveBeenCalled());
    expect(screen.queryByTestId("metric-mini-trend")).not.toBeInTheDocument();
  });
});

describe("HostObservabilityHoverCard ownership", () => {
  it("releases hover ownership when the card loses its renderable detail", async () => {
    apiMock.getMetricHistory.mockResolvedValue(historyResponse([]));
    const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    const card = (metric: string | null, query: string) => (
      <HostObservabilityHoverCard
        entry={metric ? hostEntry([labelMetric({ label: metric, query })]) : hostEntry([])}
      >
        <span>{query}</span>
      </HostObservabilityHoverCard>
    );
    const view = (first: string | null) => (
      <QueryClientProvider client={client}>
        {card(first, "a")}
        {card("B", "b")}
      </QueryClientProvider>
    );

    const { rerender } = render(view("A"));
    const [first] = screen.getAllByRole("group", { name: "Metrics" });
    fireEvent.pointerEnter(first!, { pointerType: "mouse", clientX: 10, clientY: 10 });
    await waitFor(() =>
      expect(document.querySelector('[data-slot="hover-card-content"]')?.textContent).toContain("A"),
    );

    rerender(view(null));
    await waitFor(() =>
      expect(document.querySelector('[data-slot="hover-card-content"]')).toBeNull(),
    );

    const [second] = screen.getAllByRole("group", { name: "Metrics" });
    fireEvent.pointerEnter(second!, { pointerType: "mouse", clientX: 10, clientY: 10 });
    await waitFor(() =>
      expect(document.querySelector('[data-slot="hover-card-content"]')?.textContent).toContain("B"),
    );
  });
});
