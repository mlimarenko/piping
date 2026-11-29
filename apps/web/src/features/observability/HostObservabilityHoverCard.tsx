import { useEffect, useRef, useState, type FocusEvent as ReactFocusEvent, type PointerEvent as ReactPointerEvent, type ReactNode } from "react";
import { useTranslation } from "react-i18next";

import type {
  HostLabelEntry,
  HostLabelMetric,
  MonitoringMetricDescriptor,
} from "@/features/observability/api";
import {
  HoverCard,
  HoverCardContent,
  HoverCardTrigger,
} from "@/shared/ui-primitives/hover-card";
import { useHoverCardTransit } from "@/shared/ui-primitives/hover-card-transit";
import MetricWidgetCard from "./MetricWidgetCard";
import { HostLabelStrip, RichObservabilityContext } from "./MetricLabel";
import {
  hostLabelMetricDescriptor,
  hostLabelMetricItem,
} from "./hostLabelProjection";
import { AVAILABILITY_SEMANTIC, hostMonitoringMetrics, type HostMonitoringMetric } from "./hostMonitoringSelection";
import { metricHasValue, metricKey } from "./metricHelpers";
import { DEFAULT_MONITORING_SHOW_NO_DATA } from "@/shared/settings/registry";
import AlertBadge from "./AlertBadge";
import { HostAlertList } from "./HostAlertList";
import { useMetricHistorySeries } from "./useMetricHistory";
import { cn } from "@/shared/lib/utils";

/**
 * Per-metric row inside the hover card. Pulls a 1-hour mini-history (60s step,
 * cached by `useMetricHistorySeries`'s bucketed-by-minute key) so stat/badge/
 * gauge widgets get a recent trend strip beneath the value; sparkline widgets
 * keep their existing body sparkline (the `MetricWidgetCard` `variant="card"`
 * path threads the `series` through whichever body the widget renders, so
 * there is no double trend). Table/log widgets render no trend strip.
 *
 * Request budget: one `/monitoring/history` request fires per metric per
 * hover-open. The bucketed-by-minute cache key lets neighbouring renders that
 * land in the *same* minute share one cache entry, but the bucket rotates
 * each minute so a hover re-opened across the boundary refetches. The
 * 400 ms `openDelay` on the popover (see below) keeps a quick scan-by from
 * fanning out N requests per host.
 *
 * Hover cards unmount on close, so the query naturally only stays alive while
 * the popover is open. Empty/error silently degrades to the existing
 * value-only card (no error chip in the hover card — quiet).
 *
 * Exported so the test suite can drive the real component end-to-end without
 * having to script Radix HoverCard open events through JSDOM.
 */
export function HoverMetricCard({
  hostId,
  metric,
  stale,
}: {
  hostId: string;
  metric: HostLabelMetric;
  stale: boolean;
}) {
  const { t } = useTranslation();
  const descriptor = hostLabelMetricDescriptor(metric);
  const series = useMetricHistorySeries(hostId, descriptor);
  return (
    <MetricWidgetCard
      metric={descriptor}
      latest={hostLabelMetricItem(metric)}
      stale={stale}
      variant="card"
      series={series.length >= 2 ? series : undefined}
      sparklineLabel={t("observability.metric.recentValues")}
    />
  );
}

interface HostObservabilityHoverCardProps {
  entry: HostLabelEntry | undefined;
  /**
   * Selected list metrics in configured order. When present the detail list is
   * these descriptors joined to the same cached entry, instead of every cached
   * label metric — Connections shows exactly what the target selected.
   */
  selectedMetrics?: MonitoringMetricDescriptor[];
  projectedRows?: HostMonitoringMetric[];
  /** Keep cards for selected metrics without a value. */
  showNoData?: boolean;
  /**
   * Classes for the focusable inline anchor. The base keeps only the visual
   * affordance; the display/layout utility comes from here so a caller can lay
   * the metric cells out (grid or wrapping flex) instead of fighting it.
   */
  anchorClassName?: string;
  /** The inline cluster (label strip + alert badge) used as the hover anchor. */
  children: ReactNode;
}

/**
 * A hover popover may only open while its anchor is still the pointer's target.
 * Radix cancels the open delay on `pointerleave`, but a surface that appears
 * under a stationary pointer (the inspector a row activation opens) covers the
 * anchor without sending one, so the delayed open would land above that
 * surface and swallow its clicks. Hit-testing the last pointer position tells
 * the truth in that case. A null hit (a point no longer over any element, as
 * after a resize) is a miss, not proof that the anchor is under the pointer.
 * Without layout (jsdom) there is nothing to test.
 */
function pointerLeftAnchor(
  anchor: HTMLElement | null,
  point: { x: number; y: number } | null,
): boolean {
  if (!anchor || !point || typeof document.elementFromPoint !== "function") return false;
  const target = document.elementFromPoint(point.x, point.y);
  return target === null || !anchor.contains(target);
}

/**
 * Keyboard focus opens the detail on its own and must not be judged by the
 * pointer position or by a hover session a pointer activation ended. The
 * browser says which modality produced the focus: a focus still inside the
 * press that caused it is a pointer focus, an actually focused anchor reports
 * it through `:focus-visible`, and an engine that cannot answer (jsdom fires
 * `focus` without focusing the node) keeps the keyboard reading.
 */
function isKeyboardFocus(anchor: HTMLElement, pointerPressed: boolean): boolean {
  if (pointerPressed) return false;
  try {
    if (anchor.ownerDocument.activeElement === anchor) return anchor.matches(":focus-visible");
  } catch {
    return true;
  }
  return true;
}

/**
 * Hover/focus popover anchored to the inline observability cluster of a
 * Connections host row/tile. Shows the host's list-label metrics as richer
 * `MetricWidgetCard` items plus its active alerts. Radix HoverCard opens only
 * on hover/focus and does not capture click, so the underlying row selection
 * and the existing QuickAccess hover-intent (which fires on the row's
 * `onPointerEnter`) are untouched. Renders the children unwrapped when there is
 * no metric detail or alert to show, so non-monitored hosts get no empty
 * popover.
 *
 * The open state is owned here so a primary activation of the row the cluster
 * sits in ends the hover session: it closes the popover at once and refuses the
 * delayed open Radix would otherwise still schedule, keeping the detail off the
 * inspector that activation opens. That refusal is scoped to pointer-origin
 * opens: a later keyboard focus is an intentional request and opens normally.
 */
export const HostObservabilityHoverCard = ({
  entry,
  selectedMetrics,
  projectedRows,
  showNoData = DEFAULT_MONITORING_SHOW_NO_DATA,
  anchorClassName,
  children,
}: HostObservabilityHoverCardProps) => {
  const { t } = useTranslation();
  const [open, setOpen] = useState(false);
  const anchorRef = useRef<HTMLSpanElement | null>(null);
  const contentRef = useRef<HTMLDivElement | null>(null);
  const hoverPointRef = useRef<{ x: number; y: number } | null>(null);
  /** The row activation was produced by a pointer; only a pointer hover obeys it. */
  const activatedRef = useRef(false);
  /** The pending open was requested by hover, so the pointer state governs it. */
  const pointerOriginRef = useRef(false);
  /** A pointer press is in flight, so a focus it causes is not keyboard focus. */
  const pointerPressRef = useRef(false);
  const transit = useHoverCardTransit({
    open,
    setOpen,
    anchorRef,
    contentRef,
    allowOpen: () =>
      !pointerOriginRef.current ||
      !(activatedRef.current || pointerLeftAnchor(anchorRef.current, hoverPointRef.current)),
    isKeyboardRequest: () => !pointerOriginRef.current,
  });

  const isSummary = projectedRows !== undefined;
  const displayMetrics = isSummary ? [] : (entry?.metrics ?? []).filter((metric) => metric.semantic !== AVAILABILITY_SEMANTIC);
  const selected = selectedMetrics ?? [];
  const selectedRows = selected.length > 0 ? hostMonitoringMetrics(selected, entry) : [];
  const valuesTrusted = entry !== undefined && !entry.stale;
  const withValue = (metric: HostLabelMetric) =>
    valuesTrusted && metricHasValue(hostLabelMetricItem(metric));
  const visibleSelectedRows = projectedRows ?? (showNoData
    ? selectedRows
    : selectedRows.filter((row) => withValue(row.metric)));
  const visibleDisplayMetrics = showNoData
    ? displayMetrics
    : displayMetrics.filter(withValue);
  const alerts = isSummary ? [] : entry?.alerts ?? [];
  const usingSelection = isSummary || selected.length > 0;
  const detailRows = usingSelection ? visibleSelectedRows : visibleDisplayMetrics;
  const hasMetricDetail = entry?.host_id ? detailRows.length > 0 : false;
  const closeHoverCard = transit.close;

  // Keep the surface unavailable exactly when it has nothing to show, and
  // release the hover ownership it may still hold while the component stays
  // mounted (entry lost its detail or its last alert).
  useEffect(() => {
    if (!hasMetricDetail && alerts.length === 0) closeHoverCard();
  }, [alerts.length, closeHoverCard, hasMetricDetail]);

  if (!hasMetricDetail && alerts.length === 0) {
    return <>{children}</>;
  }

  // The cluster lives inside the row's own click target, so a pointerdown here
  // is a primary activation of the row: end the hover session before the
  // inspector it opens takes the surface.
  const endHoverSession = () => {
    activatedRef.current = true;
    pointerOriginRef.current = true;
    pointerPressRef.current = true;
    transit.close();
  };

  const trackPointer = (event: ReactPointerEvent<HTMLSpanElement>) => {
    hoverPointRef.current = { x: event.clientX, y: event.clientY };
    transit.trackPointer(event);
  };

  const handleFocus = (event: ReactFocusEvent<HTMLSpanElement>) => {
    if (!isKeyboardFocus(event.currentTarget, pointerPressRef.current)) return;
    activatedRef.current = false;
    pointerOriginRef.current = false;
    transit.noteKeyboard();
  };

  // 400 ms openDelay (up from the Radix default ~250 ms) so a quick scan
  // across rows does not fan out one `/monitoring/history` request per
  // metric per row. The mini-history rate budget is documented on
  // `HoverMetricCard` above.
  return (
    <RichObservabilityContext.Provider value><HoverCard open={open} onOpenChange={transit.onOpenChange} openDelay={400} closeDelay={120}>
      <HoverCardTrigger asChild>
        <span
          ref={anchorRef}
          role="group"
          tabIndex={0}
          aria-label={[
            hasMetricDetail ? t("observability.hover.metrics") : null,
            alerts.length > 0 ? t("observability.hover.alerts") : null,
          ].filter(Boolean).join(" · ")}
          className={cn(
            "rounded-sm outline-none focus-visible:ring-2 focus-visible:ring-ring",
            anchorClassName ?? "inline-flex min-w-0 items-center gap-1",
          )}
          onPointerEnter={(event) => {
            activatedRef.current = false;
            pointerOriginRef.current = true;
            trackPointer(event);
          }}
          onPointerMove={trackPointer}
          onPointerLeave={() => {
            hoverPointRef.current = null;
            pointerPressRef.current = false;
          }}
          onPointerDown={endHoverSession}
          onPointerUp={() => { pointerPressRef.current = false; }}
          onPointerCancel={() => { pointerPressRef.current = false; }}
          onFocus={handleFocus}
          onBlur={() => transit.noteFocusLost()}
        >
          {children}
        </span>
      </HoverCardTrigger>
      <HoverCardContent
        ref={contentRef}
        align="start"
        className="flex max-h-[var(--radix-hover-card-content-available-height)] w-80 max-w-[calc(100vw-1rem)] flex-col gap-2 overflow-y-auto"
        // Portal events still bubble through React to the surrounding row.
        onClick={(event) => event.stopPropagation()}
      >
        {!isSummary && <HostAlertList entry={entry} />}

        {entry?.host_id && hasMetricDetail && (
          <div className="space-y-1.5">
            <div className="text-xs font-medium text-muted-foreground">
              {t("observability.hover.metrics", { defaultValue: "Metrics" })}
            </div>
            <div className="space-y-1.5">
              {/* Selected descriptors keep their configured order and identity
                  when the target's configuration read drives the list. The
                  legacy path (no selection) keeps listing the cached labels.
                  Host id is hoisted into the conditional above so the strict
                  contract — `useMetricHistorySeries` needs a real id — stays
                  visible at the render site. */}
              {usingSelection
                ? visibleSelectedRows.map((row) => (
                  <HoverMetricCard
                    key={metricKey(row.descriptor)}
                    hostId={entry.host_id}
                    metric={row.metric}
                    stale={entry.stale ?? false}
                  />
                ))
                : visibleDisplayMetrics.map((metric, index) => (
                  <HoverMetricCard
                    key={`${metric.query}:${index}`}
                    hostId={entry.host_id}
                    metric={metric}
                    stale={entry.stale ?? false}
                  />
                ))}
            </div>
          </div>
        )}
      </HoverCardContent>
    </HoverCard></RichObservabilityContext.Provider>
  );
};

interface HostObservabilityClusterProps {
  entry: HostLabelEntry | undefined;
  /** Forwarded to `HostLabelStrip` to cap inline labels per layout density. */
  maxLabels?: number;
  /** Additional classes for the inline wrapper. */
  className?: string;
}

/**
 * The inline observability cluster kept for the Inventory page: the compact
 * metric-label strip plus the alert badge, wrapped in the hover card so the
 * richer metric/alert popover is available on hover or focus. Connections
 * renders `HostMonitoringCluster` instead, because its monitoring presence is
 * decided by the target's configuration read rather than by cache presence.
 */
export const HostObservabilityCluster = ({
  entry,
  maxLabels,
  className,
}: HostObservabilityClusterProps) => {
  if (!entry || (!entry.alerts_stale && (entry.metrics?.length ?? 0) === 0 && (entry.alerts?.length ?? 0) === 0)) {
    return null;
  }
  return (
    <span className={cn("inline-flex items-center gap-1 transition-opacity", className)}>
      <HostObservabilityHoverCard entry={entry}>
        <HostLabelStrip
          metrics={entry.metrics?.filter((metric) => metric.semantic !== AVAILABILITY_SEMANTIC)}
          max={maxLabels}
        />
        <AlertBadge
          alerts={entry.alerts}
          metrics={entry.metrics?.filter((metric) => metric.semantic !== AVAILABILITY_SEMANTIC)}
          stale={entry.stale}
          alertsStale={entry.alerts_stale}
        />
      </HostObservabilityHoverCard>
    </span>
  );
};
