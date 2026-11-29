import { useMemo, useRef, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { useTranslation } from "react-i18next";
import { Activity, AlertTriangle, ChevronDown, Gauge, LineChart, Loader2, RefreshCw } from "lucide-react";

import EmptyState from "@/shared/ui-shared/EmptyState";
import { Button } from "@/shared/ui-primitives/button";
import {
  Dialog,
  DialogContent,
  DialogHeader,
  DialogTitle,
} from "@/shared/ui-primitives/dialog";
import {
  getConnectionTargetObservability,
  getLatestMetrics,
  type MonitoringMetricDescriptor,
} from "@/features/observability/api";
import { filterMetricsWithResolvedSources, metricKey, metricRequestKey } from "@/features/observability/metricHelpers";
import MetricHistoryChart from "@/features/observability/MetricHistoryChart";
import MetricWidgetCard from "@/features/observability/MetricWidgetCard";
import { INSPECTOR_LATEST_KEY, INSPECTOR_PREVIEW_KEY } from "./keys";
import { cn } from "@/shared/lib/utils";

interface HostRef {
  id: string;
  name?: string;
}

interface HostMetricsDialogProps {
  host: HostRef | null;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}

const EMPTY_METRICS: MonitoringMetricDescriptor[] = [];

const HostMetricsDialog = ({ host, open, onOpenChange }: HostMetricsDialogProps) => {
  const { t } = useTranslation();
  const [expandedMetric, setExpandedMetric] = useState<string | null>(null);
  const expandedScopeRef = useRef<string | null>(null);
  const expandedScope = open ? (host?.id ?? null) : null;
  if (expandedScopeRef.current !== expandedScope) {
    expandedScopeRef.current = expandedScope;
    if (expandedMetric !== null) setExpandedMetric(null);
  }

  const observabilityQuery = useQuery({
    queryKey: [...INSPECTOR_PREVIEW_KEY, host?.id],
    queryFn: ({ signal }) => getConnectionTargetObservability(host?.id ?? "", undefined, signal),
    enabled: open && !!host?.id,
    refetchOnMount: false,
  });
  const metrics = observabilityQuery.data?.target.metrics ?? EMPTY_METRICS;
  const inspectorMetrics = observabilityQuery.data?.target.inspector_metrics ?? EMPTY_METRICS;
  const metricSources = useMemo(
    () => observabilityQuery.data?.target.metric_sources ?? [],
    [observabilityQuery.data],
  );
  const latestMetrics = useMemo(
    () => filterMetricsWithResolvedSources(inspectorMetrics, metricSources),
    [inspectorMetrics, metricSources],
  );
  const latestMetricKeys = useMemo(() => new Set(latestMetrics.map(metricKey)), [latestMetrics]);
  const latestQuery = useQuery({
    queryKey: [...INSPECTOR_LATEST_KEY, host?.id, latestMetrics.map(metricRequestKey).join("\n")],
    queryFn: ({ signal }) => getLatestMetrics(latestMetrics, host?.id, signal),
    enabled: open && !!host?.id && latestMetrics.length > 0,
    refetchOnMount: false,
  });
  const selectedMetric = metrics.find((metric) => metricKey(metric) === expandedMetric);
  const selectedHasSource = selectedMetric
    ? filterMetricsWithResolvedSources([selectedMetric], metricSources).length > 0
    : false;
  const selectedMetricKey = selectedMetric ? metricKey(selectedMetric) : null;
  const selectedCoveredByLatest = selectedMetricKey !== null && latestMetricKeys.has(selectedMetricKey);
  const selectedLatestQuery = useQuery({
    queryKey: ["observability", "connection-target", "dialog-latest", host?.id, selectedMetricKey],
    queryFn: ({ signal }) => getLatestMetrics(selectedMetric ? [selectedMetric] : [], host?.id, signal),
    enabled: open && !!host?.id && !!selectedMetric?.query && selectedHasSource && !selectedCoveredByLatest,
    refetchOnMount: false,
  });
  const latestByMetric = useMemo(
    () => new Map([...(latestQuery.data?.items ?? []), ...(selectedLatestQuery.data?.items ?? [])]
      .map((item) => [metricKey(item), item])),
    [latestQuery.data, selectedLatestQuery.data],
  );

  return (
    <Dialog open={open} onOpenChange={onOpenChange}>
      <DialogContent
        className="flex max-h-[86vh] max-w-3xl flex-col overflow-hidden border border-border bg-card p-0"
        description={t("observability.hostDialogDescription")}
      >
        <DialogHeader className="border-b border-border px-5 py-4">
          <DialogTitle className="flex min-w-0 items-center gap-2 text-base">
            <Gauge className="h-4 w-4 shrink-0 text-primary" />
            <span className="truncate">{host?.name ?? t("observability.host")}</span>
          </DialogTitle>
        </DialogHeader>

        {observabilityQuery.isPending ? (
          <div className="flex h-40 items-center justify-center text-xs text-muted-foreground">
            <Loader2 className="mr-2 h-4 w-4 animate-spin" />
            {t("loading")}
          </div>
        ) : observabilityQuery.isError ? (
          <div className="p-5">
            <EmptyState icon={AlertTriangle} title={t("dataTable.errorTitle")}
              description={observabilityQuery.error.message} actionLabel={t("retry")}
              onAction={() => observabilityQuery.refetch()} />
          </div>
        ) : (
          <div className="min-h-0 min-w-0 overflow-y-auto p-4 sm:p-5">
            <div className="mb-3 flex flex-wrap items-center justify-between gap-2">
              <h3 className="flex items-center gap-2 text-sm font-semibold">
                <Activity className="h-4 w-4 text-muted-foreground" />
                {t("observability.metrics")}
              </h3>
              {(latestMetrics.length > 0 || (selectedMetric && selectedHasSource)) && (
                <Button variant="outline" size="sm" disabled={latestQuery.isFetching || selectedLatestQuery.isFetching}
                  onClick={() => {
                    if (latestMetrics.length > 0) void latestQuery.refetch();
                    if (selectedMetric && selectedHasSource && !selectedCoveredByLatest) {
                      void selectedLatestQuery.refetch();
                    }
                  }}>
                  {latestQuery.isFetching || selectedLatestQuery.isFetching ? <Loader2 className="h-4 w-4 animate-spin" /> : <RefreshCw className="h-4 w-4" />}
                  {t("refresh")}
                </Button>
              )}
            </div>
            {latestQuery.isError && (
              <p role="alert" className="mb-3 break-words text-xs text-status-negative">
                {latestQuery.error.message}
              </p>
            )}
            {selectedLatestQuery.isError && (
              <p role="alert" className="mb-3 break-words text-xs text-status-negative">
                {selectedLatestQuery.error.message}
              </p>
            )}
            {latestQuery.data?.configured === false && (
              <p className="mb-3 text-xs text-muted-foreground">
                {latestQuery.data.message ?? t("observability.queryDisabledDescription")}
              </p>
            )}
            {metrics.length === 0 ? (
              <EmptyState icon={Activity} title={t("observability.noMetricDescriptors")}
                description={t("observability.noMetricDescriptorsDescription")} />
            ) : (
              <div className="space-y-2">
                {metrics.map((metric) => {
                  const key = metricKey(metric);
                  const expanded = expandedMetric === key;
                  const canInspect = Boolean(host?.id && metric.query);
                  const latest = latestByMetric.get(key);
                  return (
                    <div key={key} className="min-w-0 rounded-md border border-border">
                      <button type="button" disabled={!canInspect}
                        onClick={() => setExpandedMetric(expanded ? null : key)}
                        aria-expanded={expanded}
                        className="flex w-full min-w-0 items-center gap-2 rounded-md p-1 text-left hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring disabled:cursor-default">
                        <span className="min-w-0 flex-1">
                          <MetricWidgetCard metric={metric} latest={latest} variant="row"
                            loading={!latest && ((latestMetricKeys.has(key) && latestQuery.isFetching)
                              || (expanded && selectedLatestQuery.isFetching))}
                            stale={latestQuery.isError && Boolean(latest)} />
                        </span>
                        {canInspect && <ChevronDown aria-hidden className={cn("mr-2 h-4 w-4 shrink-0 text-muted-foreground", expanded && "rotate-180")} />}
                      </button>
                      {expanded && canInspect && host?.id && (
                        <div className="min-w-0 space-y-3 border-t border-border p-3">
                          <code className="block break-all text-xs text-muted-foreground">{metric.query}</code>
                          <div className="flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
                            <LineChart className="h-3.5 w-3.5" />
                            {t("observability.history.title")}
                          </div>
                          <MetricHistoryChart targetId={host.id} metric={metric} />
                        </div>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
            {((observabilityQuery.data?.target.scrapes ?? []).length > 0
              || (observabilityQuery.data?.groups.some((group) => group.targets.length > 0) ?? false)) && (
              <details className="mt-4 border-t border-border pt-3 text-sm">
                <summary className="cursor-pointer font-medium">{t("observability.scrapes")}</summary>
                <div className="mt-2 space-y-2">
                  {observabilityQuery.data?.target.scrapes.map((scrape, index) => (
                    <div key={`${scrape.name ?? "scrape"}-${index}`} className="min-w-0 text-xs">
                      <span className="font-medium">{scrape.name ?? t("observability.scrape")}</span>
                      {scrape.job && <span className="ml-2 text-muted-foreground">{scrape.job}</span>}
                      {scrape.port && <span className="ml-2 text-muted-foreground">:{scrape.port}</span>}
                      <p className="break-all text-muted-foreground">
                        {scrape.target ?? observabilityQuery.data?.target.host_address}
                        {scrape.metrics_path ? ` ${scrape.metrics_path}` : ""}
                      </p>
                    </div>
                  ))}
                  {(observabilityQuery.data?.target.scrapes ?? []).length === 0 && (
                    <div className="text-xs">
                      <span className="font-medium">{t("observability.defaultScrape")}</span>
                      <p className="break-all text-muted-foreground">
                        {observabilityQuery.data?.groups.flatMap((group) => group.targets).join(", ")}
                      </p>
                    </div>
                  )}
                </div>
              </details>
            )}
          </div>
        )}
      </DialogContent>
    </Dialog>
  );
};

export default HostMetricsDialog;
