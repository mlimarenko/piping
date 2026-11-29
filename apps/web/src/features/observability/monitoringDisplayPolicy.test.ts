import { describe, expect, it } from "vitest";

import type { EffectiveSettingDto } from "@/shared/settings/api";
import {
  CONNECTIONS_MONITORING_PRESENTATION_SETTING,
  CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING,
  CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING,
  normalizeMonitoringSummaryMetrics,
} from "@/shared/settings/registry";
import { monitoringDisplayPolicyFromSettings } from "./monitoringDisplayPolicy";

function setting(
  key: string,
  instance_value: unknown,
  value: unknown = null,
): EffectiveSettingDto {
  return {
    key,
    value,
    source: "user",
    user_value: value,
    instance_value,
  };
}

describe("monitoringDisplayPolicyFromSettings", () => {
  it("reads the instance default and never the effective user override", () => {
    const policy = monitoringDisplayPolicyFromSettings([
      setting(CONNECTIONS_MONITORING_PRESENTATION_SETTING, "availability", "profile"),
      setting(CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING, false, true),
    ]);

    expect(policy).toEqual({ presentation: "availability", showNoData: false, summaryMetrics: null });
  });

  it("preserves profile and show-no-data for an unset instance default", () => {
    expect(monitoringDisplayPolicyFromSettings([])).toEqual({
      presentation: "profile",
      showNoData: true,
      summaryMetrics: null,
    });
  });

  it("falls back to the safe default for malformed values", () => {
    expect(monitoringDisplayPolicyFromSettings([
      setting(CONNECTIONS_MONITORING_PRESENTATION_SETTING, "unexpected"),
      setting(CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING, "not-a-boolean"),
    ])).toEqual({ presentation: "profile", showNoData: true, summaryMetrics: null });
  });
  it("uses only the instance summary and normalizes invalid entries", () => {
    expect(monitoringDisplayPolicyFromSettings([
      setting(CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING, [], [{ metric_query_id: "user", label: "User" }]),
    ]).summaryMetrics).toEqual([]);
    expect(normalizeMonitoringSummaryMetrics([{ metric_query_id: " a ", label: " A " }, null, { metric_query_id: "a", label: "duplicate" }, { metric_query_id: "", label: "x" }])).toEqual([{ metric_query_id: "a", label: "A" }]);
    expect(normalizeMonitoringSummaryMetrics({})).toBeNull();
  });
});
