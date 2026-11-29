import { describe, expect, it } from "vitest";

import type {
  HostLabelEntry,
  HostLabelMetric,
  HostMetricSelection,
  MonitoringMetricDescriptor,
} from "./api";
import {
  hostMonitoringMetrics,
  hostMonitoringSummary,
  resolvedSelectedMetrics,
} from "./hostMonitoringSelection";

function promValue(raw: string): unknown {
  return {
    status: "success",
    data: { resultType: "vector", result: [{ metric: {}, value: [1700000000, raw] }] },
  };
}

function descriptor(over: Partial<MonitoringMetricDescriptor> = {}): MonitoringMetricDescriptor {
  return {
    name: "Load",
    label: "Load",
    query: "node_load1",
    query_type: "promql",
    source_type: "prometheus",
    unit: null,
    value_type: null,
    widget_type: "stat",
    options: {},
    list_render: "value",
    show_in_list: true,
    category: null,
    semantic: null,
    ...over,
  };
}

function selection(over: Partial<HostMetricSelection> = {}): HostMetricSelection {
  return {
    host_id: "host-1",
    configured: true,
    metrics: [descriptor()],
    resolved_source_types: ["prometheus"],
    ...over,
  };
}

function labelMetric(over: Partial<HostLabelMetric> = {}): HostLabelMetric {
  return {
    query: "node_load1",
    value: promValue("0.5"),
    label: "Load",
    unit: null,
    value_type: null,
    widget_type: "stat",
    list_render: "value",
    options: {},
    ...over,
  };
}

function entry(metrics: HostLabelMetric[]): HostLabelEntry {
  return {
    host_id: "host-1",
    stale: false,
    metrics,
    alerts: [],
    alerts_stale: false,
    alerts_updated_at: null,
  };
}

describe("resolvedSelectedMetrics", () => {
  it("keeps only descriptors with a resolved source type, in saved order", () => {
    const configured = selection({
      metrics: [
        descriptor({ query: "zabbix.item", source_type: "zabbix" }),
        descriptor({ query: "node_load1" }),
      ],
      resolved_source_types: ["prometheus"],
    });
    expect(resolvedSelectedMetrics(configured).map((metric) => metric.query)).toEqual(["node_load1"]);
  });

  it("treats Prometheus-compatible source families as one family", () => {
    const configured = selection({
      metrics: [descriptor({ source_type: "victoriametrics" })],
      resolved_source_types: ["prometheus"],
    });
    expect(resolvedSelectedMetrics(configured)).toHaveLength(1);
  });

  it("returns nothing for a missing or fully unresolved selection", () => {
    expect(resolvedSelectedMetrics(undefined)).toEqual([]);
    expect(resolvedSelectedMetrics(selection({ resolved_source_types: [] }))).toEqual([]);
  });
});

it("projects only selected, displayable summary values in configured order", () => {
  const selected = [
    descriptor({ metric_query_id: "a" }),
    descriptor({ metric_query_id: "b" }),
  ];
  const cached = entry([
    labelMetric({ metric_query_id: "a", value: promValue("0") }),
    labelMetric({ metric_query_id: "b", value: promValue("NaN"), value_type: "percent" }),
    labelMetric({ metric_query_id: "c", value: promValue("42") }),
  ]);
  const config = [
    { metric_query_id: "c", label: "Hidden" },
    { metric_query_id: "b", label: "Invalid" },
    { metric_query_id: "a", label: "CPU" },
  ];
  expect(hostMonitoringSummary(selected, cached, config).map((row) => row.metric.label)).toEqual(["CPU"]);
  expect(hostMonitoringSummary(selected, { ...cached, stale: true }, config)).toEqual([]);
});

it("keeps zero and unknown native clocks but omits expired and empty samples", () => {
  const selected = [descriptor({ metric_query_id: "a" })];
  const config = [{ metric_query_id: "a", label: "Value" }];
  const project = (metric: HostLabelMetric) => hostMonitoringSummary(selected, entry([metric]), config, Date.parse("2026-01-01T01:00:00Z"));
  expect(project(labelMetric({ metric_query_id: "a", value: false }))).toHaveLength(1);
  expect(project(labelMetric({ metric_query_id: "a", value: " " }))).toHaveLength(0);
  expect(project(labelMetric({ metric_query_id: "a", value: promValue("1"), observed_at: "2026-01-01T00:00:00Z", expires_at: "2026-01-01T00:30:00Z" }))).toHaveLength(0);
  expect(project(labelMetric({ metric_query_id: "a", value: promValue("0") }))).toHaveLength(1);
});

describe("hostMonitoringMetrics identity", () => {
  it("keeps equal query text from two providers distinct by stored metric id", () => {
    const configured = selection({
      metrics: [
        descriptor({ metric_query_id: "id-zabbix", source_type: "zabbix", query_type: "zabbix_item_key" }),
        descriptor({ metric_query_id: "id-prom", source_type: "prometheus", query_type: "promql" }),
      ],
      resolved_source_types: ["zabbix", "prometheus"],
    });
    const cached = entry([
      labelMetric({ metric_query_id: "id-zabbix", source_type: "zabbix", query_type: "zabbix_item_key", value: promValue("11") }),
      labelMetric({ metric_query_id: "id-prom", source_type: "prometheus", query_type: "promql", value: promValue("22") }),
    ]);

    const rows = hostMonitoringMetrics(resolvedSelectedMetrics(configured), cached);
    expect(rows).toHaveLength(2);
    expect(rows[0]?.metric.value).toEqual(promValue("11"));
    expect(rows[1]?.metric.value).toEqual(promValue("22"));
  });

  it("does not collide id-less descriptors that differ only by source and query type", () => {
    const configured = selection({
      metrics: [
        descriptor({ name: "Load", label: "Load", source_type: "zabbix", query_type: "zabbix_item_key" }),
        descriptor({ name: "Load", label: "Load", source_type: "prometheus", query_type: "promql" }),
      ],
      resolved_source_types: ["zabbix", "prometheus"],
    });
    const cached = entry([
      labelMetric({ source_type: "zabbix", query_type: "zabbix_item_key", value: promValue("7") }),
      labelMetric({ source_type: "prometheus", query_type: "promql", value: promValue("9") }),
    ]);

    const rows = hostMonitoringMetrics(resolvedSelectedMetrics(configured), cached);
    expect(rows.map((row) => row.metric.value)).toEqual([promValue("7"), promValue("9")]);
  });

  it("projects a no-value stand-in for a descriptor the cache does not carry", () => {
    const rows = hostMonitoringMetrics(resolvedSelectedMetrics(selection()), undefined);
    expect(rows).toHaveLength(1);
    expect(rows[0]?.metric.value).toBeNull();
    expect(rows[0]?.metric.label).toBe("Load");
  });
});
