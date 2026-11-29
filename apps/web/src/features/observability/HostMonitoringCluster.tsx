import { useMemo } from "react";

import type {
  HostLabelEntry,
  HostMetricSelection,
} from "@/features/observability/api";
import { cn } from "@/shared/lib/utils";
import AlertBadge from "./AlertBadge";
import { HostObservabilityHoverCard } from "./HostObservabilityHoverCard";
import { hostLabelMetricItem } from "./hostLabelProjection";
import MetricLabel from "./MetricLabel";
import { metricHasValue, metricKey } from "./metricHelpers";
import {
  AVAILABILITY_SEMANTIC,
  isNativePing,
  hostLabelMetricWithoutValue,
  hostMonitoringMetrics,
  hostMonitoringSummary,
  resolvedSelectedMetrics,
} from "./hostMonitoringSelection";
import { useMonitoringDisplayPolicy } from "./monitoringDisplayPolicy";

export interface HostMonitoringClusterProps {
  /** Effective monitoring configuration for the target; absent means "show nothing". */
  selection: HostMetricSelection | undefined;
  /** Cached value/freshness entry for the target, from the host-labels read. */
  entry: HostLabelEntry | undefined;
  /** Layout density only: the presented metrics are identical in every variant. */
  variant: "table" | "tree" | "card";
  className?: string;
}

// The metric cells are laid out by whichever node actually contains them: the
// hover anchor when the card renders, the wrapper below when there is no entry
// to anchor a popover to. Variants change density and containment only and
// never cap the number of metrics.
const CELLS_CLASS: Record<HostMonitoringClusterProps["variant"], string> = {
  table: "flex max-h-24 w-full min-w-0 flex-wrap items-center gap-1 overflow-y-auto pr-1",
  tree: "flex max-h-40 w-full min-w-0 flex-wrap items-center gap-1 overflow-y-auto pr-1",
  card: "grid max-h-48 w-full min-w-0 grid-cols-2 gap-x-2 gap-y-1 overflow-y-auto pr-1",
};

const OUTER_CLASS = "inline-flex w-full min-w-0 transition-opacity";

/**
 * The profile view of monitoring in Connections rows, tree nodes and cards.
 * The target's effective configuration decides whether anything is shown at
 * all; a target with no resolved selected metric renders nothing, so an
 * unconfigured host no longer looks like a broken monitored one. Values, units,
 * freshness and tooltips stay owned by `MetricLabel`, `MetricWidgetCard`,
 * `AlertBadge` and the shared hover card.
 */
export const HostMonitoringCluster = ({
  selection,
  entry,
  variant,
  className,
}: HostMonitoringClusterProps) => {
  const { presentation, showNoData, summaryMetrics } = useMonitoringDisplayPolicy();
  const resolved = useMemo(
    () => presentation === "profile" ? resolvedSelectedMetrics(selection).filter((metric) => !isNativePing(metric)) : [],
    [presentation, selection],
  );
  const valuesTrusted = entry !== undefined && !entry.stale;
  const summaryMode = summaryMetrics !== null;
  const visibleRows = useMemo(() => {
    if (resolved.length === 0) return [];
    if (summaryMetrics !== null) return hostMonitoringSummary(resolved, entry, summaryMetrics);
    const rows = hostMonitoringMetrics(resolved, entry);
    return showNoData ? rows : rows.filter((row) => valuesTrusted && metricHasValue(hostLabelMetricItem(row.metric)));
  }, [entry, resolved, showNoData, summaryMetrics, valuesTrusted]);

  // No resolved selected metric means no monitoring presentation at all —
  // including the alert badge: the host-labels read reports `alerts_stale`
  // for every uncached/unconfigured target, so a badge here would rebuild the
  // old noise on hosts that are not monitored.
  if (resolved.length === 0) return null;
  if (summaryMode && visibleRows.length === 0) return null;

  const alertMetrics = summaryMode ? undefined : entry?.metrics?.filter((metric) => metric.semantic !== AVAILABILITY_SEMANTIC);

  const cells = (
    <>
      {visibleRows.map((row) => {
        const presented = valuesTrusted ? row.metric : hostLabelMetricWithoutValue(row.descriptor);
        return <MetricLabel key={metricKey(row.descriptor)} metric={presented} showLabel />;
      })}
      {!summaryMode && <AlertBadge
        alerts={entry?.alerts}
        metrics={alertMetrics}
        stale={entry?.stale}
        alertsStale={entry?.alerts_stale}
      />}
    </>
  );

  return (
    <span className={cn(OUTER_CLASS, className)}>
      {entry ? (
        <HostObservabilityHoverCard
          entry={entry}
          selectedMetrics={summaryMode ? undefined : resolved}
          projectedRows={summaryMode ? visibleRows : undefined}
          showNoData={showNoData}
          anchorClassName={CELLS_CLASS[variant]}
        >
          {cells}
        </HostObservabilityHoverCard>
      ) : (
        // No cached entry means the hover card renders its children unwrapped,
        // so the wrapper takes over as the node holding the metric cells.
        <span className={CELLS_CLASS[variant]}>{cells}</span>
      )}
    </span>
  );
};

export default HostMonitoringCluster;
