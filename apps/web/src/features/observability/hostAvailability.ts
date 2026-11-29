import type { HostLabelEntry, HostMetricSelection } from "@/features/observability/api";
import {
  hostLabelMetricDescriptor,
  hostLabelMetricItem,
} from "@/features/observability/hostLabelProjection";
import {
  metricExpiryTime,
  metricFreshness,
  metricHasValue,
  metricKey,
  metricValueSummary,
} from "@/features/observability/metricHelpers";
import { metricCardStatus } from "@/features/observability/metricDisplay";
import { AVAILABILITY_SEMANTIC, isNativePing, resolvedSelectedMetrics } from "./hostMonitoringSelection";

export type HostAvailabilityState = "up" | "down" | "unknown" | "stale";

function pingSourceKey(options: unknown): unknown {
  return options != null && typeof options === "object" && "native_ping_source_key" in options
    ? options.native_ping_source_key
    : undefined;
}

export function resolveHostAvailability(
  selection: HostMetricSelection | undefined,
  entry: Pick<HostLabelEntry, "metrics" | "stale"> | undefined,
  now: number = Date.now(),
): { state: HostAvailabilityState; recheckAt?: number } {
  const ping = selection?.metrics?.find(isNativePing);
  const selected = resolvedSelectedMetrics(selection);
  const descriptor = ping
    ? selected.find(isNativePing)
    : selected.find((candidate) => candidate.semantic === AVAILABILITY_SEMANTIC);
  if (!descriptor || !entry) return { state: "unknown" };
  const key = metricKey(descriptor);
  // The host-label cache is not the authority for which descriptor this caller may see.
  const metric = entry.metrics?.find((candidate) =>
    candidate.semantic === AVAILABILITY_SEMANTIC &&
    metricKey(hostLabelMetricDescriptor(candidate)) === key,
  );
  if (!metric) return { state: "unknown" };
  if (entry.stale) return { state: "stale" };

  const item = hostLabelMetricItem(metric);
  if (!metricHasValue(item)) return { state: "unknown" };

  const needsNativeClock = isNativePing(descriptor);
  if (needsNativeClock) {
    const sourceKey = pingSourceKey(descriptor.options);
    if (typeof sourceKey !== "string" || !sourceKey || pingSourceKey(metric.options) !== sourceKey) {
      return { state: "unknown" };
    }
  }
  const freshness = metricFreshness(item, now);
  if (freshness === "stale") return { state: "stale" };
  if (needsNativeClock && freshness !== "fresh") return { state: "unknown" };

  const summary = metricValueSummary(item, { value_type: descriptor.value_type, unit: descriptor.unit });
  const status = metricCardStatus(descriptor, item, summary);
  if (status !== "normal" && status !== "critical") return { state: "unknown" };
  return {
    state: status === "normal" ? "up" : "down",
    recheckAt: needsNativeClock ? metricExpiryTime(item) ?? undefined : undefined,
  };
}
