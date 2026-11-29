import { useState, type ReactNode } from "react";
import { act, renderHook, waitFor } from "@testing-library/react";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { beforeEach, describe, expect, it, vi } from "vitest";

import type { MetricHistoryResponse, MonitoringMetricDescriptor } from "@/features/observability/api";
import {
  mapHistorySeriesToPoints,
  useMetricHistory,
  useMetricHistorySeries,
} from "@/features/observability/useMetricHistory";

const apiMock = vi.hoisted(() => ({
  getMetricHistory: vi.fn(),
}));

vi.mock("@/features/observability/api", () => ({
  getMetricHistory: apiMock.getMetricHistory,
}));

function historyResponse(points: unknown[]): MetricHistoryResponse {
  return {
    configured: true,
    query: "up",
    series: [{ labels: {}, points }],
  };
}

function Wrapper({ children }: { children: ReactNode }) {
  const [client] = useState(() => new QueryClient({ defaultOptions: { queries: { retry: false } } }));
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

function metric(query = "up", id = "metric-1"): MonitoringMetricDescriptor {
  return {
    metric_query_id: id, name: "metric", query, source_type: "prometheus", query_type: "promql",
    value_type: "number", options: {}, show_in_list: false, list_render: "auto",
  };
}

describe("mapHistorySeriesToPoints", () => {
  it("maps the first series' tuples into numeric sparkline points", () => {
    const points = mapHistorySeriesToPoints([
      { labels: {}, points: [[1700000000, "1.5"], [1700000060, "2.5"]] },
      { labels: {}, points: [[1700000000, "9"]] },
    ]);
    expect(points).toEqual([
      { timestamp: 1700000000, value: 1.5 },
      { timestamp: 1700000060, value: 2.5 },
    ]);
  });

  it("drops malformed or non-numeric entries", () => {
    const points = mapHistorySeriesToPoints([
      {
        labels: {},
        points: [
          [1700000000, "1"],
          [1700000060, "NaN"],
          [1700000120],
          "bogus",
          [1700000180, "3"],
        ],
      },
    ]);
    expect(points).toEqual([
      { timestamp: 1700000000, value: 1 },
      { timestamp: 1700000180, value: 3 },
    ]);
  });

  it("returns an empty array when there is no series", () => {
    expect(mapHistorySeriesToPoints(undefined)).toEqual([]);
    expect(mapHistorySeriesToPoints([])).toEqual([]);
  });
});

describe("useMetricHistory", () => {
  beforeEach(() => {
    apiMock.getMetricHistory.mockReset();
  });

  it("fetches history and exposes mapped points", async () => {
    apiMock.getMetricHistory.mockResolvedValue(
      historyResponse([
        [1700000000, "10"],
        [1700000060, "20"],
      ]),
    );

    const { result } = renderHook(
      () => useMetricHistory("target-1", metric(), { rangeSeconds: 3600, step: 60 }),
      { wrapper: Wrapper },
    );

    await waitFor(() => expect(result.current.isPending).toBe(false));

    expect(result.current.points).toEqual([
      { timestamp: 1700000000, value: 10 },
      { timestamp: 1700000060, value: 20 },
    ]);
    expect(apiMock.getMetricHistory).toHaveBeenCalledTimes(1);
    const call = apiMock.getMetricHistory.mock.calls[0] ?? [];
    const [targetId, requestedMetric, start, end, step] = call as [string, MonitoringMetricDescriptor, number, number, number?];
    expect(targetId).toBe("target-1");
    expect(requestedMetric).toMatchObject({ query: "up", metric_query_id: "metric-1" });
    expect(step).toBe(60);
    expect(end - start).toBe(3600);
  });

  it("does not fetch when disabled or missing identifiers", () => {
    renderHook(
      () => useMetricHistory("target-1", metric(), { rangeSeconds: 3600, enabled: false }),
      { wrapper: Wrapper },
    );
    renderHook(() => useMetricHistory(undefined, metric(), { rangeSeconds: 3600 }), { wrapper: Wrapper });
    renderHook(() => useMetricHistory("target-1", undefined, { rangeSeconds: 3600 }), { wrapper: Wrapper });

    expect(apiMock.getMetricHistory).not.toHaveBeenCalled();
  });

  it("does not show another metric's history while a same-text identity is loading", async () => {
    let resolve!: (response: MetricHistoryResponse) => void;
    const pending = new Promise<MetricHistoryResponse>((done) => { resolve = done; });
    apiMock.getMetricHistory.mockResolvedValueOnce(historyResponse([[1700000000, "10"]]))
      .mockReturnValueOnce(pending);
    const { result, rerender } = renderHook(
      ({ descriptor }) => useMetricHistory("target-1", descriptor, { rangeSeconds: 3600 }),
      { wrapper: Wrapper, initialProps: { descriptor: metric("shared", "metric-first") } },
    );
    await waitFor(() => expect(result.current.points[0]?.value).toBe(10));
    rerender({ descriptor: metric("shared", "metric-second") });
    expect(result.current.points).toEqual([]);
    expect(result.current.isPending).toBe(true);
    await act(async () => {
      resolve(historyResponse([[1700000000, "90"]]));
      await pending;
    });
    await waitFor(() => expect(result.current.points[0]?.value).toBe(90));
    expect(apiMock.getMetricHistory.mock.calls[1]?.[1]).toMatchObject({ metric_query_id: "metric-second" });
  });
});

describe("useMetricHistorySeries", () => {
  beforeEach(() => {
    apiMock.getMetricHistory.mockReset();
  });

  it("backfills the last hour at 60s step and exposes just the points", async () => {
    apiMock.getMetricHistory.mockResolvedValue(
      historyResponse([
        [1700000000, "0.1"],
        [1700000060, "0.2"],
        [1700000120, "0.3"],
      ]),
    );

    const { result } = renderHook(
      () => useMetricHistorySeries("host-9", metric("rate(node_cpu_seconds_total[5m])")),
      { wrapper: Wrapper },
    );

    await waitFor(() => expect(result.current.length).toBeGreaterThan(0));
    const [targetId, requestedMetric, start, end, step] = apiMock.getMetricHistory.mock.calls[0] as [
      string,
      MonitoringMetricDescriptor,
      number,
      number,
      number?,
    ];
    expect(targetId).toBe("host-9");
    expect(requestedMetric.query).toBe("rate(node_cpu_seconds_total[5m])");
    expect(end - start).toBe(3600);
    expect(step).toBe(60);
    expect(result.current).toEqual([
      { timestamp: 1700000000, value: 0.1 },
      { timestamp: 1700000060, value: 0.2 },
      { timestamp: 1700000120, value: 0.3 },
    ]);
  });
});
