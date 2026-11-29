import { describe, expect, it } from "vitest";

import type {
  HostLabelMetric,
  LatestMetricItem,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";
import {
  summarizeHostLabelEntry,
  summarizeHostObservability,
} from "./hostObservabilitySummary";
import { metricKey } from "./metricHelpers";

function descriptor(
  name: string,
  valueType: string,
  unit: string | null = null,
  options: unknown = {},
): MonitoringMetricDescriptor {
  return {
    name,
    label: name,
    query: name,
    unit,
    value_type: valueType,
    widget_type: "stat",
    description: null,
    source_type: "prometheus",
    query_type: "promql",
    options,
    show_in_list: false,
    list_render: "auto",
  };
}

function latest(query: string, value: string, valueType = "number"): LatestMetricItem {
  return {
    query,
    executed_query: query,
    name: query,
    label: query,
    unit: null,
    value_type: valueType,
    widget_type: "stat",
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
    observed_at: null,
    expires_at: null,
  };
}

function failed(query: string): LatestMetricItem {
  return {
    ...latest(query, "0", "state"),
    status: "error",
    value: null,
    error: "source unavailable",
  };
}

describe("summarizeHostObservability", () => {
  it("returns normal when all visible metrics have healthy values", () => {
    const metric = descriptor("up", "state", "state");

    const summary = summarizeHostObservability(
      [metric],
      new Map([[metricKey(metric), latest("up", "1", "state")]]),
      false,
    );

    expect(summary).toMatchObject({
      state: "normal",
      warning: 0,
      critical: 0,
      unknown: 0,
      total: 1,
    });
  });

  it("prioritizes critical over warning and unknown", () => {
    const metrics = [
      descriptor("cpu", "percent", "%"),
      descriptor("memory", "percent", "%"),
      descriptor("disk", "percent", "%"),
    ];

    const summary = summarizeHostObservability(
      metrics,
      new Map([
        [metricKey(metrics[0]!), latest("cpu", "91", "percent")],
        [metricKey(metrics[1]!), latest("memory", "85", "percent")],
      ]),
      false,
    );

    expect(summary).toMatchObject({
      state: "critical",
      critical: 1,
      warning: 1,
      unknown: 1,
      total: 3,
    });
  });

  it("treats latest query errors as critical", () => {
    const metric = descriptor("up", "state", "state");

    const summary = summarizeHostObservability([metric], new Map([[metricKey(metric), failed("up")]]), true);

    expect(summary).toMatchObject({
      state: "critical",
      critical: 1,
      stale: true,
    });
  });

  it("preserves distinct values and status rules for cached metrics sharing identical query text", () => {
    const query = "system.cpu.load";
    const metricOk: HostLabelMetric = {
      query,
      label: "CPU Load 1m",
      value: { provider: "zabbix", value: "0.2" },
      unit: null,
      value_type: "number",
      widget_type: "stat",
      list_render: "value",
      options: {
        display: {
          status: {
            mode: "numeric",
            direction: "higher_is_worse",
            warning: 0.8,
            critical: 0.9,
          },
        },
      },
    };
    const metricCritical: HostLabelMetric = {
      query,
      label: "CPU Load 5m",
      value: { provider: "zabbix", value: "0.95" },
      unit: null,
      value_type: "number",
      widget_type: "stat",
      list_render: "value",
      options: {
        display: {
          status: {
            mode: "numeric",
            direction: "higher_is_worse",
            warning: 0.8,
            critical: 0.9,
          },
        },
      },
    };

    const summary = summarizeHostLabelEntry({
      metrics: [metricOk, metricCritical],
      stale: false,
    });

    expect(summary).toMatchObject({
      state: "critical",
      total: 2,
      critical: 1,
      warning: 0,
      unknown: 0,
      stale: false,
    });
  });
});
