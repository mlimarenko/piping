import type {
  HostLabelEntry,
  LatestMetricItem,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";
import { metricCardStatus } from "./metricDisplay";
import { metricHasValue, metricKey, metricValueSummary } from "./metricHelpers";
import { hostLabelMetricDescriptor, hostLabelMetricItem } from "./hostLabelProjection";

type HostObservabilityState = "normal" | "warning" | "critical" | "unknown";

export interface HostObservabilitySummary {
  state: HostObservabilityState;
  total: number;
  warning: number;
  critical: number;
  unknown: number;
  stale: boolean;
}

function aggregateMetricStatuses(
  pairs: Array<{ descriptor: MonitoringMetricDescriptor; latest: LatestMetricItem | undefined }>,
  stale: boolean,
): HostObservabilitySummary {
  let warning = 0;
  let critical = 0;
  let unknown = 0;

  for (const { descriptor, latest } of pairs) {
    if (!latest) {
      unknown += 1;
      continue;
    }

    const status = metricCardStatus(descriptor, latest, metricValueSummary(latest, descriptor));
    if (status === "critical") {
      critical += 1;
    } else if (status === "warning") {
      warning += 1;
    } else if (!metricHasValue(latest)) {
      unknown += 1;
    }
  }

  const state: HostObservabilityState =
    critical > 0 ? "critical" : warning > 0 ? "warning" : unknown > 0 ? "unknown" : "normal";

  return {
    state,
    total: pairs.length,
    warning,
    critical,
    unknown,
    stale,
  };
}

export function summarizeHostObservability(
  metrics: MonitoringMetricDescriptor[],
  latestByMetric: Map<string, LatestMetricItem>,
  stale: boolean,
): HostObservabilitySummary {
  const pairs = metrics.map((metric) => ({
    descriptor: metric,
    latest: latestByMetric.get(metricKey(metric)),
  }));
  return aggregateMetricStatuses(pairs, stale);
}

/**
 * Rolls up the threshold state of a cached host-label entry by projecting its
 * `HostLabelMetric`s onto the descriptor/latest shape and running the same
 * status aggregation logic the inspector uses. Reused by the alert badge and
 * the hover card so the per-host status is derived in exactly one place from
 * exactly one conversion, without losing metrics that share query text across
 * different providers or selector types.
 */
export function summarizeHostLabelEntry(
  entry: Pick<HostLabelEntry, "metrics" | "stale"> | undefined,
): HostObservabilitySummary {
  const metrics = entry?.metrics ?? [];
  const pairs = metrics.map((metric) => ({
    descriptor: hostLabelMetricDescriptor(metric),
    latest: hostLabelMetricItem(metric),
  }));
  return aggregateMetricStatuses(pairs, entry?.stale ?? false);
}
