import type {
  HostLabelEntry,
  HostLabelMetric,
  HostMetricSelection,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";
import { metricFreshness, metricKey, rawMetricValue, sourceTypesMatch } from "@/features/observability/metricHelpers";
import { hostLabelMetricDescriptor, hostLabelMetricItem } from "@/features/observability/hostLabelProjection";
import type { MonitoringSummaryMetric } from "@/shared/settings/registry";

/** Backend semantic of the canonical host up/down metric. */
export const AVAILABILITY_SEMANTIC = "availability";

export function isNativePing(descriptor: MonitoringMetricDescriptor): boolean {
  const options = descriptor.options;
  return descriptor.semantic === AVAILABILITY_SEMANTIC && descriptor.metric_query_id == null
    && options != null && typeof options === "object" && "native_ping_max_age_seconds" in options;
}

/**
 * One target's effective list metrics narrowed to descriptors the resolver
 * actually resolved a source type for, in configured display order. This is the
 * single "does this target show monitoring at all" predicate: an unconfigured
 * target and a target whose sources resolved to nothing both produce an empty
 * list. Prometheus-compatible families stay one family through
 * `sourceTypesMatch`.
 */
export function resolvedSelectedMetrics(
  selection: HostMetricSelection | undefined,
): MonitoringMetricDescriptor[] {
  if (!selection) return [];
  const resolved = selection.resolved_source_types ?? [];
  return (selection.metrics ?? []).filter((descriptor) => {
    const metricType = (descriptor.source_type ?? "prometheus").toLowerCase();
    return resolved.some((resolvedType) => sourceTypesMatch(resolvedType.toLowerCase(), metricType));
  });
}

export interface HostMonitoringMetric {
  /** Configured descriptor, in configured display order. */
  descriptor: MonitoringMetricDescriptor;
  /**
   * Cached label entry joined by the shared metric identity, or a no-value
   * stand-in when the cache does not carry this descriptor.
   */
  metric: HostLabelMetric;
}

/**
 * A selected descriptor the host-label cache does not carry (poller window, not
 * polled yet, or an out-of-date cache) has to render as that metric's no-data
 * chip, never a fabricated zero. Display fields mirror the descriptor the same
 * way the backend copies them into a cached label; the empty value drives the
 * existing `MetricLabel` no-data path.
 */
export function hostLabelMetricWithoutValue(
  descriptor: MonitoringMetricDescriptor,
): HostLabelMetric {
  return {
    metric_query_id: descriptor.metric_query_id,
    source_type: descriptor.source_type,
    query_type: descriptor.query_type,
    query: descriptor.query,
    label: descriptor.label ?? descriptor.name ?? null,
    value: null,
    unit: descriptor.unit ?? null,
    value_type: descriptor.value_type ?? null,
    widget_type: descriptor.widget_type ?? null,
    options: descriptor.options,
    list_render: descriptor.list_render,
    category: descriptor.category ?? null,
    semantic: descriptor.semantic ?? null,
  };
}

/**
 * Join configured descriptors to the host-label cache by the shared `metricKey`
 * identity, keeping the configured order. Equal query text from two sources
 * stays two entries because the persisted id, or the source-qualified
 * structural identity, differs.
 */
function indexHostLabelMetrics(entry: HostLabelEntry | undefined) {
  const cached = new Map<string, HostLabelMetric>();
  for (const metric of entry?.metrics ?? []) {
    cached.set(metricKey(hostLabelMetricDescriptor(metric)), metric);
  }
  return cached;
}

export function hostMonitoringMetrics(
  descriptors: MonitoringMetricDescriptor[],
  entry: HostLabelEntry | undefined,
): HostMonitoringMetric[] {
  const cached = indexHostLabelMetrics(entry);
  return descriptors.map((descriptor) => ({
    descriptor,
    metric: cached.get(metricKey(descriptor)) ?? hostLabelMetricWithoutValue(descriptor),
  }));
}

export function hostMonitoringSummary(
  descriptors: MonitoringMetricDescriptor[],
  entry: HostLabelEntry | undefined,
  config: MonitoringSummaryMetric[],
  now = Date.now(),
): HostMonitoringMetric[] {
  if (!entry || entry.stale || config.length === 0 || descriptors.length === 0) return [];
  const selected = new Map(descriptors.map((descriptor) => [descriptor.metric_query_id, descriptor]));
  const cached = indexHostLabelMetrics(entry);
  return config.flatMap(({ metric_query_id, label }) => {
    const descriptor = selected.get(metric_query_id);
    const metric = descriptor && cached.get(metricKey(descriptor));
    if (!descriptor || !metric) return [];
    const item = hostLabelMetricItem(metric);
    const freshness = metricFreshness(item, now);
    if (freshness === "noData" || freshness === "stale") return [];
    const value = rawMetricValue(item);
    if (value == null || (typeof value === "string" && !value.trim())) return [];
    if (typeof value === "number" && !Number.isFinite(value)) return [];
    const numeric = metric.value_type === "percent" || metric.value_type === "number" || metric.unit === "%" || metric.widget_type === "gauge";
    if (numeric && (!(typeof value === "number" || typeof value === "string") || !Number.isFinite(Number(value)))) return [];
    return [{ descriptor, metric: { ...metric, label } }];
  });
}
