import { createContext, useContext, useMemo } from "react";

import type { EffectiveSettingDto } from "@/shared/settings/api";
import { useEffectiveSettings } from "@/shared/settings/hooks";
import {
  CONNECTIONS_MONITORING_PRESENTATION_SETTING,
  CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING,
  CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING,
  DEFAULT_MONITORING_PRESENTATION,
  DEFAULT_MONITORING_SHOW_NO_DATA,
  normalizeMonitoringPresentation,
  normalizeMonitoringShowNoData,
  normalizeMonitoringSummaryMetrics,
  type MonitoringSummaryMetric,
  type MonitoringPresentation,
} from "@/shared/settings/registry";

/**
 * Effective display policy for Connections monitoring. It is derived from the
 * instance default (`instance_value`), never from a user's effective value:
 * these settings are site policy, and an unrelated per-user override must not
 * change how every site's Connections surfaces render.
 */
export interface MonitoringDisplayPolicy {
  presentation: MonitoringPresentation;
  showNoData: boolean;
  summaryMetrics: MonitoringSummaryMetric[] | null;
}

export const DEFAULT_MONITORING_DISPLAY_POLICY: MonitoringDisplayPolicy = {
  presentation: DEFAULT_MONITORING_PRESENTATION,
  showNoData: DEFAULT_MONITORING_SHOW_NO_DATA,
  summaryMetrics: null,
};

export const MonitoringDisplayPolicyContext =
  createContext<MonitoringDisplayPolicy>(DEFAULT_MONITORING_DISPLAY_POLICY);

export function useMonitoringDisplayPolicy(): MonitoringDisplayPolicy {
  return useContext(MonitoringDisplayPolicyContext);
}

const CONNECTIONS_MONITORING_SETTING_KEYS: string[] = [
  CONNECTIONS_MONITORING_PRESENTATION_SETTING,
  CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING,
  CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING,
];

/** Pure mapping from the batched effective-settings response to the policy. */
export function monitoringDisplayPolicyFromSettings(
  settings: readonly EffectiveSettingDto[] | undefined,
): MonitoringDisplayPolicy {
  const instanceValueByKey = new Map(
    (settings ?? []).map((setting) => [setting.key, setting.instance_value]),
  );
  return {
    presentation: normalizeMonitoringPresentation(
      instanceValueByKey.get(CONNECTIONS_MONITORING_PRESENTATION_SETTING),
    ),
    showNoData: normalizeMonitoringShowNoData(
      instanceValueByKey.get(CONNECTIONS_MONITORING_SHOW_NO_DATA_SETTING),
    ),
    summaryMetrics: normalizeMonitoringSummaryMetrics(
      instanceValueByKey.get(CONNECTIONS_MONITORING_SUMMARY_METRICS_SETTING),
    ),
  };
}

/**
 * The single batched effective-settings read for the Connections workspace.
 * A failed or absent read falls back to the current presentation defaults.
 */
export function useConnectionsMonitoringDisplayPolicy(): MonitoringDisplayPolicy {
  const query = useEffectiveSettings(CONNECTIONS_MONITORING_SETTING_KEYS);
  return useMemo(() => monitoringDisplayPolicyFromSettings(query.data), [query.data]);
}
