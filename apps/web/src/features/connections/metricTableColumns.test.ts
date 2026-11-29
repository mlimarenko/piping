import { fireEvent, render, screen } from "@testing-library/react";
import type { ReactElement } from "react";
import { describe, expect, it } from "vitest";
import type { HostLabelEntry, HostLabelMetric } from "@/features/observability/api";
import { connectionMetricTable, filterAndSortConnectionMetrics } from "./metricTableColumns";

const targets = [{ id: "a" }, { id: "b" }, { id: "c" }, { id: "d" }];
const copy = { missing: "No data", unnamed: "Unnamed metric", reserved: ["Status"] };

function metric(id: string, value: unknown, label = "Latency", unit = "мс"): HostLabelMetric & { metric_query_id: string } {
  return { metric_query_id: id, query: "same-expression", label, unit, value, options: {}, list_render: "value" };
}

function entry(id: string, metrics: HostLabelMetric[], stale = false): HostLabelEntry {
  return { host_id: id, metrics, stale, alerts: [], alerts_stale: false, alerts_updated_at: null };
}

describe("metric columns in the connection targets table", () => {
  it("sorts numbers, including zero, before slicing the full result; missing and stale samples come last", () => {
    const entries = new Map([
      ["a", entry("a", [metric("latency", "100")])],
      ["b", entry("b", [metric("latency", 0)])],
      ["c", entry("c", [metric("latency", 9)])],
      ["d", entry("d", [metric("latency", 200)], true)],
    ]);
    const { columns, metrics } = connectionMetricTable(targets, entries, copy);
    const key = columns[0]!.key;
    expect(filterAndSortConnectionMetrics(targets, metrics, {}, { key, dir: "asc" }).slice(0, 2))
      .toEqual([targets[1], targets[2]]);
    expect(filterAndSortConnectionMetrics(targets, metrics, {}, { key, dir: "desc" }))
      .toEqual([targets[0], targets[2], targets[1], targets[3]]);
  });

  it("filters by displayed values or missing data without merging distinct metric IDs", () => {
    const entries = new Map([
      ["a", entry("a", [metric("one", 9), metric("two", 9, "Latency", "%"), metric("three", true, "Status", "state")])],
      ["b", entry("b", [metric("one", 8)])],
      ["c", entry("c", [metric("one", null)])],
    ]);
    const { columns, metrics } = connectionMetricTable(targets, entries, copy);
    expect(columns.map((column) => column.key)).toEqual(["metric:one", "metric:two", "metric:three"]);
    expect(columns.map((column) => column.label)).toEqual(["Latency", "Latency (%)", "Status (state)"]);
    const options = columns[0]?.filterOptions ?? [];
    const found = options.find((value) => value.label === "9 мс");
    const missing = options.find((value) => value.label === "No data");
    expect(missing?.count).toBe(2);
    expect(filterAndSortConnectionMetrics(targets, metrics, { "metric:one": [found!.value] }, null))
      .toEqual([targets[0]]);
    expect(filterAndSortConnectionMetrics(targets, metrics, { "metric:one": [missing!.value] }, null))
      .toEqual([targets[2], targets[3]]);
  });

  it("shows the missing-data hint without a browser title or an extra tab stop", () => {
    const entries = new Map([["a", entry("a", [metric("latency", "100")])]]);
    const { columns } = connectionMetricTable(targets, entries, copy);
    render(columns[0]!.render!(targets[1]!) as ReactElement);

    const cell = screen.getByText("\u2013");
    expect(cell).not.toHaveAttribute("title");
    expect(cell).not.toHaveAttribute("tabindex");
    fireEvent.focus(cell);
    expect(screen.getByRole("tooltip")).toHaveTextContent("No data");
  });
});
