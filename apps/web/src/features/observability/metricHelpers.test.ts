import { describe, expect, it } from "vitest";

import type { LatestMetricItem, MonitoringMetricDescriptor } from "@/features/observability/api";
import {
  groupMetricsByCategory,
  mergeMetricSampleSeries,
  metricExpiryTime,
  metricFreshness,
  metricHasValue,
  metricKey,
  metricObservationTime,
  metricRequestKey,
  metricValueSummary,
  UNCATEGORIZED_CATEGORY_KEY,
} from "./metricHelpers";

function descriptor(over: Partial<MonitoringMetricDescriptor>): MonitoringMetricDescriptor {
  return {
    name: "m",
    label: "M",
    query: "q",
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

describe("metricKey", () => {
  it("preserves persistent identity across presentation changes", () => {
    const metric = descriptor({ metric_query_id: "metric-1" });
    const renamed = { ...metric, name: "renamed", label: "Edited" };
    expect(metricKey(metric)).toBe(metricKey(renamed));
    expect(metricKey(metric)).not.toBe(metricKey({ ...metric, metric_query_id: "metric-2" }));
    expect(metricRequestKey(metric)).not.toBe(metricRequestKey({ ...metric, query: "another query" }));
  });

  it("does not merge expressions from different providers or Zabbix selectors", () => {
    const metric = descriptor({ query: "shared" });
    const key = { ...metric, source_type: "zabbix", query_type: "zabbix_item_key" };
    expect(metricKey(metric)).not.toBe(metricKey(key));
    expect(metricKey(key)).not.toBe(metricKey({ ...key, query_type: "zabbix_item_name" }));
    expect(metricKey({ ...metric, name: "a:b", query: "c" }))
      .not.toBe(metricKey({ ...metric, name: "a", query: "b:c" }));
  });
});

describe("groupMetricsByCategory", () => {
  it("buckets named categories in first-seen order and pins uncategorized last", () => {
    const groups = groupMetricsByCategory(
      [
        descriptor({ name: "a", category: "Compute" }),
        descriptor({ name: "b", category: null }),
        descriptor({ name: "c", category: "Compute" }),
        descriptor({ name: "d", category: "Network" }),
        descriptor({ name: "e" }),
      ],
      "Other",
    );

    expect(groups).toHaveLength(3);
    const [compute, network, uncategorized] = groups;
    expect(compute).toMatchObject({ key: "Compute", title: "Compute" });
    expect(compute?.metrics.map((m) => m.name)).toEqual(["a", "c"]);
    expect(network).toMatchObject({ key: "Network", title: "Network" });
    expect(network?.metrics.map((m) => m.name)).toEqual(["d"]);
    expect(uncategorized).toMatchObject({ key: UNCATEGORIZED_CATEGORY_KEY, title: "Other" });
    expect(uncategorized?.metrics.map((m) => m.name)).toEqual(["b", "e"]);
  });

  it("returns a single uncategorized bucket when no metric carries a category", () => {
    const groups = groupMetricsByCategory(
      [descriptor({ name: "a" }), descriptor({ name: "b", category: "   " })],
      "Other",
    );
    expect(groups).toHaveLength(1);
    expect(groups[0]?.key).toBe(UNCATEGORIZED_CATEGORY_KEY);
  });
});

function prometheusLatest(value: string | null, overrides: Partial<LatestMetricItem> = {}): LatestMetricItem {
  return {
    query: "metric",
    executed_query: "metric",
    name: "metric",
    label: "Metric",
    unit: null,
    value_type: "number",
    widget_type: "stat",
    source_type: "prometheus",
    status: "success",
    value: {
      status: "success",
      data: {
        resultType: "vector",
        result: value === null ? [] : [{ metric: {}, value: [1, value] }],
      },
    },
    error: null,
    // Prometheus instant queries carry no source measurement clock.
    observed_at: null,
    expires_at: null,
    ...overrides,
  };
}

describe("metric helpers", () => {
  it("formats byte rates with human-readable units", () => {
    const item = prometheusLatest("547705.7");

    expect(metricHasValue(item)).toBe(true);
    expect(metricValueSummary(item, { value_type: "number", unit: "B/s" })).toBe("535 KiB/s");
  });

  it("formats duration units when the query value type is automatic", () => {
    const item = prometheusLatest("3358800", { value_type: "auto", unit: "s" });

    expect(metricValueSummary(item)).toBe("38d 21h");
  });

  it.each([
    ["30", "number", "ms", "30 ms"],
    ["30", "duration", "ms", "30 ms"],
    ["0.183", "auto", "s", "183 ms"],
  ])("preserves subsecond precision for %s (%s, %s)", (raw, valueType, unit, expected) => {
    expect(metricValueSummary(prometheusLatest(raw), { value_type: valueType, unit })).toBe(expected);
  });

  it("treats empty Prometheus vectors as missing data", () => {
    const item = prometheusLatest(null);

    expect(metricHasValue(item)).toBe(false);
    expect(metricValueSummary(item, { value_type: "number", unit: "B/s" })).toBe("—");
  });
});

type SampleClock = { observed_at?: unknown; expires_at?: unknown };

// The clock fields are deliberately `unknown` here: the invalid-metadata cases
// feed numbers, bare dates and null through the same builder.
function clocked(value: string | null, clock: SampleClock): LatestMetricItem {
  return { ...prometheusLatest(value), ...clock } as LatestMetricItem;
}

const NOW = Date.parse("2026-11-15T08:00:00Z");

describe("metric sample clock", () => {
  it("reads native observation and expiry from the API fields", () => {
    const item = clocked("1", {
      observed_at: "2026-11-15T07:59:50Z",
      expires_at: "2026-11-15T08:04:50Z",
    });

    expect(metricObservationTime(item)).toBe(Date.parse("2026-11-15T07:59:50Z"));
    expect(metricExpiryTime(item)).toBe(Date.parse("2026-11-15T08:04:50Z"));
  });

  it("accepts RFC3339 offsets and fractional seconds", () => {
    const item = clocked("1", {
      observed_at: "2026-11-15T08:59:50.123456789+01:00",
      expires_at: "2026-11-15T09:04:50+01:00",
    });

    expect(metricObservationTime(item)).toBe(Date.parse("2026-11-15T07:59:50.123Z"));
    expect(metricFreshness(item, NOW)).toBe("fresh");
  });

  it("reports fresh only while inside the source policy window", () => {
    const fresh = clocked("1", {
      observed_at: "2026-11-15T07:59:50Z",
      expires_at: "2026-11-15T08:04:50Z",
    });
    expect(metricFreshness(fresh, NOW)).toBe("fresh");

    const expired = clocked("1", {
      observed_at: "2026-11-15T07:50:00Z",
      expires_at: "2026-11-15T07:55:00Z",
    });
    expect(metricFreshness(expired, NOW)).toBe("stale");
    expect(metricFreshness(expired, Date.parse("2026-11-15T07:55:00Z"))).toBe("stale");
  });

  it("never promotes missing, future or inconsistent metadata to fresh", () => {
    expect(metricFreshness(clocked("1", {}), NOW)).toBe("unknown");
    expect(metricFreshness(clocked("1", { observed_at: "2026-11-15T07:59:50Z" }), NOW)).toBe("unknown");
    expect(metricFreshness(clocked("1", { expires_at: "2026-11-15T08:04:50Z" }), NOW)).toBe("unknown");
    expect(
      metricFreshness(
        clocked("1", {
          observed_at: "2026-11-15T08:00:10Z",
          expires_at: "2026-11-15T08:05:10Z",
        }),
        NOW,
      ),
    ).toBe("unknown");
    expect(
      metricFreshness(
        clocked("1", {
          observed_at: "2026-11-15T08:00:00Z",
          expires_at: "2026-11-15T07:59:00Z",
        }),
        NOW,
      ),
    ).toBe("unknown");
  });

  it("rejects metadata that is not an absolute timestamp", () => {
    for (const observed_at of ["2026-11-15T08:00:00", "2026-11-15", "not-a-date", 1_764_000_000, null]) {
      expect(metricObservationTime(clocked("1", { observed_at }))).toBeNull();
      expect(
        metricFreshness(clocked("1", { observed_at, expires_at: "2026-11-15T08:05:00Z" }), NOW),
      ).toBe("unknown");
    }
  });

  it("reports no data instead of zero when the source has no value", () => {
    expect(metricFreshness(clocked(null, { observed_at: "2026-11-15T07:59:50Z", expires_at: "2026-11-15T08:04:50Z" }), NOW)).toBe("noData");
    expect(
      metricFreshness(
        { ...prometheusLatest("1"), status: "error", error: "Unavailable" },
        NOW,
      ),
    ).toBe("noData");
  });

  it("keeps a real zero as a fresh value", () => {
    const zero = clocked("0", {
      observed_at: "2026-11-15T07:59:50Z",
      expires_at: "2026-11-15T08:04:50Z",
    });

    expect(metricHasValue(zero)).toBe(true);
    expect(metricValueSummary(zero)).toBe("0");
    expect(metricFreshness(zero, NOW)).toBe("fresh");
  });
});

describe("mergeMetricSampleSeries", () => {
  const metric = descriptor({ name: "net", label: "Net", query: "net_q", metric_query_id: "metric-net" });

  function sample(value: string, clock: SampleClock): LatestMetricItem {
    return {
      ...prometheusLatest(value),
      metric_query_id: "metric-net",
      query: "net_q",
      ...clock,
    } as LatestMetricItem;
  }

  it("dedups by the native observation clock, not the poll time", () => {
    const item = sample("5", { observed_at: "2026-11-15T07:59:50Z" });
    const first = mergeMetricSampleSeries({ previous: {}, items: [item], metrics: [metric], now: NOW });
    const second = mergeMetricSampleSeries({ previous: first, items: [item], metrics: [metric], now: NOW + 5_000 });

    expect(first[metricKey(metric)]).toEqual([{ timestamp: Date.parse("2026-11-15T07:59:50Z"), value: 5 }]);
    expect(second).toBe(first);
  });

  it("skips samples without a native clock and future timestamps", () => {
    const noClock = sample("5", {});
    const future = sample("6", { observed_at: "2026-11-15T08:00:30Z" });

    expect(mergeMetricSampleSeries({ previous: {}, items: [noClock], metrics: [metric], now: NOW })).toEqual({});
    expect(mergeMetricSampleSeries({ previous: {}, items: [future], metrics: [metric], now: NOW })).toEqual({});
  });

  it("retains distinct clocks in order, capped at the retained window", () => {
    let series: Record<string, Array<{ timestamp: number; value: number }>> = {};
    for (let index = 0; index < 70; index += 1) {
      series = mergeMetricSampleSeries({
        previous: series,
        items: [sample(String(index), { observed_at: new Date(NOW - (70 - index) * 1_000).toISOString() })],
        metrics: [metric],
        now: NOW,
      });
    }
    const retained = series[metricKey(metric)] ?? [];

    expect(retained).toHaveLength(60);
    expect(retained[0]?.timestamp).toBe(NOW - 60_000);
    expect(retained.at(-1)).toEqual({ timestamp: NOW - 1_000, value: 69 });
  });

  it("drops series whose descriptor left the selection", () => {
    const item = sample("5", { observed_at: "2026-11-15T07:59:50Z" });
    const retained = mergeMetricSampleSeries({ previous: {}, items: [item], metrics: [metric], now: NOW });

    expect(mergeMetricSampleSeries({ previous: retained, items: [item], metrics: [], now: NOW })).toEqual({});
  });

  it("prunes departed descriptors on an empty poll but keeps active history", () => {
    const departed = descriptor({ name: "old", label: "Old", query: "old_q", metric_query_id: "metric-old" });
    const active = sample("5", { observed_at: "2026-11-15T07:59:50Z" });
    const departedItem = { ...active, metric_query_id: "metric-old", query: "old_q" };
    let retained = mergeMetricSampleSeries({
      previous: {},
      items: [active, departedItem],
      metrics: [metric, departed],
      now: NOW,
    });
    expect(Object.keys(retained)).toHaveLength(2);

    // The selected host/metric set shrank and this poll returned no items at all.
    retained = mergeMetricSampleSeries({ previous: retained, items: [], metrics: [metric], now: NOW });

    expect(Object.keys(retained)).toEqual([metricKey(metric)]);
    expect(retained[metricKey(metric)]).toEqual([
      { timestamp: Date.parse("2026-11-15T07:59:50Z"), value: 5 },
    ]);
  });

  it("ignores native clocks that are not newer than the newest retained point", () => {
    const first = mergeMetricSampleSeries({
      previous: {},
      items: [sample("5", { observed_at: "2026-11-15T07:59:55Z" })],
      metrics: [metric],
      now: NOW,
    });

    // A late sample from before the newest point must not run the line backwards.
    const backwards = mergeMetricSampleSeries({
      previous: first,
      items: [sample("9", { observed_at: "2026-11-15T07:59:50Z" })],
      metrics: [metric],
      now: NOW,
    });
    expect(backwards).toBe(first);

    // The same native clock is not rewritten with a later value.
    const repeated = mergeMetricSampleSeries({
      previous: first,
      items: [sample("11", { observed_at: "2026-11-15T07:59:55Z" })],
      metrics: [metric],
      now: NOW,
    });
    expect(repeated).toBe(first);
    expect(repeated[metricKey(metric)]).toEqual([
      { timestamp: Date.parse("2026-11-15T07:59:55Z"), value: 5 },
    ]);
  });
});
