import { act, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import "@/shared/i18n";

import type {
  LatestMetricItem,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";
import MetricWidgetCard from "./MetricWidgetCard";

function descriptor(overrides: Partial<MonitoringMetricDescriptor> = {}): MonitoringMetricDescriptor {
  return {
    name: "network_rx",
    label: "Network RX",
    query: "rate(node_network_receive_bytes_total[5m])",
    unit: "B/s",
    value_type: "number",
    widget_type: "sparkline",
    description: "Receive throughput",
    source_type: "prometheus",
    query_type: "promql",
    options: {},
    show_in_list: false,
    list_render: "auto",
    ...overrides,
  };
}

function latest(value: string): LatestMetricItem {
  return {
    query: "rate(node_network_receive_bytes_total[5m])",
    executed_query: "rate(node_network_receive_bytes_total[5m])",
    name: "network_rx",
    label: "Network RX",
    unit: "B/s",
    value_type: "number",
    widget_type: "sparkline",
    source_type: "prometheus",
    status: "success",
    value: {
      status: "success",
      data: {
        resultType: "vector",
        result: [{ metric: {}, value: [1, value] }],
      },
    },
    error: null,
    // The Prometheus instant-query envelope carries no native sample clock.
    observed_at: null,
    expires_at: null,
  };
}

describe("MetricWidgetCard", () => {
  it("keeps error status legible on an opaque neutral surface", () => {
    const { container } = render(
      <MetricWidgetCard
        metric={descriptor()}
        latest={{ ...latest("0"), status: "error", error: "Unavailable" }}
      />,
    );

    expect(container.firstElementChild).toHaveClass("bg-card", "border-border");
    expect(container.firstElementChild?.className).not.toMatch(/gradient|shadow/);
    expect(container.querySelector(".bg-status-negative")).toBeInTheDocument();
    expect(screen.getByText("Unavailable")).toBeInTheDocument();
  });

  it("renders optional sparkline history with the compact current value", () => {
    const { container } = render(
      <MetricWidgetCard
        metric={descriptor()}
        latest={latest("2048")}
        series={[
          { timestamp: 1, value: 1024 },
          { timestamp: 2, value: 2048 },
          { timestamp: 3, value: 1536 },
        ]}
      />,
    );

    expect(screen.getByText("Network RX")).toBeInTheDocument();
    expect(screen.getByText("2 KiB/s")).toBeInTheDocument();
    expect(screen.getByRole("img", { name: "Recent values" })).toBeInTheDocument();
    expect(container.querySelector("[data-testid='metric-sparkline-line']")).toHaveAttribute(
      "d",
      expect.stringContaining("L"),
    );
    expect(screen.queryByText("Instant value only")).not.toBeInTheDocument();
  });

  it.each(["card", "row"] as const)("does not invent a %s trend from an instant or missing sample", (variant) => {
    const props = { variant, metric: descriptor() };
    const { rerender } = render(<MetricWidgetCard {...props} latest={latest("2048")} />);
    expect(screen.getByText("2 KiB/s")).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: "Recent values" })).not.toBeInTheDocument();
    rerender(<MetricWidgetCard {...props} latest={{ ...latest(""), value: null }} />);
    expect(screen.getByText("—")).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: "Recent values" })).not.toBeInTheDocument();
  });

  it("labels a threshold warning, not a normal value", () => {
    const metric = descriptor({ value_type: "percent", unit: "%", widget_type: "gauge" });
    const percent = (value: string) => ({ ...latest(value), value_type: "percent", unit: "%" });
    const { rerender } = render(<MetricWidgetCard metric={metric} latest={percent("42")} />);

    expect(screen.getByText("42%")).toBeInTheDocument();
    expect(screen.queryByText("OK")).not.toBeInTheDocument();

    rerender(<MetricWidgetCard metric={metric} latest={percent("85")} />);
    expect(screen.getByText("85%")).toBeInTheDocument();
    expect(screen.getByText("Warning")).toBeInTheDocument();
  });
});

const NOW = Date.now();

function clocked(
  value: string | null,
  observedSecondsAgo: number | null,
  policySeconds = 300,
  base = NOW,
): LatestMetricItem {
  const baseItem = latest(value ?? "");
  if (observedSecondsAgo === null) return baseItem;
  return {
    ...baseItem,
    observed_at: new Date(base - observedSecondsAgo * 1_000).toISOString(),
    expires_at: new Date(base - observedSecondsAgo * 1_000 + policySeconds * 1_000).toISOString(),
  };
}

describe("MetricWidgetCard sample metadata", () => {
  it("shows the observation time without a redundant fresh label", () => {
    render(<MetricWidgetCard metric={descriptor()} latest={clocked("2048", 20)} variant="row" />);

    expect(screen.queryByText("Fresh")).not.toBeInTheDocument();
    expect(screen.getByText("2 KiB/s")).toBeInTheDocument();
    expect(document.querySelector("time")).toHaveAttribute(
      "dateTime",
      new Date(NOW - 20_000).toISOString(),
    );
  });

  it("reports stale once the source policy window has passed", () => {
    render(<MetricWidgetCard metric={descriptor()} latest={clocked("2048", 600)} variant="row" />);

    expect(screen.getByText("Stale")).toBeInTheDocument();
  });

  it.each(["card", "row"] as const)("keeps an unclocked value without a metadata line in a %s", (variant) => {
    const { container } = render(
      <MetricWidgetCard metric={descriptor()} latest={latest("2048")} variant={variant} />,
    );

    expect(screen.getByText("2 KiB/s")).toBeInTheDocument();
    expect(container.querySelector("[data-testid='metric-sample-metadata']")).toBeNull();
    expect(container.querySelector("time")).toBeNull();
  });

  it("shows a valid observation time even when the source has no expiry policy", () => {
    const sample = { ...clocked("2048", 20), expires_at: null };
    const { container } = render(<MetricWidgetCard metric={descriptor()} latest={sample} variant="row" />);

    expect(container.querySelector("time")).toHaveAttribute("dateTime", sample.observed_at);
    expect(screen.queryByText("Freshness unknown")).not.toBeInTheDocument();
    expect(screen.queryByText("Stale")).not.toBeInTheDocument();
  });

  it("keeps freshness independent of the cache stale flag", () => {
    const { container, unmount } = render(
      <MetricWidgetCard metric={descriptor()} latest={clocked("2048", 20)} variant="row" stale />,
    );
    expect(container.querySelector("time")).not.toBeNull();
    expect(screen.queryByText("Stale")).not.toBeInTheDocument();
    unmount();

    render(<MetricWidgetCard metric={descriptor()} latest={clocked("2048", 600)} variant="row" stale={false} />);
    expect(screen.getByText("Stale")).toBeInTheDocument();
  });

  it("renders missing data as a dash and states no data", () => {
    render(<MetricWidgetCard metric={descriptor()} variant="row" />);

    expect(screen.getByText("—")).toBeInTheDocument();
    expect(screen.getByText("No data")).toBeInTheDocument();
  });

  it("keeps a real zero as a value", () => {
    render(<MetricWidgetCard metric={descriptor()} latest={clocked("0", 20)} variant="row" />);

    expect(screen.getByText("0 B/s")).toBeInTheDocument();
    expect(screen.queryByText("—")).not.toBeInTheDocument();
  });

  it("adds a stale warning when a mounted sample passes expiry", () => {
    vi.useFakeTimers();
    const fakeBase = Date.now() + 120_000;
    vi.setSystemTime(fakeBase);
    try {
      const item = clocked("2048", 298, 300, fakeBase);
      render(<MetricWidgetCard metric={descriptor()} latest={item} variant="row" />);
      expect(screen.queryByText("Stale")).not.toBeInTheDocument();

      act(() => {
        vi.advanceTimersByTime(5_000);
      });
      expect(screen.getByText("Stale")).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it("leaves the card's existing No data chip as the only no-data statement", () => {
    const { container } = render(<MetricWidgetCard metric={descriptor()} />);

    expect(screen.getByText("No data")).toBeInTheDocument();
    expect(container.querySelector("[data-testid='metric-sample-metadata']")).toBeNull();
  });
});
