import type { QueryClient } from "@tanstack/react-query";

/**
 * Canonical TanStack Query keys for the observability feature. Centralised so
 * dialogs and screens invalidate the same cache entries, and so dialog files
 * can stay component-only (react-refresh/only-export-components).
 */
export const PRESETS_KEY = ["observability", "presets"] as const;
export const PROFILE_ASSIGNMENTS_KEY = ["observability", "profile-assignments"] as const;
export const PROFILES_KEY = ["observability", "profiles"] as const;
export const QUERY_SOURCES_KEY = ["observability", "query-sources"] as const;
export const METRIC_QUERIES_KEY = ["observability", "metric-queries"] as const;
export const METRIC_SETS_KEY = ["observability", "metric-sets"] as const;
export const QUERY_SOURCE_ASSIGNMENTS_KEY = ["observability", "query-source-assignments"] as const;
export const METRIC_SET_ASSIGNMENTS_KEY = ["observability", "metric-set-assignments"] as const;
export const ALERT_SOURCES_KEY = ["observability", "alert-sources"] as const;
export const ALERT_SOURCE_ASSIGNMENTS_KEY = ["observability", "alert-source-assignments"] as const;
export const STATIC_TARGET_GROUPS_KEY = ["observability", "static-target-groups"] as const;
export const EXPORTERS_KEY = ["observability", "exporters"] as const;
export const staticTargetGroupKey = (id: string) =>
  ["observability", "static-target-groups", "detail", id] as const;
export const INSPECTOR_PREVIEW_KEY = ["observability", "connection-target", "inspector-preview"] as const;
export const INSPECTOR_LATEST_KEY = ["observability", "connection-target", "inspector-latest"] as const;
/** Effective per-target list selection read by every Connections view. */
export const HOST_METRIC_SELECTIONS_KEY = ["monitoring", "host-selections"] as const;
/** Fleet/object coverage read model; invalidated by every assignment change. */
export const COVERAGE_KEY = ["observability", "monitoring-coverage"] as const;
/** `GET /api/v1/monitoring/sd/preview` page the UI shows next to coverage. */
export const SERVICE_DISCOVERY_PREVIEW_KEY = ["observability", "service-discovery-preview"] as const;
/** Inventory-matched target rules; the complete read is cached under `[..., "all"]`. */
export const TARGET_RULES_KEY = ["observability", "target-rules"] as const;

export function invalidateInspectorMetricCaches(queryClient: QueryClient): void {
  void queryClient.invalidateQueries({ queryKey: INSPECTOR_PREVIEW_KEY });
  void queryClient.invalidateQueries({ queryKey: INSPECTOR_LATEST_KEY });
  void queryClient.invalidateQueries({ queryKey: HOST_METRIC_SELECTIONS_KEY });
}

export async function invalidateMonitoringProfileCaches(queryClient: QueryClient): Promise<void> {
  await Promise.all([PROFILES_KEY, PROFILE_ASSIGNMENTS_KEY, COVERAGE_KEY, SERVICE_DISCOVERY_PREVIEW_KEY, HOST_METRIC_SELECTIONS_KEY]
    .map(queryKey => queryClient.invalidateQueries({ queryKey })));
}

/**
 * Every cache a target-rule write changes.
 *
 * The rule list itself, the coverage read model that reports rule-derived
 * targets, and the service-discovery preview built from the same read model.
 * Profile caches are unaffected: rule children live in their own table and a
 * rule stores profile ids, not profile rows.
 */
export async function invalidateMonitoringTargetRuleCaches(
  queryClient: QueryClient,
): Promise<void> {
  await Promise.all([TARGET_RULES_KEY, COVERAGE_KEY, SERVICE_DISCOVERY_PREVIEW_KEY, HOST_METRIC_SELECTIONS_KEY]
    .map(queryKey => queryClient.invalidateQueries({ queryKey })));
}
