import { act, fireEvent, render, screen } from "@testing-library/react";
import "@/shared/i18n";
import i18n from "@/shared/i18n";
import { describe, expect, it, vi } from "vitest";

import { HostAvailabilityIndicator } from "./HostAvailabilityIndicator";
import { resolveHostAvailability } from "./hostAvailability";
import { hostLabelMetricDescriptor } from "./hostLabelProjection";
import MetricLabel, { HostLabelStrip } from "./MetricLabel";
import type { HostLabelEntry, HostLabelMetric, HostMetricSelection } from "./api";

// A single-series Prometheus instant-query envelope, the exact shape the
// list-labels cache stores and the inspector live path returns.
function promValue(raw: string): unknown {
  return {
    status: "success",
    data: { resultType: "vector", result: [{ metric: {}, value: [1700000000, raw] }] },
  };
}

function promEmpty(): unknown {
  return { status: "success", data: { resultType: "vector", result: [] } };
}

function metric(over: Partial<HostLabelMetric>): HostLabelMetric {
  return {
    query: "q",
    value: promValue("1"),
    label: "Metric",
    unit: null,
    value_type: null,
    widget_type: null,
    list_render: "value",
    options: {},
    ...over,
  };
}

function hostEntry(over: Partial<HostLabelEntry> = {}): HostLabelEntry {
  return {
    host_id: "host-1",
    stale: false,
    metrics: [],
    alerts: [],
    alerts_stale: false,
    alerts_updated_at: null,
    ...over,
  };
}

describe("MetricLabel", () => {
  it("renders a value pill and colors a threshold-crossing percent critical", () => {
    const { container } = render(
      <MetricLabel
        metric={metric({
          label: "CPU",
          value: promValue("95"),
          unit: "%",
          value_type: "percent",
          list_render: "value",
        })}
      />,
    );
    expect(screen.getByText(/95/)).toBeInTheDocument();
    // 95% crosses the default percent critical threshold (>= 90) → negative tone.
    expect(container.querySelector(".text-status-negative")).not.toBeNull();
  });

  it("renders dot mode without a visible value but keeps an accessible summary", () => {
    render(
      <MetricLabel
        metric={metric({ label: "Up", value: promValue("1"), value_type: "state", list_render: "dot" })}
      />,
    );
    expect(screen.getByLabelText(/Up:/)).toBeInTheDocument();
    fireEvent.focus(screen.getByLabelText(/Up:/));
    expect(screen.getByRole("tooltip")).toHaveTextContent(/Up:/);
  });

  it("opens a standalone metric description on touch", () => {
    render(<MetricLabel metric={metric({ label: "CPU", value: promValue("5"), list_render: "dot" })} />);
    const trigger = screen.getByLabelText(/CPU:/);
    fireEvent.pointerDown(trigger, { pointerType: "touch" });
    expect(screen.getByRole("tooltip")).toHaveTextContent(/CPU:/);
  });

  it("uses the configured gauge range, including for non-percent columns", () => {
    render(<MetricLabel metric={metric({
      label: "Latency",
      value: promValue("30"),
      unit: "ms",
      value_type: "number",
      list_render: "gauge",
      options: { display: { range: { min: 10, max: 50 } } },
    })} />);
    const pill = screen.getByLabelText(/^Latency:/);
    expect(pill).toHaveTextContent("30");
    expect(pill.querySelector("[style]")).toHaveStyle({ width: "50%" });
  });

  it("shows an em dash when the metric has no value", () => {
    render(
      <MetricLabel
        metric={metric({ label: "CPU", value: promEmpty(), value_type: "percent", list_render: "value" })}
      />,
    );
    expect(screen.getByText("—")).toBeInTheDocument();
  });

  it("shows the metric name beside the value only when the opt-in is passed", () => {
    const value = metric({ label: "CPU", value: promValue("42"), unit: "%", list_render: "value" });
    const { rerender } = render(<MetricLabel metric={value} />);
    expect(screen.getByText("42%")).toBeInTheDocument();
    expect(screen.queryByText("CPU")).not.toBeInTheDocument();

    rerender(<MetricLabel metric={value} showLabel />);
    expect(screen.getByText("CPU")).toBeInTheDocument();
    expect(screen.getByText("42%")).toBeInTheDocument();
    expect(screen.getByLabelText("CPU: 42%")).toBeInTheDocument();
  });

  it("keeps the labelled value readable through the shared hint without a browser title", () => {
    const value = metric({ label: "CPU", value: promValue("42"), unit: "%", list_render: "value" });
    render(<MetricLabel metric={value} showLabel />);

    const pill = screen.getByLabelText("CPU: 42%");
    expect(pill.querySelector("[title]")).toBeNull();
    fireEvent.focus(pill);
    expect(screen.getByRole("tooltip")).toHaveTextContent("CPU: 42%");
  });

  it("caps visible labels and renders an overflow chip", () => {
    const metrics = [0, 1, 2, 3].map((i) =>
      metric({ query: `q${i}`, label: `M${i}`, value: promValue(`${i}`), list_render: "value" }),
    );
    render(<HostLabelStrip metrics={metrics} max={3} />);
    expect(screen.getByText("+1")).toBeInTheDocument();
  });

  it("renders nothing for an empty or missing metrics list", () => {
    const { container } = render(<HostLabelStrip metrics={[]} />);
    expect(container.firstChild).toBeNull();
  });
});

describe("HostAvailabilityIndicator", () => {
  const now = Date.parse("2026-11-22T14:30:38Z");

  function availability(over: Partial<HostLabelMetric> = {}): HostLabelMetric {
    return metric({
      metric_query_id: "selected-probe",
      query: "synthetic_reachability",
      label: "Host probe",
      value: promValue("1"),
      value_type: "state",
      semantic: "availability",
      ...over,
    });
  }

  function selection(...metrics: HostLabelMetric[]): HostMetricSelection {
    return {
      host_id: "host-1",
      configured: true,
      metrics: metrics.map(hostLabelMetricDescriptor),
      resolved_source_types: ["prometheus"],
    };
  }

  function nativePing(over: Partial<HostLabelMetric> = {}): HostLabelMetric {
    return availability({
      metric_query_id: undefined,
      query: "ping_loss_ratio[120s]",
      options: { native_ping_max_age_seconds: 120, native_ping_source_key: "ping-source" },
      value: false,
      ...over,
    });
  }

  it("renders a named dot, with no visible label or metric value", () => {
    const sample = availability();
    render(<HostAvailabilityIndicator selection={selection(sample)} entry={hostEntry({ metrics: [sample] })} showNoData />);
    const indicator = screen.getByRole("img", { name: "Host reachable" });
    expect(indicator.textContent).toBe("");
  });

  it("does not use a cached metric outside the authorized selection, even with the same query", () => {
    const sample = availability();
    const entry = hostEntry({ metrics: [availability({ metric_query_id: "different-probe" })] });
    expect(resolveHostAvailability(selection(sample), entry, now).state).toBe("unknown");
    expect(resolveHostAvailability(undefined, hostEntry({ metrics: [sample] }), now).state).toBe("unknown");
    expect(resolveHostAvailability(selection(metric({ query: "up" })), hostEntry({
      metrics: [metric({ query: "up", value_type: "state" })],
    }), now).state).toBe("unknown");
  });

  it("marks a known expired sample stale, never up or down", () => {
    const sample = availability({
      value: promValue("0"),
      observed_at: "2026-11-22T14:00:00Z",
      expires_at: "2026-11-22T14:05:00Z",
    });
    expect(resolveHostAvailability(selection(sample), hostEntry({ metrics: [sample] }), now).state).toBe("stale");
  });

  it("requires a native sample clock for the opt-in ping descriptor", () => {
    const sample = nativePing();
    render(<HostAvailabilityIndicator selection={selection(sample)} entry={hostEntry({ metrics: [sample] })} showNoData />);
    expect(screen.getByRole("img", { name: "No availability data" })).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: "Host unreachable" })).not.toBeInTheDocument();
  });

  it("does not reuse a fresh ping from the previously assigned source", () => {
    const cached = nativePing({
      observed_at: new Date(now - 10_000).toISOString(),
      expires_at: new Date(now + 110_000).toISOString(),
    });
    const selected = nativePing({ options: { native_ping_max_age_seconds: 120, native_ping_source_key: "new-source" } });
    expect(resolveHostAvailability(selection(selected), hostEntry({ metrics: [cached] }), now).state).toBe("unknown");
  });

  it("does not fall back to scrape health when the selected ping has no binding", () => {
    const scrape = availability({ query: "up", source_type: "zabbix" });
    const unbound = nativePing({ options: { native_ping_max_age_seconds: 120 } });
    const selected = { ...selection(scrape, unbound), resolved_source_types: ["zabbix"] };
    expect(resolveHostAvailability(selected, hostEntry({ metrics: [scrape] }), now).state).toBe("unknown");
  });

  it.each([[true, "Host reachable"], [false, "Host unreachable"]])(
    "expires a clocked ping with value %s without a cache update",
    (value, label) => {
      vi.useFakeTimers();
      vi.setSystemTime(now);
      try {
        const sample = nativePing({
          value,
          observed_at: new Date(now - 118_000).toISOString(),
          expires_at: new Date(now + 2_000).toISOString(),
        });
        const entry = hostEntry({ metrics: [sample] });
        const { unmount } = render(<HostAvailabilityIndicator selection={selection(sample)} entry={entry} showNoData />);
        expect(screen.getByRole("img", { name: label })).toBeInTheDocument();
        act(() => vi.advanceTimersByTime(1_999));
        expect(screen.getByRole("img", { name: label })).toBeInTheDocument();
        act(() => vi.advanceTimersByTime(1));
        expect(screen.getByRole("img", { name: "Availability data is stale" })).toBeInTheDocument();
        expect(screen.queryByRole("img", { name: label })).not.toBeInTheDocument();
        unmount();
      } finally {
        vi.useRealTimers();
      }
    },
  );

  it.each([promValue("0"), false])("keeps a real negative reading when gray dots are turned off", (value) => {
    const sample = availability({ value, observed_at: null, expires_at: null });
    render(<HostAvailabilityIndicator selection={selection(sample)} entry={hostEntry({ metrics: [sample] })} showNoData={false} />);
    expect(screen.getByRole("img", { name: "Host unreachable" })).toBeInTheDocument();
  });

  it.each([
    ["missing", {}, "No availability data"],
    ["failed read", undefined, "No availability data"],
    ["stale cache", { stale: true, metrics: [availability()] }, "Availability data is stale"],
    ["expired sample", { metrics: [availability({ observed_at: "2000-01-01T00:00:00Z", expires_at: "2000-01-01T00:01:00Z" })] }, "Availability data is stale"],
  ] satisfies [string, Partial<HostLabelEntry> | undefined, string][])("shows gray for %s only when requested", (_, data, label) => {
    const selected = selection(availability());
    const entry = data ? hostEntry(data) : undefined;
    const { rerender } = render(<HostAvailabilityIndicator selection={selected} entry={entry} showNoData />);
    expect(screen.getByRole("img", { name: label })).toBeInTheDocument();
    expect(screen.queryByRole("img", { name: /host (un)?reachable/i })).not.toBeInTheDocument();
    rerender(<HostAvailabilityIndicator selection={selected} entry={entry} showNoData={false} />);
    expect(screen.queryByRole("img")).not.toBeInTheDocument();
  });

  it("localizes each dot state for screen readers", async () => {
    await i18n.changeLanguage("ru");
    try {
      const sample = availability();
      const selected = selection(sample);
      const { rerender } = render(<HostAvailabilityIndicator selection={selected} entry={hostEntry({ metrics: [sample] })} showNoData />);
      expect(screen.getByRole("img", { name: "Доступен" })).toBeInTheDocument();
      rerender(<HostAvailabilityIndicator selection={selected} entry={hostEntry({ metrics: [availability({ value: false })] })} showNoData />);
      expect(screen.getByRole("img", { name: "Недоступен" })).toBeInTheDocument();
      rerender(<HostAvailabilityIndicator selection={selected} entry={hostEntry({ stale: true, metrics: [sample] })} showNoData />);
      expect(screen.getByRole("img", { name: "Данные о доступности устарели" })).toBeInTheDocument();
      rerender(<HostAvailabilityIndicator selection={selected} entry={hostEntry()} showNoData />);
      expect(screen.getByRole("img", { name: "Нет данных о доступности" })).toBeInTheDocument();
    } finally {
      await i18n.changeLanguage("en");
    }
  });
});
